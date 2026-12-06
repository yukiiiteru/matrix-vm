use std::{
    cmp::Reverse,
    collections::{HashMap, hash_map::Entry},
    fs, io,
    mem::{size_of, zeroed},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use matrix_core::{model::TimingSpan, telemetry::guest_span};

use crate::mounts::{mount, unmount_path};

struct MountedDisk {
    path: String,
    span: TimingSpan,
}

enum MountState {
    Mounting,
    Mounted(MountedDisk),
    Failed(String),
}

#[derive(Default)]
struct MountedMap {
    disks: HashMap<String, MountState>,
    stopping: bool,
}

pub struct BlockMounts {
    origin: Instant,
    shared: (Mutex<MountedMap>, Condvar),
}

impl BlockMounts {
    pub fn start(origin: Instant) -> Result<Arc<Self>> {
        // Bind before serving RPCs so events arriving immediately after restore are queued.
        let socket = uevent_socket()?;
        let mounts = Arc::new(Self {
            origin,
            shared: Default::default(),
        });
        let watcher = Arc::clone(&mounts);
        thread::Builder::new()
            .name("block-uevent".into())
            .spawn(move || watcher.watch(socket))?;
        Ok(mounts)
    }

    pub fn scan(&self) -> Result<()> {
        for entry in fs::read_dir("/sys/block")? {
            let entry = entry?;
            if let Some(name) = entry
                .file_name()
                .to_str()
                .filter(|name| is_virtio_disk(name))
            {
                self.mount_device(name)?;
            }
        }
        Ok(())
    }

    fn mount_device(&self, name: &str) -> Result<()> {
        let serial = match fs::read_to_string(Path::new("/sys/block").join(name).join("serial")) {
            Ok(serial) => serial,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).with_context(|| format!("read serial for {name}")),
        };
        let serial = serial.trim();
        let (path, filesystem, flags) = match serial {
            "agent" => ("/opt/agent".into(), "erofs", libc::MS_RDONLY),
            "rw-scratch" => ("/mnt/rw".into(), "ext4", 0),
            task if task.strip_prefix("task-").is_some_and(|index| {
                !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
            }) =>
            {
                (format!("/mnt/task/{task}"), "erofs", libc::MS_RDONLY)
            }
            _ => return Ok(()),
        };
        let device = format!("/dev/{name}");
        if !Path::new(&device).try_exists()? {
            return Ok(());
        }
        self.mount_once(serial, || {
            let start = Instant::now();
            fs::create_dir_all(&path)?;
            // devtmpfs can expose /dev/vdX microseconds before the block device is openable (ENXIO/ENOENT).
            for attempt in 0..10 {
                match mount(Some(&device), &path, Some(filesystem), flags, None) {
                    Ok(()) => {
                        return Ok(MountedDisk {
                            path,
                            span: guest_span(&format!("guest_mount_{serial}"), self.origin, start),
                        });
                    }
                    Err(error)
                        if attempt < 9
                            && error.downcast_ref::<io::Error>().is_some_and(|err| {
                                matches!(err.raw_os_error(), Some(libc::ENXIO | libc::ENOENT))
                            }) =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => return Err(error),
                }
            }
            unreachable!()
        });
        Ok(())
    }

    fn mount_once(&self, serial: &str, action: impl FnOnce() -> Result<MountedDisk>) {
        let (lock, changed) = &self.shared;
        {
            let mut map = lock.lock().unwrap();
            if map.stopping {
                return;
            }
            let Entry::Vacant(entry) = map.disks.entry(serial.to_owned()) else {
                return;
            };
            entry.insert(MountState::Mounting);
        }
        let state = match action() {
            Ok(disk) => MountState::Mounted(disk),
            Err(error) => {
                eprintln!("mount block device {serial}: {error:#}");
                MountState::Failed(format!("{error:#}"))
            }
        };
        lock.lock().unwrap().disks.insert(serial.into(), state);
        changed.notify_all();
    }

    pub fn wait(&self, serials: &[&str], timeout: Duration) -> Result<Vec<TimingSpan>> {
        let (lock, changed) = &self.shared;
        let deadline = Instant::now() + timeout;
        let mut map = lock.lock().unwrap();
        loop {
            let mut spans = Vec::with_capacity(serials.len());
            let mut missing = Vec::new();
            for serial in serials {
                match map.disks.get(*serial) {
                    Some(MountState::Mounted(disk)) => spans.push(disk.span.clone()),
                    Some(MountState::Failed(error)) => bail!("mount {serial}: {error}"),
                    _ => missing.push(*serial),
                }
            }
            if missing.is_empty() {
                return Ok(spans);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "timed out waiting for block device mounts: {}",
                    missing.join(", ")
                );
            }
            (map, _) = changed.wait_timeout(map, remaining).unwrap();
        }
    }

    pub fn stop(&self) {
        let (lock, changed) = &self.shared;
        let mut map = lock.lock().unwrap();
        map.stopping = true;
        while map
            .disks
            .values()
            .any(|state| matches!(state, MountState::Mounting))
        {
            map = changed.wait(map).unwrap();
        }
    }

    pub fn unmount(&self) -> Result<()> {
        let mut map = self.shared.0.lock().unwrap();
        let mut mounted: Vec<_> = map
            .disks
            .iter()
            .filter_map(|(serial, state)| match state {
                MountState::Mounted(disk) => Some((serial.clone(), disk.path.clone())),
                _ => None,
            })
            .collect();
        // Unmount the writable layer last. The caller has already tried the overlay.
        mounted.sort_unstable_by_key(|(_, path)| {
            (path == "/mnt/rw", Reverse(path.matches('/').count()))
        });
        let mut first_error = None;
        for (serial, path) in mounted {
            match unmount_path(&path) {
                Ok(()) => {
                    map.disks.remove(&serial);
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn watch(&self, socket: OwnedFd) {
        let mut buffer = [0; 8192];
        loop {
            let mut sender: libc::sockaddr_nl = unsafe { zeroed() };
            let mut length = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            let count = unsafe {
                libc::recvfrom(
                    socket.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    libc::MSG_TRUNC,
                    (&raw mut sender).cast(),
                    &mut length,
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ENOBUFS) {
                    if let Err(error) = self.scan() {
                        eprintln!("rescan block devices after uevent overflow: {error:#}");
                    }
                } else if error.kind() != io::ErrorKind::Interrupted {
                    eprintln!("receive block uevent: {error}");
                    thread::sleep(Duration::from_millis(50));
                }
            } else if sender.nl_family == libc::AF_NETLINK as libc::sa_family_t
                && sender.nl_pid == 0
            {
                if count as usize > buffer.len() {
                    if let Err(error) = self.scan() {
                        eprintln!("rescan block devices after truncated uevent: {error:#}");
                    }
                } else if let Some(name) = added_disk(&buffer[..count as usize])
                    && let Err(error) = self.mount_device(name)
                {
                    eprintln!("discover block device {name}: {error:#}");
                }
            }
        }
    }
}

fn is_virtio_disk(name: &str) -> bool {
    name.strip_prefix("vd").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_lowercase())
    })
}

fn added_disk(message: &[u8]) -> Option<&str> {
    let mut add = false;
    let mut block = false;
    let mut disk = false;
    let mut device = None;
    for field in message.split(|byte| *byte == 0) {
        match field {
            b"ACTION=add" => add = true,
            b"SUBSYSTEM=block" => block = true,
            b"DEVTYPE=disk" => disk = true,
            _ => {
                if let Some(name) = field.strip_prefix(b"DEVNAME=") {
                    device = std::str::from_utf8(name)
                        .ok()
                        .filter(|name| is_virtio_disk(name));
                }
            }
        }
    }
    if add && block && disk { device } else { None }
}

fn uevent_socket() -> Result<OwnedFd> {
    const NETLINK_KOBJECT_UEVENT: libc::c_int = 15;
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("open kobject uevent socket");
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut address: libc::sockaddr_nl = unsafe { zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address.nl_groups = 1;
    let result = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error()).context("bind kobject uevent multicast group 1");
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use std::sync::{Barrier, mpsc};

    use super::*;

    #[test]
    fn accepts_only_virtio_disk_add_events() {
        let event = |action, subsystem, kind, name| {
            format!(
                "add@/devices/pci/block/vda\0ACTION={action}\0SUBSYSTEM={subsystem}\0DEVTYPE={kind}\0DEVNAME={name}\0"
            )
        };
        assert_eq!(
            added_disk(event("add", "block", "disk", "vdaa").as_bytes()),
            Some("vdaa")
        );
        for args in [
            ("remove", "block", "disk", "vda"),
            ("add", "net", "disk", "vda"),
            ("add", "block", "partition", "vda1"),
            ("add", "block", "disk", "sda"),
            ("add", "block", "disk", "vd../vda"),
        ] {
            assert_eq!(
                added_disk(event(args.0, args.1, args.2, args.3).as_bytes()),
                None
            );
        }
    }

    #[test]
    fn only_one_caller_owns_a_mount_and_waiters_observe_its_result() {
        let mounts = BlockMounts {
            origin: Instant::now(),
            shared: Default::default(),
        };
        let release = Barrier::new(2);
        let (started, claimed) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                mounts.mount_once("task-0", || {
                    started.send(()).unwrap();
                    release.wait();
                    let span = guest_span("guest_mount_task-0", mounts.origin, Instant::now());
                    Ok(MountedDisk {
                        path: "/mnt/task/task-0".into(),
                        span,
                    })
                });
            });
            claimed.recv().unwrap();
            mounts.mount_once("task-0", || panic!("duplicate mount claim"));
            release.wait();
            assert_eq!(
                mounts
                    .wait(&["task-0"], Duration::from_secs(1))
                    .unwrap()
                    .len(),
                1
            );
        });
        mounts.mount_once("agent", || bail!("test mount failure"));
        let error = mounts
            .wait(&["rw-scratch", "agent"], Duration::ZERO)
            .unwrap_err();
        assert!(error.to_string().contains("test mount failure"));
        mounts.stop();
        mounts.mount_once("rw-scratch", || panic!("new mount after stop"));
    }
}
