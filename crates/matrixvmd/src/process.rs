use std::{
    fs::{self, File},
    io,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
};

pub fn spawn(binary: &Path, dir: &Path) -> Result<Child> {
    let log = File::create(dir.join("vmm.log"))?;
    Command::new(binary)
        .arg("--api-socket")
        .arg(dir.join("ch.sock"))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("start {}", binary.display()))
}

fn matches_socket(pid: u32, socket: &Path) -> Result<bool> {
    let argv = match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(argv) => argv,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    let expected = socket.as_os_str().as_bytes();
    let mut args = argv.split(|byte| *byte == 0);
    while let Some(arg) = args.next() {
        if arg == b"--api-socket" {
            return Ok(args.next() == Some(expected));
        }
    }
    Ok(false)
}

pub fn locate(socket: &Path, saved_pid: Option<u32>) -> Result<Option<u32>> {
    if let Some(pid) = saved_pid
        && matches_socket(pid, socket)?
    {
        return Ok(Some(pid));
    }
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>()
            && matches_socket(pid, socket)?
        {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

pub fn check_child(child: &Mutex<Option<Child>>) -> Result<()> {
    let mut child = child.lock().unwrap();
    let child = child
        .as_mut()
        .context("Cloud Hypervisor child was not registered")?;
    if let Some(status) = child.try_wait()? {
        anyhow::bail!("Cloud Hypervisor exited with {status}; see vmm.log");
    }
    Ok(())
}

pub fn wait_or_kill(
    child: &Mutex<Option<Child>>,
    socket: &Path,
    saved_pid: Option<u32>,
) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(5);
    if let Some(process) = child.lock().unwrap().as_mut() {
        loop {
            if process.try_wait()?.is_some() {
                return Ok(false);
            }
            if Instant::now() >= deadline {
                if let Err(error) = process.kill()
                    && process.try_wait()?.is_none()
                {
                    return Err(error).context("kill Cloud Hypervisor child");
                }
                process.wait()?;
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    let Some(pid) = locate(socket, saved_pid)? else {
        return Ok(false);
    };
    let raw_pid = Pid::from_raw(pid.try_into()?).context("invalid recovered VMM PID")?;
    let pidfd = match pidfd_open(raw_pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(Errno::SRCH) => return Ok(false),
        Err(error) => {
            return Err(error).context("open pidfd for recovered Cloud Hypervisor process");
        }
    };
    if !matches_socket(pid, socket)? || poll_exit(&pidfd, Duration::from_secs(5))? {
        return Ok(false);
    }
    match pidfd_send_signal(&pidfd, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => (),
        Err(error) => return Err(error).context("kill recovered Cloud Hypervisor process"),
    }
    ensure!(
        poll_exit(&pidfd, Duration::from_secs(5))?,
        "recovered Cloud Hypervisor PID {pid} did not exit"
    );
    Ok(true)
}

fn poll_exit(pidfd: &OwnedFd, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    let mut fds = [PollFd::new(pidfd, PollFlags::IN)];
    loop {
        let remaining = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
        match poll(&mut fds, Some(&remaining)) {
            Ok(ready) => return Ok(ready > 0),
            Err(Errno::INTR) => (),
            Err(error) => return Err(error).context("wait for recovered Cloud Hypervisor process"),
        }
    }
}
