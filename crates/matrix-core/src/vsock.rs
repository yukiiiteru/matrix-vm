use std::io::{Read, Write};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::model::{ExecRequest, TimingSpan};

pub const GUEST_PORT: u32 = 5000;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_TTY_FRAME: usize = 64 * 1024;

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
    ExecTty {
        cmd: Vec<String>,
        env: Vec<String>,
        workdir: Option<String>,
        cols: u16,
        rows: u16,
    },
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

#[derive(Debug, PartialEq, Eq)]
pub enum TtyFrame {
    Stdin(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Stdout(Vec<u8>),
    Exit(i32),
    Error(String),
}

impl TtyFrame {
    pub fn read(mut stream: impl Read) -> Result<Option<Self>> {
        let mut header = [0; 5];
        loop {
            match stream.read(&mut header[..1]) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => (),
                Err(error) => return Err(error.into()),
            }
        }
        stream.read_exact(&mut header[1..])?;
        let length = u32::from_be_bytes(header[1..].try_into()?) as usize;
        match header[0] {
            0x01 | 0x03 | 0x05 => ensure!(length <= MAX_TTY_FRAME, "TTY frame too large"),
            0x02 | 0x04 => ensure!(length == 4, "invalid TTY control frame length"),
            tag => bail!("unknown TTY frame tag {tag:#x}"),
        }
        let mut payload = vec![0; length];
        stream.read_exact(&mut payload)?;
        Ok(Some(match header[0] {
            0x01 => Self::Stdin(payload),
            0x02 => Self::Resize {
                cols: u16::from_be_bytes(payload[..2].try_into()?),
                rows: u16::from_be_bytes(payload[2..].try_into()?),
            },
            0x03 => Self::Stdout(payload),
            0x04 => Self::Exit(i32::from_be_bytes(payload.as_slice().try_into()?)),
            0x05 => Self::Error(String::from_utf8(payload)?),
            _ => unreachable!("tag checked"),
        }))
    }

    pub fn write(&self, mut stream: impl Write) -> Result<()> {
        let mut dimensions = [0; 4];
        let exit;
        let (tag, payload): (_, &[u8]) = match self {
            Self::Stdin(data) => (0x01, data),
            Self::Resize { cols, rows } => {
                dimensions[..2].copy_from_slice(&cols.to_be_bytes());
                dimensions[2..].copy_from_slice(&rows.to_be_bytes());
                (0x02, &dimensions)
            }
            Self::Stdout(data) => (0x03, data),
            Self::Exit(code) => {
                exit = code.to_be_bytes();
                (0x04, &exit)
            }
            Self::Error(message) => (0x05, message.as_bytes()),
        };
        ensure!(payload.len() <= MAX_TTY_FRAME, "TTY frame too large");
        let mut header = [tag; 5];
        header[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        stream.write_all(&header)?;
        stream.write_all(payload)?;
        Ok(())
    }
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
            let mut stream = self.send(request, timeout)?;
            read_frame(&mut stream)
        }

        pub fn open_tty(
            &self,
            request: &GuestRequest,
            timeout: Duration,
        ) -> Result<BufReader<UnixStream>> {
            let mut stream = self.send(request, timeout)?;
            read_frame::<GuestResponse>(&mut stream)?.into_result()?;
            stream.get_ref().set_read_timeout(None)?;
            stream.get_ref().set_write_timeout(Some(timeout))?;
            Ok(stream)
        }

        fn send(&self, request: &GuestRequest, timeout: Duration) -> Result<BufReader<UnixStream>> {
            let mut stream = connect(&self.socket)?;
            stream.get_ref().set_read_timeout(Some(timeout))?;
            write_frame(stream.get_mut(), request)?;
            Ok(stream)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tty_frames_match_wire_format_and_keep_binary_payloads() {
        let cases = [
            (TtyFrame::Stdin(vec![0, 0xff]), vec![1, 0, 0, 0, 2, 0, 0xff]),
            (
                TtyFrame::Resize {
                    cols: 257,
                    rows: 24,
                },
                vec![2, 0, 0, 0, 4, 1, 1, 0, 24],
            ),
            (
                TtyFrame::Stdout(vec![0x1b, 0]),
                vec![3, 0, 0, 0, 2, 0x1b, 0],
            ),
            (
                TtyFrame::Exit(-7),
                vec![4, 0, 0, 0, 4, 0xff, 0xff, 0xff, 0xf9],
            ),
            (
                TtyFrame::Error("error".into()),
                vec![5, 0, 0, 0, 5, b'e', b'r', b'r', b'o', b'r'],
            ),
        ];
        let mut buffer = Vec::new();
        for (frame, expected) in &cases {
            let start = buffer.len();
            frame.write(&mut buffer).unwrap();
            assert_eq!(&buffer[start..], expected);
        }
        let mut input = buffer.as_slice();
        for (frame, _) in cases {
            assert_eq!(TtyFrame::read(&mut input).unwrap(), Some(frame));
        }
        assert_eq!(TtyFrame::read(&mut input).unwrap(), None);
    }

    #[test]
    fn tty_frames_reject_invalid_lengths_tags_and_truncation() {
        for bad in [
            &[0xff, 0, 0, 0, 0][..],
            &[1, 0, 1, 0, 1],
            &[2, 0, 0, 0, 1, 0],
            &[4, 0, 0, 0, 4, 0, 0],
            &[5, 0, 0, 0, 1, 0xff],
        ] {
            assert!(TtyFrame::read(bad).is_err());
        }
    }
}
