use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    mem::size_of,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use matrix_core::{model::ExecRequest, vsock::TtyFrame};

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
        let master = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open("/dev/ptmx")
            .context("open PTY master")?;
        let unlock: libc::c_int = 0;
        let mut number: libc::c_uint = 0;
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK, &raw const unlock) } != 0
            || unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTN, &raw mut number) } != 0
        {
            return Err(io::Error::last_os_error()).context("unlock and locate PTY slave");
        }
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(format!("/dev/pts/{number}"))
            .context("open PTY slave")?;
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
        let (read, mut write) = request_pipe()?;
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
        let pid = helper.child.id() as libc::pid_t;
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
            unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_RD) };
            let input = input
                .join()
                .map_err(|_| anyhow::anyhow!("TTY input worker panicked"));
            output??;
            input??;
            Ok(decode_status(status?))
        })
    }
}

fn request_pipe() -> Result<(OwnedFd, File)> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error()).context("create TTY child request pipe");
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

pub fn set_write_timeout(stream: &File) -> Result<()> {
    let timeout = libc::timeval {
        tv_sec: 15,
        tv_usec: 0,
    };
    if unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const timeout).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("set TTY send timeout");
    }
    Ok(())
}

fn resize(master: &File, cols: u16, rows: u16) -> Result<()> {
    ensure!(cols > 0 && rows > 0, "TTY dimensions must be nonzero");
    let size = libc::winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) } != 0 {
        return Err(io::Error::last_os_error()).context("resize guest PTY");
    }
    Ok(())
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
                    libc::pollfd {
                        fd: master.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: stream.as_raw_fd(),
                        events: libc::POLLRDHUP,
                        revents: 0,
                    },
                ];
                poll(&mut fds, 50)?;
                if fds[1].revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0 {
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
                poll(
                    &mut [libc::pollfd {
                        fd: master.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    }],
                    -1,
                )?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error).context("read guest PTY"),
        }
    }
}

fn poll(fds: &mut [libc::pollfd], timeout: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_pair_applies_window_size_and_drains_output_after_slave_closes() {
        use std::os::unix::net::UnixStream;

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
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCGWINSZ, &raw mut size) },
            0
        );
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
