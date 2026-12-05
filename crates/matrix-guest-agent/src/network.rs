use std::{
    ffi::CString,
    fs, io,
    mem::{size_of, zeroed},
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

use crate::mounts::{SANDBOX, ensure_directory};

pub fn configure(ip_cidr: &str, gateway: &str, dns: &[String], mac: Option<&str>) -> Result<()> {
    let (ip, prefix) = ip_cidr
        .split_once('/')
        .context("expected an IPv4 address with prefix")?;
    let ip: Ipv4Addr = ip.parse()?;
    let prefix: u8 = prefix.parse()?;
    ensure!(prefix <= 32, "invalid IPv4 prefix");
    let gateway: Ipv4Addr = gateway.parse()?;
    let mut resolv = String::new();
    for address in dns {
        let address: std::net::IpAddr = address.parse()?;
        resolv.push_str(&format!("nameserver {address}\n"));
    }

    let nic = find_nic(mac)?;
    let index = interface_index(&nic)?;
    let socket = RouteSocket::connect()?;
    socket.bring_up(interface_index("lo")?)?;
    socket.address(
        interface_index("lo")?,
        Ipv4Addr::LOCALHOST,
        8,
        libc::RT_SCOPE_HOST,
    )?;
    socket.bring_up(index)?;
    socket.address(index, ip, prefix, libc::RT_SCOPE_UNIVERSE)?;
    socket.default_route(index, gateway)?;

    for dir in [
        Path::new("/etc").to_path_buf(),
        Path::new(SANDBOX).join("etc"),
    ] {
        ensure_directory(&dir)?;
        replace_file(&dir.join("hosts"), "127.0.0.1 localhost\n")?;
        replace_file(&dir.join("resolv.conf"), &resolv)?;
    }
    Ok(())
}

fn replace_file(path: &Path, content: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() || metadata.is_symlink() => fs::remove_file(path)?,
        Ok(_) => anyhow::bail!("{} is not a regular file or symlink", path.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    fs::write(path, content).with_context(|| format!("write {}", path.display()))
}

fn find_nic(mac: Option<&str>) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        for entry in fs::read_dir("/sys/class/net")? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid interface name"))?;
            if name == "lo" {
                continue;
            }
            if let Some(mac) = mac {
                let actual = fs::read_to_string(entry.path().join("address"))?;
                if !actual.trim().eq_ignore_ascii_case(mac) {
                    continue;
                }
            }
            return Ok(name);
        }
        ensure!(
            Instant::now() < deadline,
            "guest network interface with MAC {mac:?} not found"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn interface_index(name: &str) -> Result<u32> {
    let name = CString::new(name)?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::last_os_error()).context("look up interface index");
    }
    Ok(index)
}

struct RouteSocket(OwnedFd);

impl RouteSocket {
    fn connect() -> Result<Self> {
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("open route netlink socket");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut kernel: libc::sockaddr_nl = unsafe { zeroed() };
        kernel.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        let result = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&raw const kernel).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error()).context("connect route netlink socket");
        }
        let timeout = libc::timeval {
            tv_sec: 2,
            tv_usec: 0,
        };
        let result = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const timeout).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error()).context("set netlink timeout");
        }
        Ok(Self(fd))
    }

    fn bring_up(&self, index: u32) -> Result<()> {
        // ifinfomsg: family, pad, type, index, flags, change mask.
        let mut message = vec![0; 4];
        message.extend(index.to_ne_bytes());
        message.extend((libc::IFF_UP as u32).to_ne_bytes());
        message.extend((libc::IFF_UP as u32).to_ne_bytes());
        self.request(libc::RTM_NEWLINK, 0, &message)
            .context("bring interface up")
    }

    fn address(&self, index: u32, address: Ipv4Addr, prefix: u8, scope: u8) -> Result<()> {
        // ifaddrmsg: family, prefix length, flags, scope, index.
        let mut message = vec![libc::AF_INET as u8, prefix, 0, scope];
        message.extend(index.to_ne_bytes());
        attribute(&mut message, libc::IFA_LOCAL, &address.octets());
        attribute(&mut message, libc::IFA_ADDRESS, &address.octets());
        self.request(
            libc::RTM_NEWADDR,
            libc::NLM_F_CREATE | libc::NLM_F_REPLACE,
            &message,
        )
        .with_context(|| format!("assign {address}/{prefix}"))
    }

    fn default_route(&self, index: u32, gateway: Ipv4Addr) -> Result<()> {
        // rtmsg: family, three lengths/TOS bytes, table, protocol, scope, type, flags.
        let mut message = vec![
            libc::AF_INET as u8,
            0,
            0,
            0,
            libc::RT_TABLE_MAIN,
            libc::RTPROT_BOOT,
            libc::RT_SCOPE_UNIVERSE,
            libc::RTN_UNICAST,
        ];
        message.extend(0_u32.to_ne_bytes());
        attribute(&mut message, libc::RTA_GATEWAY, &gateway.octets());
        attribute(&mut message, libc::RTA_OIF, &index.to_ne_bytes());
        self.request(
            libc::RTM_NEWROUTE,
            libc::NLM_F_CREATE | libc::NLM_F_REPLACE,
            &message,
        )
        .with_context(|| format!("add default route via {gateway}"))
    }

    fn request(&self, kind: u16, flags: libc::c_int, payload: &[u8]) -> Result<()> {
        const HEADER: usize = 16;
        let mut bytes = Vec::with_capacity(HEADER + payload.len());
        bytes.extend(((HEADER + payload.len()) as u32).to_ne_bytes());
        bytes.extend(kind.to_ne_bytes());
        bytes.extend(((libc::NLM_F_REQUEST | libc::NLM_F_ACK | flags) as u16).to_ne_bytes());
        bytes.extend(1_u32.to_ne_bytes());
        bytes.extend(0_u32.to_ne_bytes());
        bytes.extend_from_slice(payload);
        let fd = self.0.as_raw_fd();
        let sent = unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), 0) };
        if sent < 0 {
            return Err(io::Error::last_os_error()).context("send route netlink request");
        }
        ensure!(sent as usize == bytes.len(), "short netlink request");
        let mut reply = [0u8; 4096];
        let received = loop {
            let count = unsafe { libc::recv(fd, reply.as_mut_ptr().cast(), reply.len(), 0) };
            if count >= 0 {
                break count as usize;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("read route netlink acknowledgment");
            }
        };
        ensure!(received >= HEADER + 4, "short netlink acknowledgment");
        let kind = u16::from_ne_bytes([reply[4], reply[5]]);
        let sequence = u32::from_ne_bytes(reply[8..12].try_into()?);
        ensure!(
            kind == libc::NLMSG_ERROR as u16 && sequence == 1,
            "unexpected netlink acknowledgment"
        );
        let error = i32::from_ne_bytes(reply[HEADER..HEADER + 4].try_into()?);
        if error != 0 {
            return Err(io::Error::from_raw_os_error(-error))
                .context("route netlink request rejected");
        }
        Ok(())
    }
}

fn attribute(message: &mut Vec<u8>, kind: u16, data: &[u8]) {
    let length = 4 + data.len();
    message.extend((length as u16).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend_from_slice(data);
    message.resize(message.len() + (length.next_multiple_of(4) - length), 0);
}
