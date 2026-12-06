use std::{
    collections::{BTreeMap, HashMap},
    ffi::CString,
    fs::File,
    io::{self, Read, Write},
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use matrix_core::{
    model::{DEFAULT_EXEC_TIMEOUT, ExecRequest, ExecResult, MAX_EXEC_TIMEOUT},
    telemetry::milliseconds,
};
use nix::{
    sched::{CloneFlags, unshare},
    sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction},
    unistd::{ForkResult, chdir, chroot, fork, setsid},
};
use rustix::{
    io::Errno,
    process::{Pid, WaitOptions, WaitStatus, kill_process, waitpid},
};
use serde::{Deserialize, Serialize};

const MAX_OUTPUT: usize = 256 * 1024;

pub struct ExecDefaults {
    pub env: Vec<String>,
    pub workdir: String,
    pub agent_bin_dir: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ChildRequest {
    cmd: Vec<String>,
    workdir: String,
    env: BTreeMap<String, String>,
    timeout_secs: u64,
}

impl ChildRequest {
    pub(crate) fn prepare(
        request: ExecRequest,
        defaults: &ExecDefaults,
        tty: bool,
    ) -> Result<Self> {
        ensure!(
            request.cmd.first().is_some_and(|cmd| !cmd.is_empty()),
            "command is required"
        );
        let timeout_secs = request.timeout_secs.unwrap_or(DEFAULT_EXEC_TIMEOUT);
        ensure!(
            (1..=MAX_EXEC_TIMEOUT).contains(&timeout_secs),
            "timeout_secs must be in 1..={MAX_EXEC_TIMEOUT}"
        );
        let mut env = BTreeMap::from([
            ("HOME".into(), "/root".into()),
            (
                "PATH".into(),
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            ),
        ]);
        for entry in defaults.env.iter().chain(&request.env) {
            let (name, value) = entry
                .split_once('=')
                .context("expected environment entry K=V")?;
            ensure!(
                !name.is_empty() && !entry.contains('\0'),
                "invalid environment entry"
            );
            env.insert(name.into(), value.into());
        }
        if tty {
            env.entry("TERM".into())
                .or_insert_with(|| "xterm-256color".into());
        }
        let path = format!("{}:{}", defaults.agent_bin_dir, env["PATH"]);
        env.insert("PATH".into(), path);
        Ok(Self {
            cmd: request.cmd,
            workdir: request.workdir.unwrap_or_else(|| defaults.workdir.clone()),
            env,
            timeout_secs,
        })
    }
}

#[derive(Clone)]
pub struct Reaper {
    active_exec_pids: Arc<Mutex<HashMap<Pid, Waiter>>>,
}

struct Waiter {
    token: u64,
    status: mpsc::Sender<WaitStatus>,
}

pub(crate) struct Spawned {
    pub child: Child,
    pub status: mpsc::Receiver<WaitStatus>,
    pub token: u64,
}

impl Reaper {
    pub fn start() -> Result<Self> {
        // Call before spawning any threads so all of PID 1 inherits the blocked signal.
        let signals = sigchld_mask();
        signals.thread_block().context("block SIGCHLD")?;
        let reaper = Self {
            active_exec_pids: Arc::new(Mutex::new(HashMap::new())),
        };
        let pids = Arc::clone(&reaper.active_exec_pids);
        thread::Builder::new()
            .name("sigchld".into())
            .spawn(move || {
                loop {
                    if let Err(error) = signals.wait() {
                        eprintln!("SIGCHLD sigwait: {error}");
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    let mut active = pids.lock().unwrap();
                    loop {
                        match waitpid(None, WaitOptions::NOHANG) {
                            Ok(Some((pid, status))) => {
                                if let Some(waiter) = active.remove(&pid) {
                                    let _ = waiter.status.send(status);
                                }
                            }
                            Err(Errno::INTR) => (),
                            _ => break,
                        }
                    }
                }
            })?;
        Ok(reaper)
    }

    pub(crate) fn spawn(&self, command: &mut Command) -> Result<Spawned> {
        static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let (send, status) = mpsc::channel();
        let mut active = self.active_exec_pids.lock().unwrap();
        let child = command
            .spawn()
            .with_context(|| format!("spawn {command:?}"))?;
        active.insert(
            Pid::from_child(&child),
            Waiter {
                token,
                status: send,
            },
        );
        Ok(Spawned {
            child,
            status,
            token,
        })
    }

    pub(crate) fn hangup(&self, pid: Pid, token: u64) {
        let active = self.active_exec_pids.lock().unwrap();
        // Check the spawn token while holding the reaper lock to avoid signaling a reused PID.
        if active.get(&pid).is_some_and(|waiter| waiter.token == token) {
            let _ = kill_process(pid, rustix::process::Signal::HUP);
        }
    }

    pub fn run(&self, request: ExecRequest, defaults: &ExecDefaults) -> Result<ExecResult> {
        let start = Instant::now();
        let child_request = ChildRequest::prepare(request, defaults, false)?;
        let input = serde_json::to_vec(&child_request)?;
        let Spawned {
            mut child,
            status: receiver,
            ..
        } = self.spawn(
            Command::new("/init")
                .arg("--exec-child")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?;
        let stdout = child.stdout.take().context("missing exec stdout pipe")?;
        let stderr = child.stderr.take().context("missing exec stderr pipe")?;
        let mut stdin = child.stdin.take().context("missing exec request pipe")?;
        let (status, stdout, stderr) = thread::scope(|scope| -> Result<_> {
            let output = scope.spawn(|| capture(stdout));
            let error = scope.spawn(|| capture(stderr));
            let sent = stdin.write_all(&input);
            drop(stdin);
            let status = receiver.recv().context("wait for /init --exec-child")?;
            let stdout = output
                .join()
                .map_err(|_| anyhow::anyhow!("stdout reader panicked"))??;
            let stderr = error
                .join()
                .map_err(|_| anyhow::anyhow!("stderr reader panicked"))??;
            sent.context("send exec request to helper")?;
            Ok((status, stdout, stderr))
        })?;
        let timed_out = status.terminating_signal() == Some(libc::SIGUSR1);
        let exit_code = if timed_out {
            124
        } else {
            decode_status(status)
        };
        Ok(ExecResult {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout.0).into_owned(),
            stderr: String::from_utf8_lossy(&stderr.0).into_owned(),
            duration_ms: milliseconds(start.elapsed()),
            timed_out,
            output_truncated: stdout.1 || stderr.1,
        })
    }
}

fn capture(mut pipe: impl Read) -> io::Result<(Vec<u8>, bool)> {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer)?;
        if count == 0 {
            return Ok((captured, truncated));
        }
        let keep = count.min(MAX_OUTPUT - captured.len());
        captured.extend_from_slice(&buffer[..keep]);
        truncated |= keep != count;
    }
}

fn sigchld_mask() -> SigSet {
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGCHLD);
    signals
}

static TTY_HANGUP: AtomicBool = AtomicBool::new(false);

extern "C" fn hangup_handler(_: libc::c_int) {
    TTY_HANGUP.store(true, Ordering::Relaxed);
}

pub fn exec_child(tty_request: Option<OwnedFd>) -> Result<i32> {
    let tty = tty_request.is_some();
    let request: ChildRequest = match tty_request {
        Some(fd) => serde_json::from_reader(File::from(fd).take(16 * 1024 * 1024))?,
        None => serde_json::from_reader(io::stdin().lock().take(16 * 1024 * 1024))?,
    };
    let argv = request
        .cmd
        .iter()
        .map(|arg| CString::new(arg.as_str()))
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(!argv.is_empty(), "missing command");
    let pointers = argv
        .iter()
        .map(|arg| arg.as_ptr())
        .chain([ptr::null()])
        .collect::<Vec<_>>();
    let workdir = CString::new(request.workdir)?;

    // This re-executed helper is single-threaded. Prepare the command environment before fork.
    if unsafe { libc::clearenv() } != 0 {
        return Err(io::Error::last_os_error()).context("clear helper environment");
    }
    for (name, value) in request.env {
        let name = CString::new(name)?;
        let value = CString::new(value)?;
        if unsafe { libc::setenv(name.as_ptr(), value.as_ptr(), 1) } != 0 {
            return Err(io::Error::last_os_error()).context("set command environment");
        }
    }
    sigchld_mask()
        .thread_unblock()
        .context("unblock SIGCHLD in helper")?;
    if tty {
        // Install before fork so a disconnect can never strand the namespace child.
        let action = SigAction::new(
            SigHandler::Handler(hangup_handler),
            SaFlags::empty(),
            SigSet::empty(),
        );
        // The handler only sets the supervisor's atomic hangup flag.
        unsafe { sigaction(Signal::SIGHUP, &action) }.context("handle TTY hangup")?;
    }
    unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID)
        .context("unshare mount and PID namespaces")?;
    let deadline = (!tty).then(|| Instant::now() + Duration::from_secs(request.timeout_secs));
    // The re-executed helper is single threaded. The child enters the sandbox
    // and calls exec without running destructors.
    match unsafe { fork() }.context("fork sandbox PID 1")? {
        ForkResult::Child => enter_sandbox(&workdir, &pointers, tty),
        ForkResult::Parent { child } => supervise(
            Pid::from_raw(child.as_raw()).context("invalid sandbox PID")?,
            deadline,
        ),
    }
}

fn enter_sandbox(workdir: &CString, argv: &[*const libc::c_char], tty: bool) -> ! {
    unsafe {
        if tty {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            if setsid().is_err() || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) != 0 {
                libc::perror(c"open controlling terminal".as_ptr());
                libc::_exit(126);
            }
        }

        if libc::mount(
            ptr::null(),
            c"/".as_ptr(),
            ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            ptr::null(),
        ) != 0
        {
            libc::perror(c"make sandbox mounts private".as_ptr());
            libc::_exit(126);
        }
        if chdir(c"/mnt/sandbox").is_err() || chroot(c".").is_err() || chdir(c"/").is_err() {
            libc::perror(c"enter sandbox root".as_ptr());
            libc::_exit(126);
        }
        if libc::mount(
            c"proc".as_ptr(),
            c"/proc".as_ptr(),
            c"proc".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            ptr::null(),
        ) != 0
        {
            libc::perror(c"mount sandbox proc".as_ptr());
            libc::_exit(126);
        }
        if chdir(workdir.as_c_str()).is_err() {
            libc::perror(c"change command working directory".as_ptr());
            libc::_exit(126);
        }
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::execvp(argv[0], argv.as_ptr());
        let missing = io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
        libc::perror(c"execvp".as_ptr());
        libc::_exit(if missing { 127 } else { 126 });
    }
}

fn supervise(pid: Pid, deadline: Option<Instant>) -> Result<i32> {
    loop {
        match waitpid(Some(pid), WaitOptions::NOHANG) {
            Ok(Some((_, status))) => return Ok(decode_status(status)),
            Ok(None) | Err(Errno::INTR) => (),
            Err(error) => return Err(error).context("wait for sandbox PID 1"),
        }
        let interval = Duration::from_millis(10);
        let remaining = deadline.map_or(interval, |time| {
            time.saturating_duration_since(Instant::now())
        });
        if remaining.is_zero() || TTY_HANGUP.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(remaining.min(interval));
    }
    match kill_process(pid, rustix::process::Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => (),
        Err(error) => return Err(error).context("kill sandbox PID 1"),
    }
    loop {
        match waitpid(Some(pid), WaitOptions::empty()) {
            Ok(Some(_)) => break,
            Ok(None) | Err(Errno::INTR) => (),
            Err(error) => return Err(error).context("reap sandbox PID 1"),
        }
    }
    if deadline.is_none() {
        return Ok(128 + libc::SIGHUP);
    }
    // The caller can distinguish timeout from a command that exits with code 124.
    unsafe { libc::signal(libc::SIGUSR1, libc::SIG_DFL) };
    nix::sys::signal::raise(Signal::SIGUSR1)?;
    bail!("timeout signal did not terminate the helper");
}

pub(crate) fn decode_status(status: WaitStatus) -> i32 {
    status
        .exit_status()
        .unwrap_or_else(|| 128 + libc::WTERMSIG(status.as_raw()))
}
