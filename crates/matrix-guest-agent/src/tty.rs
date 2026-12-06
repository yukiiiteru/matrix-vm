use std::{
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use matrix_core::{model::ExecRequest, vsock::TtyFrame};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode, OFlags, open},
    io::Errno,
    net::{
        Shutdown, shutdown,
        sockopt::{Timeout, set_socket_timeout},
    },
    pipe::{PipeFlags, pipe_with},
    process::Pid,
    pty::{ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};

use crate::exec::{ChildRequest, ExecDefaults, Reaper, decode_status};

pub struct Session {
    master: File,
    slave: File,
    request: Vec<u8>,
}

impl Session {
    pub fn prepare(
        request: ExecRequest,
        defaults: &ExecDefaults,
        cols: u16,
        rows: u16,
    ) -> Result<Self> {
        ensure!(cols > 0 && rows > 0, "TTY dimensions must be nonzero");
        let request = serde_json::to_vec(&ChildRequest::prepare(request, defaults, true)?)?;
        let master = File::from(
            open(
                "/dev/ptmx",
                OFlags::RDWR | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .context("open PTY master")?,
        );
        unlockpt(&master).context("unlock PTY slave")?;
        let slave_path = ptsname(&master, Vec::new()).context("locate PTY slave")?;
        let slave = File::from(
            open(
                slave_path.as_c_str(),
                OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .context("open PTY slave")?,
        );
        resize(&master, cols, rows)?;
        Ok(Self {
            master,
            slave,
            request,
        })
    }

    pub fn run(self, stream: &File, reaper: &Reaper) -> Result<i32> {
        let Self {
            master,
            slave,
            request,
        } = self;
        let (read, write) =
            pipe_with(PipeFlags::CLOEXEC).context("create TTY child request pipe")?;
        let mut write = File::from(write);
        let fd = read.as_raw_fd();
        let mut command = Command::new("/init");
        command
            .arg("--exec-tty-child")
            .arg(fd.to_string())
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // Only the request read end crosses exec, and only in the single helper child.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let helper = reaper.spawn(&mut command)?;
        let pid = Pid::from_child(&helper.child);
        let token = helper.token;
        drop(command);
        drop(read);
        let sent = write.write_all(&request);
        drop(write);
        if let Err(error) = sent {
            reaper.hangup(pid, token);
            let _ = helper.status.recv();
            return Err(error).context("send TTY child request");
        }

        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            let input = scope.spawn(|| {
                let result = pump_input(stream, &master, &done);
                if done.load(Ordering::Relaxed) {
                    return Ok(());
                }
                reaper.hangup(pid, token);
                result
            });
            let output = scope.spawn(|| {
                let result = pump_output(&master, stream);
                if result.is_err() {
                    reaper.hangup(pid, token);
                }
                result
            });

            let status = helper.status.recv().context("wait for TTY helper");
            // Preserve the PTY's remaining output before sending Exit.
            let output = output
                .join()
                .map_err(|_| anyhow::anyhow!("TTY output worker panicked"));
            done.store(true, Ordering::Relaxed);
            let _ = shutdown(stream, Shutdown::Read);
            let input = input
                .join()
                .map_err(|_| anyhow::anyhow!("TTY input worker panicked"));
            output??;
            input??;
            Ok(decode_status(status?))
        })
    }
}

pub fn set_write_timeout(stream: &File) -> Result<()> {
    set_socket_timeout(stream, Timeout::Send, Some(Duration::from_secs(15)))
        .context("set TTY send timeout")
}

fn resize(master: &File, cols: u16, rows: u16) -> Result<()> {
    ensure!(cols > 0 && rows > 0, "TTY dimensions must be nonzero");
    tcsetwinsize(
        master,
        Winsize {
            ws_col: cols,
            ws_row: rows,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .context("resize guest PTY")
}

fn pump_input(stream: &File, master: &File, done: &AtomicBool) -> Result<()> {
    while !done.load(Ordering::Relaxed) {
        match TtyFrame::read(stream) {
            Ok(Some(TtyFrame::Stdin(data))) => write_master(master, stream, &data, done)?,
            Ok(Some(TtyFrame::Resize { cols, rows })) => resize(master, cols, rows)?,
            Ok(None) => break,
            Ok(Some(_)) => bail!("unexpected TTY input frame"),
            Err(_) if done.load(Ordering::Relaxed) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn write_master(
    mut master: &File,
    stream: &File,
    mut data: &[u8],
    done: &AtomicBool,
) -> Result<()> {
    while !data.is_empty() && !done.load(Ordering::Relaxed) {
        match master.write(data) {
            Ok(0) => bail!("short PTY write"),
            Ok(count) => data = &data[count..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut fds = [
                    PollFd::new(master, PollFlags::OUT),
                    PollFd::new(stream, PollFlags::RDHUP),
                ];
                let timeout = Timespec {
                    tv_sec: 0,
                    tv_nsec: 50_000_000,
                };
                poll_retry(&mut fds, Some(&timeout))?;
                if fds[1]
                    .revents()
                    .intersects(PollFlags::RDHUP | PollFlags::HUP | PollFlags::ERR)
                {
                    bail!("TTY client disconnected");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(()),
            Err(error) => return Err(error).context("write guest PTY"),
        }
    }
    Ok(())
}

fn pump_output(mut master: &File, stream: &File) -> Result<()> {
    let mut buffer = [0; 8192];
    loop {
        match master.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => TtyFrame::Stdout(buffer[..count].to_vec()).write(stream)?,
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                poll_retry(&mut [PollFd::new(master, PollFlags::IN)], None)?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error).context("read guest PTY"),
        }
    }
}

fn poll_retry(fds: &mut [PollFd<'_>], timeout: Option<&Timespec>) -> rustix::io::Result<()> {
    loop {
        match poll(fds, timeout) {
            Err(Errno::INTR) => (),
            result => return result.map(|_| ()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_pair_applies_window_size_and_drains_output_after_slave_closes() {
        use rustix::termios::tcgetwinsize;
        use std::os::{fd::OwnedFd, unix::net::UnixStream};

        let defaults = ExecDefaults {
            env: vec![],
            workdir: "/".into(),
            agent_bin_dir: "/opt/agent/bin".into(),
        };
        let request = ExecRequest {
            cmd: vec!["/bin/sh".into()],
            env: vec![],
            workdir: None,
            timeout_secs: None,
        };
        let Session {
            master, mut slave, ..
        } = Session::prepare(request, &defaults, 80, 24).unwrap();
        resize(&master, 101, 33).unwrap();
        let size = tcgetwinsize(&slave).unwrap();
        assert_eq!((size.ws_col, size.ws_row), (101, 33));
        slave.write_all(b"hello").unwrap();
        drop(slave);
        let (output, reader) = UnixStream::pair().unwrap();
        let socket = File::from(OwnedFd::from(output));
        pump_output(&master, &socket).unwrap();
        assert_eq!(
            TtyFrame::read(&reader).unwrap(),
            Some(TtyFrame::Stdout(b"hello".to_vec()))
        );
    }
}
