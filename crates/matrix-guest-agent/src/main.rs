mod exec;
mod hotplug;
mod mounts;
mod network;
mod random;
mod tty;

use std::{
    fs::{self, File},
    io,
    mem::{size_of, zeroed},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use matrix_core::{
    model::{ExecRequest, TimingSpan},
    telemetry::{guest_span, milliseconds},
    vsock::{GUEST_PORT, GuestRequest, GuestResponse, TtyFrame, read_frame, write_frame},
};
use serde_json::{Value, json};

use exec::{ExecDefaults, Reaper};
use hotplug::BlockMounts;
use mounts::SandboxMounts;

fn main() {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    let mode = mode.as_deref().and_then(|value| value.to_str());
    if matches!(mode, Some("--exec-child" | "--exec-tty-child")) {
        let result = (|| {
            let fd = if mode == Some("--exec-tty-child") {
                let arg = args.next().context("missing TTY request fd")?;
                let fd: libc::c_int = arg.to_str().context("invalid TTY request fd")?.parse()?;
                ensure!(
                    fd >= 3 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
                    "invalid TTY request fd"
                );
                Some(unsafe { OwnedFd::from_raw_fd(fd) })
            } else {
                None
            };
            exec::exec_child(fd)
        })();
        let code = match result {
            Ok(code) => code,
            Err(error) => {
                eprintln!("exec helper: {error:#}");
                126
            }
        };
        std::process::exit(code);
    }

    match catch_unwind(serve) {
        Ok(Err(error)) => eprintln!("matrix-guest-agent: {error:#}"),
        Err(_) => eprintln!("matrix-guest-agent: fatal initialization panic"),
        Ok(Ok(())) => (),
    }
    // PID 1 must stay alive even if initialization fails.
    loop {
        thread::park();
    }
}

struct State {
    mounts: SandboxMounts,
    defaults: Option<Arc<ExecDefaults>>,
    network_ready: bool,
    stopping: bool,
    active: usize,
}

struct Agent {
    origin: Instant,
    reaper: Reaper,
    state: Mutex<State>,
    idle: Condvar,
}

struct ActiveExec<'a>(&'a Agent);

impl Drop for ActiveExec<'_> {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.active -= 1;
        self.0.idle.notify_all();
    }
}

impl Agent {
    fn begin_exec(&self) -> Result<(Arc<ExecDefaults>, ActiveExec<'_>)> {
        let mut state = self.state.lock().unwrap();
        ensure!(!state.stopping, "guest is shutting down");
        ensure!(state.network_ready, "sandbox is not ready");
        let defaults = state.defaults.clone().context("sandbox is not mounted")?;
        state.active += 1;
        Ok((defaults, ActiveExec(self)))
    }

    fn handle(&self, request: GuestRequest) -> Result<(Vec<TimingSpan>, Value)> {
        let start = Instant::now();
        match request {
            GuestRequest::Ping => Ok((
                Vec::new(),
                json!({ "uptime_ms": milliseconds(self.origin.elapsed()) }),
            )),
            GuestRequest::DropCaches => {
                let state = self.state.lock().unwrap();
                ensure!(!state.stopping, "guest is shutting down");
                unsafe { libc::sync() };
                fs::write("/proc/sys/vm/drop_caches", "3").context("drop guest page cache")?;
                Ok((
                    vec![guest_span("guest_drop_caches", self.origin, start)],
                    Value::Null,
                ))
            }
            GuestRequest::ReseedRng { seed_hex } => {
                let state = self.state.lock().unwrap();
                ensure!(!state.stopping, "guest is shutting down");
                random::reseed(&seed_hex)?;
                Ok((
                    vec![guest_span("guest_reseed_rng", self.origin, start)],
                    Value::Null,
                ))
            }
            GuestRequest::MountSandbox {
                task_serials,
                agent_serial,
                agent_bin_dir,
                rw_serial,
                default_env,
                default_workdir,
            } => {
                let mut state = self.state.lock().unwrap();
                ensure!(!state.stopping, "guest is shutting down");
                ensure!(state.defaults.is_none(), "sandbox already mounted");
                match state
                    .mounts
                    .compose(&task_serials, &agent_serial, &rw_serial, self.origin)
                {
                    Ok(spans) => {
                        state.defaults = Some(Arc::new(ExecDefaults {
                            env: default_env,
                            workdir: default_workdir,
                            agent_bin_dir,
                        }));
                        Ok((spans, Value::Null))
                    }
                    Err(error) => {
                        if let Err(cleanup_error) = state.mounts.unmount_virtual() {
                            eprintln!("cleanup after mount error: {cleanup_error:#}");
                        }
                        Err(error)
                    }
                }
            }
            GuestRequest::ConfigureNet {
                ip_cidr,
                gateway,
                dns,
                mac,
            } => {
                let mut state = self.state.lock().unwrap();
                ensure!(!state.stopping, "guest is shutting down");
                ensure!(state.defaults.is_some(), "mount the sandbox first");
                ensure!(
                    !state.network_ready,
                    "sandbox network is already configured"
                );
                network::configure(&ip_cidr, &gateway, &dns, mac.as_deref())?;
                state.network_ready = true;
                Ok((
                    vec![guest_span("guest_configure_net", self.origin, start)],
                    Value::Null,
                ))
            }
            GuestRequest::Exec(request) => {
                let (defaults, _active) = self.begin_exec()?;
                let result = self.reaper.run(request, &defaults)?;
                Ok((
                    vec![guest_span("guest_exec", self.origin, start)],
                    serde_json::to_value(result)?,
                ))
            }
            GuestRequest::ExecTty { .. } => bail!("ExecTty requires a streaming connection"),
            GuestRequest::Shutdown => {
                let mut state = self.state.lock().unwrap();
                state.stopping = true;
                while state.active != 0 {
                    state = self.idle.wait(state).unwrap();
                }
                let drained = guest_span("guest_shutdown_drain", self.origin, start);
                let start = Instant::now();
                let outcome = state.mounts.shutdown();
                unsafe { libc::sync() };
                outcome?;
                Ok((
                    vec![
                        drained,
                        guest_span("guest_shutdown_unmount_sync", self.origin, start),
                    ],
                    Value::Null,
                ))
            }
        }
    }

    fn serve_connection(&self, mut stream: File) -> Result<()> {
        let request = read_frame(&mut stream)?;
        if let GuestRequest::ExecTty {
            cmd,
            env,
            workdir,
            cols,
            rows,
        } = request
        {
            return self.serve_tty(
                &stream,
                ExecRequest {
                    cmd,
                    env,
                    workdir,
                    timeout_secs: None,
                },
                cols,
                rows,
            );
        }
        let response = match catch_unwind(AssertUnwindSafe(|| self.handle(request))) {
            Ok(Ok((spans, payload))) => GuestResponse::Ok { spans, payload },
            Ok(Err(error)) => GuestResponse::Err {
                message: format!("{error:#}"),
            },
            Err(_) => GuestResponse::Err {
                message: "guest RPC handler panicked".into(),
            },
        };
        write_frame(&mut stream, &response)
    }

    fn serve_tty(&self, stream: &File, request: ExecRequest, cols: u16, rows: u16) -> Result<()> {
        let prepared = (|| {
            let (defaults, active) = self.begin_exec()?;
            tty::set_write_timeout(stream)?;
            let session = tty::Session::prepare(request, &defaults, cols, rows)?;
            Ok::<_, anyhow::Error>((session, active))
        })();
        let (session, _active) = match prepared {
            Ok(value) => value,
            Err(error) => {
                return write_frame(
                    stream,
                    &GuestResponse::Err {
                        message: format!("{error:#}"),
                    },
                );
            }
        };
        write_frame(
            stream,
            &GuestResponse::Ok {
                spans: Vec::new(),
                payload: Value::Null,
            },
        )?;
        match session.run(stream, &self.reaper) {
            Ok(code) => TtyFrame::Exit(code).write(stream),
            Err(error) => TtyFrame::Error(format!("{error:#}")).write(stream),
        }
    }
}

fn serve() -> Result<()> {
    let origin = Instant::now();
    let reaper = Reaper::start()?;
    mounts::bootstrap()?;
    let blocks = BlockMounts::start(origin)?;
    let listener = bind_vsock()?;
    let agent = Arc::new(Agent {
        origin,
        reaper,
        state: Mutex::new(State {
            mounts: SandboxMounts::new(blocks),
            defaults: None,
            network_ready: false,
            stopping: false,
            active: 0,
        }),
        idle: Condvar::new(),
    });
    loop {
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                ptr::null_mut(),
                ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                eprintln!("accept guest vsock: {error}");
                thread::sleep(Duration::from_millis(50));
            }
            continue;
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let agent = Arc::clone(&agent);
        if let Err(error) = thread::Builder::new()
            .name("guest-rpc".into())
            .spawn(move || {
                if let Err(error) = agent.serve_connection(file) {
                    eprintln!("guest vsock RPC: {error:#}");
                }
            })
        {
            eprintln!("spawn guest RPC worker: {error}");
        }
    }
}

fn bind_vsock() -> Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("create AF_VSOCK listener");
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_vm = unsafe { zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_port = GUEST_PORT;
    addr.svm_cid = libc::VMADDR_CID_ANY;
    let bound = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const addr).cast(),
            size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if bound != 0 || unsafe { libc::listen(fd.as_raw_fd(), 32) } != 0 {
        return Err(io::Error::last_os_error()).context("listen on guest vsock port 5000");
    }
    Ok(fd)
}
