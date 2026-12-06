use std::{
    ffi::c_int,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd},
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
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::{Errno, read},
    termios::{OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr},
};

static RESIZED: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn terminal_signal(signal: c_int) {
    if signal == Signal::SIGWINCH as c_int {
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
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    while !done.load(Ordering::Relaxed) {
        if INTERRUPTED.load(Ordering::Relaxed) != 0 {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
        if RESIZED.swap(false, Ordering::Relaxed) {
            let (cols, rows) = terminal_size();
            TtyFrame::Resize { cols, rows }.write(stream)?;
        }
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(Errno::INTR) => continue,
            Ok(_) => (),
            Err(error) => return Err(error).context("poll terminal input"),
        }
        let count = match read(&stdin, data.as_mut_slice()) {
            Ok(count) => count,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error).context("read terminal input"),
        };
        if count == 0 {
            let _ = stream.shutdown(Shutdown::Write);
            return Ok(());
        }
        TtyFrame::Stdin(data[..count].to_vec()).write(stream)?;
    }
    Ok(())
}

fn terminal_size() -> (u16, u16) {
    let stdin = io::stdin();
    let stdout = io::stdout();
    [stdin.as_fd(), stdout.as_fd()]
        .into_iter()
        .filter_map(|fd| tcgetwinsize(fd).ok())
        .find(|size| size.ws_col > 0 && size.ws_row > 0)
        .map_or((80, 24), |size| (size.ws_col, size.ws_row))
}

struct RawMode<'a> {
    fd: BorrowedFd<'a>,
    saved: Termios,
}

impl<'a> RawMode<'a> {
    fn enter(fd: BorrowedFd<'a>) -> Result<Option<Self>> {
        if !isatty(fd) {
            return Ok(None);
        }
        let saved = tcgetattr(fd).context("read terminal settings")?;
        let mut raw = saved.clone();
        raw.make_raw();
        tcsetattr(fd, OptionalActions::Now, &raw).context("set raw terminal mode")?;
        Ok(Some(Self { fd, saved }))
    }
}

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        while let Err(error) = tcsetattr(self.fd, OptionalActions::Now, &self.saved) {
            if error != Errno::INTR {
                eprintln!("restore terminal settings: {error}");
                break;
            }
        }
    }
}

struct TerminalSignals(Vec<(Signal, SigAction)>);

impl TerminalSignals {
    fn install() -> Result<Self> {
        let mut guard = Self(Vec::new());
        let action = SigAction::new(
            SigHandler::Handler(terminal_signal),
            SaFlags::empty(),
            SigSet::empty(),
        );
        for signal in [
            Signal::SIGWINCH,
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGHUP,
        ] {
            // The handler only updates atomic flags that are read by the input worker.
            let saved =
                unsafe { sigaction(signal, &action) }.context("install terminal signal handler")?;
            guard.0.push((signal, saved));
        }
        Ok(guard)
    }
}

impl Drop for TerminalSignals {
    fn drop(&mut self) {
        for (signal, saved) in &self.0 {
            // Restore the action returned by sigaction for this signal.
            let _ = unsafe { sigaction(*signal, saved) };
        }
    }
}

#[cfg(test)]
mod tests {
    use nix::pty::openpty;
    use rustix::termios::{LocalModes, SpecialCodeIndex};

    use super::*;

    #[test]
    fn raw_mode_restores_termios_after_leaving_scope() {
        let pair = openpty(None, None).unwrap();
        let before = tcgetattr(&pair.slave).unwrap();
        let flags = LocalModes::ICANON | LocalModes::ECHO;
        assert!(before.local_modes.intersects(flags));
        {
            let _guard = RawMode::enter(pair.slave.as_fd()).unwrap().unwrap();
            assert!(
                !tcgetattr(&pair.slave)
                    .unwrap()
                    .local_modes
                    .intersects(flags)
            );
        }
        let after = tcgetattr(&pair.slave).unwrap();
        assert_eq!(after.input_modes, before.input_modes);
        assert_eq!(after.output_modes, before.output_modes);
        assert_eq!(after.control_modes, before.control_modes);
        assert_eq!(after.local_modes, before.local_modes);
        for index in [SpecialCodeIndex::VMIN, SpecialCodeIndex::VTIME] {
            assert_eq!(after.special_codes[index], before.special_codes[index]);
        }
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
