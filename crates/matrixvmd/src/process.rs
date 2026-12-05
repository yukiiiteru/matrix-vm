use std::{
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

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
    let Some(pidfd) = open_pidfd(pid)? else {
        return Ok(false);
    };
    if !matches_socket(pid, socket)? || poll_exit(&pidfd, Duration::from_secs(5))? {
        return Ok(false);
    }
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0_u32,
        )
    };
    if sent != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("kill recovered Cloud Hypervisor process");
        }
    }
    ensure!(
        poll_exit(&pidfd, Duration::from_secs(5))?,
        "recovered Cloud Hypervisor PID {pid} did not exit"
    );
    Ok(true)
}

fn open_pidfd(pid: u32) -> Result<Option<OwnedFd>> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_u32) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(error).context("open pidfd for recovered Cloud Hypervisor process");
    }
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) }))
}

fn poll_exit(pidfd: &OwnedFd, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut poll = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as libc::c_int;
        let result = unsafe { libc::poll(&mut poll, 1, remaining) };
        if result >= 0 {
            return Ok(result > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("wait for recovered Cloud Hypervisor process");
        }
    }
}
