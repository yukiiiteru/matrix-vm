use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http;

pub struct Disk {
    pub path: PathBuf,
    pub readonly: bool,
    pub serial: String,
}

impl Disk {
    fn payload(&self) -> Value {
        json!({
            "path": self.path, "readonly": self.readonly, "direct": false,
            "serial": self.serial, "image_type": "Raw",
        })
    }
}

#[derive(Serialize)]
pub struct Network<'a> {
    pub tap: &'a str,
    pub mac: &'a str,
}

pub struct VmConfig<'a> {
    pub kernel: &'a Path,
    pub initramfs: &'a Path,
    pub vsock: &'a Path,
    pub serial: &'a Path,
    pub vcpus: u8,
    pub memory_bytes: u64,
    pub disks: Vec<Disk>,
    pub network: Option<Network<'a>>,
}

impl VmConfig<'_> {
    pub fn payload(&self) -> Value {
        let disks: Vec<_> = self.disks.iter().map(Disk::payload).collect();
        let net: Vec<_> = self.network.iter().collect();
        json!({
            "payload": { "kernel": self.kernel, "initramfs": self.initramfs,
                         "cmdline": "console=ttyS0 rdinit=/init" },
            "cpus": { "boot_vcpus": self.vcpus, "max_vcpus": self.vcpus },
            "memory": { "size": self.memory_bytes },
            "disks": disks,
            "net": net,
            "serial": { "mode": "File", "file": self.serial },
            "console": { "mode": "Off" },
            "vsock": { "cid": 3, "socket": self.vsock },
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct VmInfo {
    pub state: String,
}

pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    pub fn wait_for_api(&self, check_process: impl Fn() -> Result<()>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            check_process()?;
            match self.call("GET", "vmm.ping", &[]) {
                Ok(_) => return Ok(()),
                Err(err) if Instant::now() >= deadline => {
                    return Err(err).context("waiting for Cloud Hypervisor API");
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn call(&self, method: &str, endpoint: &str, body: &[u8]) -> Result<Vec<u8>> {
        self.call_with_timeout(method, endpoint, body, Duration::from_secs(5))
    }

    fn call_with_timeout(
        &self,
        method: &str,
        endpoint: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let response = http::call(
            &self.socket,
            method,
            &format!("/api/v1/{endpoint}"),
            body,
            timeout,
        )
        .with_context(|| format!("Cloud Hypervisor {endpoint}"))?;
        ensure!(
            (200..300).contains(&response.status),
            "Cloud Hypervisor {endpoint}: HTTP {} {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        );
        Ok(response.body)
    }

    pub fn vm_create(&self, config: &VmConfig<'_>) -> Result<()> {
        self.call("PUT", "vm.create", &serde_json::to_vec(&config.payload())?)?;
        Ok(())
    }

    pub fn vm_boot(&self) -> Result<()> {
        self.call("PUT", "vm.boot", &[])?;
        Ok(())
    }

    pub fn vm_shutdown(&self) -> Result<()> {
        self.call("PUT", "vm.shutdown", &[])?;
        Ok(())
    }

    pub fn vm_pause(&self) -> Result<()> {
        self.call("PUT", "vm.pause", &[])?;
        Ok(())
    }

    pub fn vm_resume(&self) -> Result<()> {
        self.call("PUT", "vm.resume", &[])?;
        Ok(())
    }

    pub fn vm_snapshot(&self, dest_dir: &Path) -> Result<()> {
        let body = json!({ "destination_url": file_url(dest_dir)? });
        self.call_with_timeout(
            "PUT",
            "vm.snapshot",
            &serde_json::to_vec(&body)?,
            Duration::from_secs(120),
        )?;
        Ok(())
    }

    pub fn vm_restore(&self, staged_dir: &Path) -> Result<()> {
        let body = json!({
            "source_url": file_url(staged_dir)?,
            "memory_restore_mode": "CopyOnWrite",
            "prefault": false,
        });
        self.call_with_timeout(
            "PUT",
            "vm.restore",
            &serde_json::to_vec(&body)?,
            Duration::from_secs(120),
        )?;
        Ok(())
    }

    pub fn vm_add_disk(&self, disk: &Disk) -> Result<()> {
        self.call("PUT", "vm.add-disk", &serde_json::to_vec(&disk.payload())?)?;
        Ok(())
    }

    pub fn vm_add_net(&self, net: &Network<'_>) -> Result<()> {
        self.call("PUT", "vm.add-net", &serde_json::to_vec(net)?)?;
        Ok(())
    }

    pub fn vmm_shutdown(&self) -> Result<()> {
        self.call("PUT", "vmm.shutdown", &[])?;
        Ok(())
    }

    pub fn vm_info(&self) -> Result<VmInfo> {
        Ok(serde_json::from_slice(&self.call(
            "GET",
            "vm.info",
            &[],
        )?)?)
    }
}

fn file_url(path: &Path) -> Result<String> {
    let absolute;
    let path = if path.is_absolute() {
        path
    } else {
        absolute = std::env::current_dir()?.join(path);
        &absolute
    };
    let path = path
        .to_str()
        .context("Cloud Hypervisor snapshot path must be UTF-8")?;
    Ok(format!("file://{path}"))
}
