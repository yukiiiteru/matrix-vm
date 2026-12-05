use std::io::{Read, Write};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::model::{ExecRequest, TimingSpan};

pub const GUEST_PORT: u32 = 5000;
const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum GuestRequest {
    Ping,
    DropCaches,
    ReseedRng {
        seed_hex: String,
    },
    MountSandbox {
        task_serials: Vec<String>,
        agent_serial: String,
        agent_bin_dir: String,
        rw_serial: String,
        default_env: Vec<String>,
        default_workdir: String,
    },
    ConfigureNet {
        ip_cidr: String,
        gateway: String,
        dns: Vec<String>,
        mac: Option<String>,
    },
    Exec(ExecRequest),
    Shutdown,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum GuestResponse {
    Ok {
        spans: Vec<TimingSpan>,
        payload: Value,
    },
    Err {
        message: String,
    },
}

impl GuestResponse {
    pub fn into_result(self) -> Result<(Vec<TimingSpan>, Value)> {
        match self {
            Self::Ok { spans, payload } => Ok((spans, payload)),
            Self::Err { message } => bail!("guest: {message}"),
        }
    }
}

pub fn read_frame<T: DeserializeOwned>(mut stream: impl Read) -> Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&length),
        "invalid vsock frame length {length}"
    );
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

pub fn write_frame(mut stream: impl Write, value: &impl Serialize) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    ensure!(body.len() <= MAX_FRAME, "vsock frame too large");
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)?;
    Ok(())
}

#[cfg(feature = "host")]
pub use host::Client;

#[cfg(feature = "host")]
mod host {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        os::unix::net::UnixStream,
        path::{Path, PathBuf},
        thread,
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result, ensure};

    use super::{GUEST_PORT, GuestRequest, GuestResponse, read_frame, write_frame};

    pub struct Client {
        socket: PathBuf,
    }

    impl Client {
        pub fn new(socket: PathBuf) -> Self {
            Self { socket }
        }

        pub fn call(&self, request: &GuestRequest, timeout: Duration) -> Result<GuestResponse> {
            let mut stream = connect(&self.socket)?;
            stream.get_ref().set_read_timeout(Some(timeout))?;
            write_frame(stream.get_mut(), request)?;
            read_frame(stream)
        }

        pub fn wait_ready(&self, timeout: Duration) -> Result<GuestResponse> {
            let deadline = Instant::now() + timeout;
            let mut delay = Duration::from_millis(10);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match self.call(
                    &GuestRequest::Ping,
                    remaining.clamp(Duration::from_millis(1), Duration::from_secs(1)),
                ) {
                    Ok(response @ GuestResponse::Ok { .. }) => return Ok(response),
                    result if Instant::now() >= deadline => {
                        result
                            .and_then(GuestResponse::into_result)
                            .context("waiting for guest Ping")?;
                        unreachable!("successful guest Ping returned above")
                    }
                    _ => {
                        thread::sleep(
                            delay.min(deadline.saturating_duration_since(Instant::now())),
                        );
                        delay = (delay * 2).min(Duration::from_millis(250));
                    }
                }
            }
        }
    }

    fn connect(path: &Path) -> Result<BufReader<UnixStream>> {
        let mut stream =
            UnixStream::connect(path).with_context(|| format!("connect to {}", path.display()))?;
        let timeout = Some(Duration::from_secs(1));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        writeln!(stream, "CONNECT {GUEST_PORT}")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.by_ref().take(128).read_line(&mut line)?;
        let port = line
            .strip_suffix('\n')
            .and_then(|line| line.strip_prefix("OK "))
            .and_then(|port| port.parse::<u32>().ok());
        ensure!(
            port.is_some(),
            "Cloud Hypervisor vsock handshake failed: {line:?}"
        );
        Ok(reader)
    }
}
