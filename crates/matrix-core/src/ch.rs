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
        let disks: Vec<_> = self
            .disks
            .iter()
            .map(|disk| {
                json!({
                    "path": disk.path, "readonly": disk.readonly, "direct": false,
                    "serial": disk.serial, "image_type": "Raw",
                })
            })
            .collect();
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
        let response = http::call(
            &self.socket,
            method,
            &format!("/api/v1/{endpoint}"),
            body,
            Duration::from_secs(5),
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
