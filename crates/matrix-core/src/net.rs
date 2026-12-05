use std::{collections::HashSet, fs, io, net::Ipv4Addr, path::Path, process::Command};

use anyhow::{Result, bail, ensure};

use crate::storage::run;

pub const BRIDGE: &str = "matrixbr0";
pub const GATEWAY: &str = "172.26.0.1";

const START: u16 = 2;
const END: u16 = 0xfefe;

#[derive(Default)]
pub struct IpPool {
    in_use: HashSet<Ipv4Addr>,
}

impl IpPool {
    pub fn reserve(&mut self, ip: Ipv4Addr) -> Result<()> {
        let [a, b, c, d] = ip.octets();
        ensure!(
            a == 172 && b == 26 && (START..=END).contains(&u16::from_be_bytes([c, d])),
            "IP {ip} is outside the matrix bridge pool"
        );
        ensure!(self.in_use.insert(ip), "IP {ip} already reserved");
        Ok(())
    }

    pub fn allocate(&mut self) -> Result<Ipv4Addr> {
        for host in START..=END {
            let [hi, lo] = host.to_be_bytes();
            let ip = Ipv4Addr::new(172, 26, hi, lo);
            if self.in_use.insert(ip) {
                return Ok(ip);
            }
        }
        bail!("matrix bridge IP pool exhausted")
    }

    pub fn release(&mut self, ip: Ipv4Addr) {
        self.in_use.remove(&ip);
    }
}

pub fn mac_for(ip: Ipv4Addr) -> String {
    let [_, _, hi, lo] = ip.octets();
    format!("02:4d:56:00:{hi:02x}:{lo:02x}")
}

pub fn tap_name(vm_id: &str) -> String {
    let hash = vm_id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    format!("mtap-{:010x}", hash & 0xff_ffff_ffff)
}

pub fn create_tap(tap: &str) -> Result<()> {
    run(Command::new("ip").args(["tuntap", "add", "dev", tap, "mode", "tap"]))
}

pub fn attach_tap(tap: &str) -> Result<()> {
    run(Command::new("ip").args(["link", "set", "dev", tap, "master", BRIDGE]))?;
    run(Command::new("bridge").args(["link", "set", "dev", tap, "isolated", "on"]))?;
    run(Command::new("ip").args(["link", "set", "dev", tap, "up"]))
}

pub fn check_bridge() -> Result<()> {
    ensure!(
        Path::new("/sys/class/net")
            .join(BRIDGE)
            .join("bridge")
            .is_dir(),
        "bridge {BRIDGE} is missing; run scripts/setup-net.sh"
    );
    Ok(())
}

pub fn delete_tap(tap: &str) -> Result<()> {
    let path = Path::new("/sys/class/net").join(tap).join("tun_flags");
    if !path.try_exists()? {
        return Ok(());
    }
    run(Command::new("ip").args(["tuntap", "del", "dev", tap, "mode", "tap"]))
}

pub fn existing_taps() -> Result<Vec<String>> {
    fs::read_dir("/sys/class/net")?
        .filter_map(|entry| match entry {
            Ok(entry) => {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with("mtap-") {
                    return None;
                }
                match fs::read_to_string(entry.path().join("tun_flags")) {
                    Ok(flags) => u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
                        .ok()
                        .filter(|flags| flags & 2 != 0)
                        .map(|_| Ok(name)),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                    Err(err) => Some(Err(err.into())),
                }
            }
            Err(err) => Some(Err(err.into())),
        })
        .collect()
}
