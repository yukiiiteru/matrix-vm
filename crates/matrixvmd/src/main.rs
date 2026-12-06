mod daemon;
mod process;

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::FileTypeExt,
            net::{UnixListener, UnixStream},
        },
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
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() -> Result<()> {
    let args = Args::parse();
    // Access to this socket grants control over VMs and image source paths.
    unsafe { libc::umask(0o077) };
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
    for (_, socket) in &workers {
        let _ = socket.shutdown(Shutdown::Read);
    }
    for (worker, _) in workers {
        let _ = worker.join();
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
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error())
            .context("lock data directory (another matrixvmd may be running)");
    }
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
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = request_stop as *const () as usize;
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    for signal in [libc::SIGTERM, libc::SIGINT] {
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error()).context("install daemon shutdown handler");
        }
    }
    Ok(())
}
