use std::{
    collections::HashMap,
    ffi::CString,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
    ptr, thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use matrix_core::{model::TimingSpan, telemetry::guest_span};

pub const SANDBOX: &str = "/mnt/sandbox";

pub fn mount(
    source: Option<&str>,
    dir: &str,
    fs_type: Option<&str>,
    flags: libc::c_ulong,
    options: Option<&str>,
) -> Result<()> {
    let cstr = |input: Option<&str>| input.map(CString::new).transpose();
    let source = cstr(source)?;
    let target = CString::new(dir)?;
    let fs_type = cstr(fs_type)?;
    let options = cstr(options)?;
    let as_ptr = |s: &Option<CString>| s.as_ref().map_or(ptr::null(), |s| s.as_ptr());
    let outcome = unsafe {
        libc::mount(
            as_ptr(&source),
            target.as_ptr(),
            as_ptr(&fs_type),
            flags,
            as_ptr(&options).cast(),
        )
    };
    if outcome != 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("mount {dir}"));
    }
    Ok(())
}

pub fn bootstrap() -> Result<()> {
    for (filesystem, target) in [("proc", "/proc"), ("sysfs", "/sys"), ("devtmpfs", "/dev")] {
        fs::create_dir_all(target)?;
        mount(Some(filesystem), target, Some(filesystem), 0, None)?;
    }
    fs::create_dir_all("/dev/pts")?;
    mount(
        Some("devpts"),
        "/dev/pts",
        Some("devpts"),
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some("mode=0620,ptmxmode=0666"),
    )?;
    for (target, link) in [
        ("/proc/self/fd", "/dev/fd"),
        ("/proc/self/fd/0", "/dev/stdin"),
        ("/proc/self/fd/1", "/dev/stdout"),
        ("/proc/self/fd/2", "/dev/stderr"),
    ] {
        match symlink(target, link) {
            Ok(()) => (),
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists
                    && fs::read_link(link)? == Path::new(target) => {}
            Err(err) => return Err(err).with_context(|| format!("link {link}")),
        }
    }
    for path in ["/mnt/task", "/mnt/rw", SANDBOX, "/opt/agent", "/etc"] {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

#[derive(Default)]
pub struct SandboxMounts {
    paths: Vec<String>,
}

impl SandboxMounts {
    fn add(
        &mut self,
        source: &str,
        target: &str,
        fs_type: Option<&str>,
        flags: libc::c_ulong,
        options: Option<&str>,
    ) -> Result<()> {
        mount(Some(source), target, fs_type, flags, options)?;
        self.paths.push(target.to_owned());
        Ok(())
    }

    pub fn compose(
        &mut self,
        task_serials: &[String],
        agent_serial: &str,
        rw_serial: &str,
        origin: Instant,
    ) -> Result<Vec<TimingSpan>> {
        ensure!(
            self.paths.is_empty(),
            "previous sandbox mounts are still active"
        );
        ensure!(
            !task_serials.is_empty(),
            "at least one task layer is required"
        );
        for (index, serial) in task_serials.iter().enumerate() {
            ensure!(
                *serial == format!("task-{index}"),
                "unexpected task disk serial {serial}"
            );
        }
        ensure!(
            agent_serial == "agent" && rw_serial == "rw-scratch",
            "unexpected agent or writable disk serial"
        );
        let start = Instant::now();
        let devices = wait_for_devices(
            task_serials
                .iter()
                .map(String::as_str)
                .chain([agent_serial, rw_serial]),
        )?;
        let mut targets = Vec::with_capacity(task_serials.len());
        for serial in task_serials {
            let target = format!("/mnt/task/{serial}");
            fs::create_dir_all(&target)?;
            self.add(
                &devices[serial.as_str()],
                &target,
                Some("erofs"),
                libc::MS_RDONLY,
                None,
            )?;
            targets.push(target);
        }
        self.add(
            &devices[agent_serial],
            "/opt/agent",
            Some("erofs"),
            libc::MS_RDONLY,
            None,
        )?;
        self.add(&devices[rw_serial], "/mnt/rw", Some("ext4"), 0, None)?;
        fs::create_dir_all("/mnt/rw/upper")?;
        fs::create_dir_all("/mnt/rw/work")?;
        let mut spans = vec![guest_span("guest_mount_devices", origin, start)];

        let start = Instant::now();
        targets.reverse();
        let options = format!(
            "lowerdir={},upperdir=/mnt/rw/upper,workdir=/mnt/rw/work",
            targets.join(":")
        );
        self.add("overlay", SANDBOX, Some("overlay"), 0, Some(&options))?;
        spans.push(guest_span("guest_mount_overlay", origin, start));

        let start = Instant::now();
        for relative in ["opt", "opt/agent", "sys", "dev", "proc", "etc"] {
            ensure_directory(&Path::new(SANDBOX).join(relative))?;
        }
        self.add(
            "sysfs",
            "/mnt/sandbox/sys",
            Some("sysfs"),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            None,
        )?;
        mount(
            None,
            "/mnt/sandbox/sys",
            None,
            libc::MS_BIND
                | libc::MS_REMOUNT
                | libc::MS_RDONLY
                | libc::MS_NOSUID
                | libc::MS_NODEV
                | libc::MS_NOEXEC,
            None,
        )?;
        self.add(
            "/dev",
            "/mnt/sandbox/dev",
            None,
            libc::MS_BIND | libc::MS_REC,
            None,
        )?;
        // The recursive bind brings across the devpts mount made in bootstrap().
        self.paths.push("/mnt/sandbox/dev/pts".into());
        ensure_directory(Path::new("/mnt/sandbox/dev/shm"))?;
        self.add(
            "tmpfs",
            "/mnt/sandbox/dev/shm",
            Some("tmpfs"),
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=1777"),
        )?;
        self.add(
            "/opt/agent",
            "/mnt/sandbox/opt/agent",
            None,
            libc::MS_BIND,
            None,
        )?;
        mount(
            None,
            "/mnt/sandbox/opt/agent",
            None,
            libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
            None,
        )?;
        spans.push(guest_span("guest_mount_virtfs", origin, start));
        Ok(spans)
    }

    pub fn unmount(&mut self) -> Result<()> {
        // Reverse mount order keeps devpts ahead of /dev and overlay ahead of its backing disks.
        let mut first_error = None;
        self.paths.reverse();
        self.paths.retain(|path| {
            let cpath = CString::new(path.as_bytes()).expect("mount paths contain no NUL");
            if unsafe { libc::umount2(cpath.as_ptr(), 0) } == 0 {
                return false;
            }
            first_error.get_or_insert_with(|| {
                anyhow::anyhow!("unmount {path}: {}", io::Error::last_os_error())
            });
            true
        });
        self.paths.reverse();
        first_error.map_or(Ok(()), Err)
    }
}

pub fn ensure_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(metadata.is_dir(), "{} is not a directory", path.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir(path)?,
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn wait_for_devices<'a>(serials: impl Iterator<Item = &'a str>) -> Result<HashMap<String, String>> {
    let serials: Vec<_> = serials.collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut devices = HashMap::new();
        for entry in fs::read_dir("/sys/block")? {
            let entry = entry?;
            if !entry.file_name().as_bytes().starts_with(b"vd") {
                continue;
            }
            let serial = match fs::read_to_string(entry.path().join("serial")) {
                Ok(serial) => serial,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let node = PathBuf::from("/dev").join(entry.file_name());
            if serials.contains(&serial.trim()) && node.exists() {
                ensure!(
                    devices
                        .insert(
                            serial.trim().to_owned(),
                            node.to_string_lossy().into_owned()
                        )
                        .is_none(),
                    "duplicate block device serial {}",
                    serial.trim()
                );
            }
        }
        let missing: Vec<_> = serials
            .iter()
            .filter(|serial| !devices.contains_key(**serial))
            .copied()
            .collect();
        if missing.is_empty() {
            return Ok(devices);
        }
        ensure!(
            Instant::now() < deadline,
            "missing block device(s): {}",
            missing.join(", ")
        );
        thread::sleep(Duration::from_millis(20));
    }
}
