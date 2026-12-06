mod daemon;
mod process;
mod web;

use std::{
    ffi::{OsStr, c_int},
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    net::{Shutdown, SocketAddr},
    os::unix::{
        fs::FileTypeExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use matrix_core::{
    http,
    model::{DEFAULT_DATA_DIR, DEFAULT_SOCKET},
};

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use rustix::{
    fs::{FlockOperation, Mode, flock},
    process::umask,
};

use daemon::Daemon;

#[derive(Parser)]
#[command(about = "Matrix-VM control plane")]
struct Args {
    #[arg(long, default_value = DEFAULT_SOCKET)]
    socket: PathBuf,
    #[arg(long, default_value = DEFAULT_DATA_DIR)]
    data_dir: PathBuf,
    #[arg(long, default_value = "cloud-hypervisor")]
    ch_bin: PathBuf,
    /// Serve the read-only dashboard on this address.
    #[arg(long, value_name = "SOCKET_ADDR")]
    web_addr: Option<SocketAddr>,
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_: c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() -> Result<()> {
    let args = Args::parse();
    // Access to this socket grants control over VMs and image source paths.
    umask(Mode::RWXG | Mode::RWXO);
    fs::create_dir_all(&args.data_dir)?;
    let data = args.data_dir.canonicalize()?;
    let _lock = lock_data_dir(&data)?;
    let ch_bin = if args.ch_bin.components().count() > 1 || args.ch_bin.is_absolute() {
        args.ch_bin
            .canonicalize()
            .with_context(|| format!("resolve {}", args.ch_bin.display()))?
    } else {
        args.ch_bin
    };
    let socket_path = bind_path(&args.socket)?;
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("bind {}", socket_path.display()))?;
    let _socket = BoundSocket(socket_path);
    listener.set_nonblocking(true)?;

    install_signals()?;
    let daemon = Arc::new(Daemon::open(data, ch_bin)?);
    let web = if let Some(addr) = args.web_addr {
        let (bound_addr, worker) = web::start(addr, Arc::clone(&daemon), &STOP)?;
        eprintln!("matrixvmd web UI listening on http://{bound_addr}");
        Some(worker)
    } else {
        None
    };
    eprintln!("matrixvmd listening on {}", _socket.0.display());
    let mut workers: Vec<(thread::JoinHandle<()>, Arc<UnixStream>)> = Vec::new();
    let serve = loop {
        if STOP.load(Ordering::Relaxed) {
            break Ok(());
        }
        workers.retain(|(worker, _)| !worker.is_finished());
        match listener.accept() {
            Ok((client, _)) => {
                let daemon = Arc::clone(&daemon);
                let client = Arc::new(client);
                let socket = Arc::clone(&client);
                match thread::Builder::new()
                    .name("matrixvmd-rpc".into())
                    .spawn(move || {
                        if let Err(error) = serve_connection(&daemon, &client) {
                            eprintln!("HTTP connection: {error:#}");
                        }
                    }) {
                    Ok(worker) => workers.push((worker, socket)),
                    Err(error) => eprintln!("start HTTP worker: {error}"),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => break Err(error),
        }
    };
    drop(listener);
    if web.is_some() {
        STOP.store(true, Ordering::Relaxed);
    }
    for (_, socket) in &workers {
        let _ = socket.shutdown(Shutdown::Read);
    }
    for (worker, _) in workers {
        let _ = worker.join();
    }
    if let Some(worker) = web
        && worker.join().is_err()
    {
        eprintln!("matrixvmd web listener panicked");
    }
    daemon.shutdown_all();
    Ok(serve?)
}

fn serve_connection(daemon: &Daemon, stream: &UnixStream) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let response = match http::read_buffered_request(&mut reader) {
        Ok(request) => {
            let path = request.target.split('?').next().unwrap_or_default();
            if request.method == "POST"
                && let Some(id) = path
                    .strip_prefix("/v1/vms/")
                    .and_then(|path| path.strip_suffix("/exec/tty"))
                && !id.contains('/')
            {
                return daemon.exec_tty(id, &request, reader);
            }
            daemon.dispatch(request)
        }
        Err(error) => http::Response::error(400, &format!("{error:#}")),
    };
    http::write_response(stream, &response)
}

fn lock_data_dir(data: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join("matrixvmd.lock"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .context("lock data directory (another matrixvmd may be running)")?;
    Ok(lock)
}

struct BoundSocket(PathBuf);

impl Drop for BoundSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn bind_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .filter(|n| *n != OsStr::new(""))
        .context("socket path needs a file name")?;
    let socket = parent.canonicalize()?.join(name);
    match fs::symlink_metadata(&socket) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_socket(),
                "{} is not a Unix socket",
                socket.display()
            );
            match UnixStream::connect(&socket) {
                Ok(_) => bail!("another daemon is listening on {}", socket.display()),
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(&socket)?
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("inspect socket {}", socket.display()));
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(socket)
}

fn install_signals() -> Result<()> {
    let action = SigAction::new(
        SigHandler::Handler(request_stop),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for signal in [Signal::SIGTERM, Signal::SIGINT] {
        // The handler only updates the atomic stop flag.
        unsafe { sigaction(signal, &action) }.context("install daemon shutdown handler")?;
    }
    Ok(())
}
