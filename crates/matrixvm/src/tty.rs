use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::ExitCode,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use matrix_core::{http, model::ExecTtyRequest, vsock::TtyFrame};

static RESIZED: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn terminal_signal(signal: libc::c_int) {
    if signal == libc::SIGWINCH {
        RESIZED.store(true, Ordering::Relaxed);
    } else {
        INTERRUPTED.store(signal, Ordering::Relaxed);
    }
}

pub fn run(
    socket: &Path,
    id: &str,
    cmd: Vec<String>,
    mut env: Vec<String>,
    workdir: Option<String>,
    timeout_secs: Option<u64>,
) -> Result<ExitCode> {
    ensure!(
        timeout_secs.is_none(),
        "--timeout-secs is unavailable with --tty"
    );
    if !env.iter().any(|entry| entry.starts_with("TERM="))
        && let Ok(term) = std::env::var("TERM")
    {
        env.push(format!("TERM={term}"));
    }
    let (cols, rows) = terminal_size();
    let request = ExecTtyRequest {
        cmd,
        env,
        workdir,
        cols,
        rows,
    };
    let mut stream = http::upgrade_tty(
        socket,
        &format!("/v1/vms/{id}/exec/tty"),
        &request,
        Duration::from_secs(30),
    )?;
    let writer = stream.get_ref().try_clone()?;
    let _signals = TerminalSignals::install()?;
    let stdin = io::stdin();
    let _terminal = RawMode::enter(stdin.as_fd())?;
    let done = AtomicBool::new(false);

    let result = thread::scope(|scope| {
        let input = scope.spawn(|| {
            let result = send_input(&writer, &done);
            if result.is_err() {
                let _ = writer.shutdown(Shutdown::Both);
            }
            result
        });
        let result = receive_output(&mut stream, io::stdout().lock());
        done.store(true, Ordering::Relaxed);
        let _ = writer.shutdown(Shutdown::Both);
        let sent = input
            .join()
            .map_err(|_| anyhow::anyhow!("TTY input worker panicked"))?;
        match (result, sent) {
            (Ok(code), _) => Ok(code),
            (Err(_), Err(error)) => Err(error),
            (Err(error), Ok(())) => Err(error),
        }
    });
    let signal = INTERRUPTED.load(Ordering::Relaxed);
    if signal != 0 {
        return Ok(ExitCode::from((128 + signal) as u8));
    }
    Ok(ExitCode::from(result?.clamp(0, 255) as u8))
}

fn receive_output(mut stream: impl Read, mut output: impl Write) -> Result<i32> {
    loop {
        match TtyFrame::read(&mut stream)? {
            Some(TtyFrame::Stdout(data)) => {
                output.write_all(&data)?;
                output.flush()?;
            }
            Some(TtyFrame::Exit(code)) => return Ok(code),
            Some(TtyFrame::Error(message)) => bail!("guest TTY: {message}"),
            Some(_) => bail!("unexpected TTY output frame"),
            None => bail!("TTY connection closed before receiving an exit code"),
        }
    }
}

fn send_input(stream: &UnixStream, done: &AtomicBool) -> Result<()> {
    let mut data = [0u8; 8192];
    while !done.load(Ordering::Relaxed) {
        if INTERRUPTED.load(Ordering::Relaxed) != 0 {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
        if RESIZED.swap(false, Ordering::Relaxed) {
            let (cols, rows) = terminal_size();
            TtyFrame::Resize { cols, rows }.write(stream)?;
        }
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, 50) };
        if ready == 0 {
            continue;
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("poll terminal input");
        }
        let count = unsafe { libc::read(fd.fd, data.as_mut_ptr().cast(), data.len()) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("read terminal input");
        }
        if count == 0 {
            let _ = stream.shutdown(Shutdown::Write);
            return Ok(());
        }
        TtyFrame::Stdin(data[..count as usize].to_vec()).write(stream)?;
    }
    Ok(())
}

fn terminal_size() -> (u16, u16) {
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size) } == 0
            && size.ws_col > 0
            && size.ws_row > 0
        {
            return (size.ws_col, size.ws_row);
        }
    }
    (80, 24)
}

struct RawMode<'a> {
    fd: BorrowedFd<'a>,
    saved: libc::termios,
}

impl<'a> RawMode<'a> {
    fn enter(fd: BorrowedFd<'a>) -> Result<Option<Self>> {
        let raw_fd = fd.as_raw_fd();
        if unsafe { libc::isatty(raw_fd) } == 0 {
            return Ok(None);
        }
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(raw_fd, &raw mut saved) } != 0 {
            return Err(io::Error::last_os_error()).context("read terminal settings");
        }
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&raw mut raw) };
        if unsafe { libc::tcsetattr(raw_fd, libc::TCSANOW, &raw const raw) } != 0 {
            return Err(io::Error::last_os_error()).context("set raw terminal mode");
        }
        Ok(Some(Self { fd, saved }))
    }
}

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        while unsafe { libc::tcsetattr(self.fd.as_raw_fd(), libc::TCSANOW, &raw const self.saved) }
            != 0
        {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                eprintln!("restore terminal settings: {error}");
                break;
            }
        }
    }
}

struct TerminalSignals(Vec<(libc::c_int, libc::sigaction)>);

impl TerminalSignals {
    fn install() -> Result<Self> {
        let mut guard = Self(Vec::new());
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = terminal_signal as *const () as usize;
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        for signal in [libc::SIGWINCH, libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut saved = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(signal, &action, &raw mut saved) } != 0 {
                return Err(io::Error::last_os_error()).context("install terminal signal handler");
            }
            guard.0.push((signal, saved));
        }
        Ok(guard)
    }
}

impl Drop for TerminalSignals {
    fn drop(&mut self) {
        for (signal, saved) in &self.0 {
            unsafe { libc::sigaction(*signal, saved, std::ptr::null_mut()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{FromRawFd, OwnedFd};

    use super::*;

    #[test]
    fn raw_mode_restores_termios_after_leaving_scope() {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let (_master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let settings = || {
            let mut state: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe { libc::tcgetattr(slave.as_raw_fd(), &raw mut state) },
                0
            );
            state
        };
        let before = settings();
        assert_ne!(before.c_lflag & (libc::ICANON | libc::ECHO), 0);
        {
            let _guard = RawMode::enter(slave.as_fd()).unwrap().unwrap();
            assert_eq!(settings().c_lflag & (libc::ICANON | libc::ECHO), 0);
        }
        let after = settings();
        assert_eq!(after.c_lflag, before.c_lflag);
        assert_eq!(after.c_iflag, before.c_iflag);
        assert_eq!(after.c_oflag, before.c_oflag);
        assert_eq!(after.c_cflag, before.c_cflag);
        assert_eq!(after.c_cc, before.c_cc);
    }

    #[test]
    fn terminal_output_is_binary_and_preserves_exit_status() {
        let mut frames = Vec::new();
        TtyFrame::Stdout(vec![0xff, 0x1b, 0])
            .write(&mut frames)
            .unwrap();
        TtyFrame::Exit(7).write(&mut frames).unwrap();
        let mut output = Vec::new();
        assert_eq!(receive_output(frames.as_slice(), &mut output).unwrap(), 7);
        assert_eq!(output, [0xff, 0x1b, 0]);
    }
}
