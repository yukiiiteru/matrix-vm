use std::{
    fs, io,
    os::unix::fs::symlink,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use matrix_core::{model::TimingSpan, telemetry::guest_span};
use nix::mount::{MsFlags, mount as mount_fs, umount};

use crate::hotplug::BlockMounts;

pub const SANDBOX: &str = "/mnt/sandbox";

pub fn mount(
    source: Option<&str>,
    dir: &str,
    fs_type: Option<&str>,
    flags: MsFlags,
    options: Option<&str>,
) -> Result<()> {
    mount_fs(source, dir, fs_type, flags, options)
        .map_err(io::Error::from)
        .with_context(|| format!("mount {dir}"))
}

pub fn bootstrap() -> Result<()> {
    for (filesystem, target) in [("proc", "/proc"), ("sysfs", "/sys"), ("devtmpfs", "/dev")] {
        fs::create_dir_all(target)?;
        mount(
            Some(filesystem),
            target,
            Some(filesystem),
            MsFlags::empty(),
            None,
        )?;
    }
    fs::create_dir_all("/dev/pts")?;
    mount(
        Some("devpts"),
        "/dev/pts",
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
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

pub struct SandboxMounts {
    blocks: Arc<BlockMounts>,
    paths: Vec<String>,
}

impl SandboxMounts {
    pub fn new(blocks: Arc<BlockMounts>) -> Self {
        Self {
            blocks,
            paths: Vec::new(),
        }
    }

    fn add(
        &mut self,
        source: &str,
        target: &str,
        fs_type: Option<&str>,
        flags: MsFlags,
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
        let serials: Vec<_> = task_serials
            .iter()
            .map(String::as_str)
            .chain([agent_serial, rw_serial])
            .collect();
        self.blocks.scan()?;
        let device_spans = self.blocks.wait(&serials, Duration::from_secs(5))?;
        let mut spans = vec![guest_span("guest_mount_devices", origin, start)];
        spans.extend(device_spans);

        let start = Instant::now();
        fs::create_dir_all("/mnt/rw/upper")?;
        fs::create_dir_all("/mnt/rw/work")?;
        let targets: Vec<_> = task_serials
            .iter()
            .rev()
            .map(|serial| format!("/mnt/task/{serial}"))
            .collect();
        let options = format!(
            "lowerdir={},upperdir=/mnt/rw/upper,workdir=/mnt/rw/work",
            targets.join(":")
        );
        self.add(
            "overlay",
            SANDBOX,
            Some("overlay"),
            MsFlags::empty(),
            Some(&options),
        )?;
        spans.push(guest_span("guest_mount_overlay", origin, start));

        let start = Instant::now();
        for relative in ["opt", "opt/agent", "sys", "dev", "proc", "etc"] {
            ensure_directory(&Path::new(SANDBOX).join(relative))?;
        }
        self.add(
            "sysfs",
            "/mnt/sandbox/sys",
            Some("sysfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
            None,
        )?;
        mount(
            None,
            "/mnt/sandbox/sys",
            None,
            MsFlags::MS_BIND
                | MsFlags::MS_REMOUNT
                | MsFlags::MS_RDONLY
                | MsFlags::MS_NOSUID
                | MsFlags::MS_NODEV
                | MsFlags::MS_NOEXEC,
            None,
        )?;
        self.add(
            "/dev",
            "/mnt/sandbox/dev",
            None,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None,
        )?;
        // The recursive bind brings across the devpts mount made in bootstrap().
        self.paths.push("/mnt/sandbox/dev/pts".into());
        ensure_directory(Path::new("/mnt/sandbox/dev/shm"))?;
        self.add(
            "tmpfs",
            "/mnt/sandbox/dev/shm",
            Some("tmpfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            Some("mode=1777"),
        )?;
        self.add(
            "/opt/agent",
            "/mnt/sandbox/opt/agent",
            None,
            MsFlags::MS_BIND,
            None,
        )?;
        mount(
            None,
            "/mnt/sandbox/opt/agent",
            None,
            MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
            None,
        )?;
        spans.push(guest_span("guest_mount_virtfs", origin, start));
        Ok(spans)
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.blocks.stop();
        let virtual_mounts = self.unmount_virtual();
        let block_mounts = self.blocks.unmount();
        virtual_mounts.and(block_mounts)
    }

    pub fn unmount_virtual(&mut self) -> Result<()> {
        // Reverse mount order keeps devpts ahead of /dev and overlay ahead of its backing disks.
        let mut first_error = None;
        self.paths.reverse();
        self.paths.retain(|path| {
            if let Err(error) = unmount_path(path) {
                first_error.get_or_insert(error);
                true
            } else {
                false
            }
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

pub fn unmount_path(path: &str) -> Result<()> {
    umount(path)
        .map_err(io::Error::from)
        .with_context(|| format!("unmount {path}"))
}
