use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

pub struct Request {
    pub method: String,
    pub target: String,
    pub body: Vec<u8>,
}

impl Request {
    pub fn json<T: DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_slice(&self.body)?)
    }
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json<T: DeserializeOwned>(self) -> Result<T> {
        if !(200..300).contains(&self.status) {
            let message = serde_json::from_slice::<Value>(&self.body)
                .ok()
                .and_then(|json| json["error"].as_str().map(str::to_owned))
                .unwrap_or_else(|| String::from_utf8_lossy(&self.body).into_owned());
            bail!("HTTP {}: {}", self.status, message);
        }
        Ok(serde_json::from_slice(&self.body)?)
    }

    pub fn from_json(status: u16, body: &impl Serialize) -> Result<Self> {
        Ok(Self {
            status,
            body: serde_json::to_vec(body)?,
        })
    }

    pub fn error(status: u16, error: &str) -> Self {
        Self {
            status,
            body: json!({ "error": error }).to_string().into_bytes(),
        }
    }
}

fn read_message(stream: &UnixStream) -> Result<(String, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut header_bytes = 0;
    let mut read_line = || -> Result<String> {
        ensure!(header_bytes < MAX_HEADER, "HTTP header too large");
        let mut line = String::new();
        let n = reader
            .by_ref()
            .take((MAX_HEADER - header_bytes) as u64)
            .read_line(&mut line)?;
        ensure!(n > 0 && line.ends_with("\r\n"), "invalid HTTP header line");
        header_bytes += n;
        line.truncate(line.len() - 2);
        Ok(line)
    };
    let first_line = read_line()?;
    let mut length = None;
    loop {
        let line = read_line()?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').context("malformed HTTP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            ensure!(length.is_none(), "duplicate Content-Length");
            length = Some(value.trim().parse::<usize>()?);
        }
        ensure!(
            !name.eq_ignore_ascii_case("Transfer-Encoding"),
            "unsupported transfer encoding"
        );
    }
    let length = length.unwrap_or(0);
    ensure!(length <= MAX_BODY, "HTTP body too large");
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok((first_line, body))
}

pub fn read_request(stream: &UnixStream) -> Result<Request> {
    let (line, body) = read_message(stream)?;
    let mut fields = line.split_ascii_whitespace();
    let method = fields.next().context("missing HTTP method")?.to_owned();
    let target = fields.next().context("missing HTTP target")?.to_owned();
    ensure!(
        matches!(fields.next(), Some("HTTP/1.1" | "HTTP/1.0")) && fields.next().is_none(),
        "invalid HTTP request line"
    );
    Ok(Request {
        method,
        target,
        body,
    })
}

pub fn write_response(mut stream: &UnixStream, response: &Response) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        502 => "Bad Gateway",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason,
        response.body.len()
    )?;
    stream.write_all(&response.body)?;
    Ok(())
}

pub fn call(
    socket: &Path,
    method: &str,
    target: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<Response> {
    let mut stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    let (line, body) = read_message(&stream)?;
    let mut fields = line.split_ascii_whitespace();
    ensure!(
        matches!(fields.next(), Some("HTTP/1.1" | "HTTP/1.0")),
        "invalid HTTP response"
    );
    let status = fields
        .next()
        .context("missing HTTP response code")?
        .parse()?;
    Ok(Response { status, body })
}
