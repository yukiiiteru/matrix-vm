use std::{
    io::{self, BufReader, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result};
use matrix_core::{
    http::{self, Request, Response},
    storage,
};

use crate::daemon::Daemon;

const DASHBOARD: &str = include_str!("dashboard.html");
const MAX_WORKERS: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

enum WebResponse {
    Dashboard,
    Json(Response),
}

pub fn start(
    addr: SocketAddr,
    daemon: Arc<Daemon>,
    stop: &'static AtomicBool,
) -> Result<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind(addr).with_context(|| format!("bind web UI on {addr}"))?;
    let bound_addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let worker = thread::Builder::new()
        .name("matrixvmd-web".into())
        .spawn(move || serve(listener, &daemon, stop))?;
    Ok((bound_addr, worker))
}

fn serve(listener: TcpListener, daemon: &Arc<Daemon>, stop: &AtomicBool) {
    let mut workers: Vec<(JoinHandle<()>, Arc<TcpStream>)> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        for (worker, _) in workers.extract_if(.., |(worker, _)| worker.is_finished()) {
            let _ = worker.join();
        }
        if workers.len() == MAX_WORKERS {
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let daemon = Arc::clone(daemon);
                let stream = Arc::new(stream);
                let client = Arc::clone(&stream);
                match thread::Builder::new()
                    .name("matrixvmd-web-request".into())
                    .spawn(move || {
                        let _ = serve_connection(&daemon, &client);
                    }) {
                    Ok(worker) => workers.push((worker, stream)),
                    Err(error) => eprintln!("start web worker: {error}"),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => {
                eprintln!("accept web connection: {error}");
                break;
            }
        }
    }
    drop(listener);
    for (_, stream) in &workers {
        let _ = stream.shutdown(Shutdown::Both);
    }
    for (worker, _) in workers {
        let _ = worker.join();
    }
}

fn serve_connection(daemon: &Daemon, stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    // The shared parser's read_request wrapper is specific to UnixStream.
    handle(daemon, &mut BufReader::new(stream), stream)
}

fn handle(daemon: &Daemon, reader: &mut impl io::BufRead, writer: impl Write) -> io::Result<()> {
    let (response, head) = match http::read_buffered_request(reader) {
        Ok(request) => {
            let head = request.method == "HEAD";
            let response = route(daemon, &request).unwrap_or_else(|error| {
                eprintln!("read web dashboard data: {error:#}");
                WebResponse::Json(Response::error(500, "could not read dashboard data"))
            });
            (response, head)
        }
        Err(_) => (
            WebResponse::Json(Response::error(400, "invalid HTTP request")),
            false,
        ),
    };
    write_response(writer, &response, head)
}

fn route(daemon: &Daemon, request: &Request) -> Result<WebResponse> {
    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return Ok(WebResponse::Json(Response::error(
            405,
            "method not allowed",
        )));
    }
    let path = request.target.split('?').next().unwrap_or_default();
    let response = match path {
        "/" => return Ok(WebResponse::Dashboard),
        "/api/overview" => Response::from_json(200, &daemon.overview()?)?,
        "/healthz" => Response {
            status: 200,
            body: br#"{"ok":true}"#.to_vec(),
        },
        _ => {
            if let Some(id) = path.strip_prefix("/api/vms/")
                && storage::validate_name(id).is_ok()
                && let Some(vm) = daemon.inspect_vm(id)?
            {
                Response::from_json(200, &vm)?
            } else {
                Response::error(404, "not found")
            }
        }
    };
    Ok(WebResponse::Json(response))
}

fn write_response(mut writer: impl Write, response: &WebResponse, head: bool) -> io::Result<()> {
    let (status, content_type, body) = match response {
        WebResponse::Dashboard => (200, "text/html; charset=utf-8", DASHBOARD.as_bytes()),
        WebResponse::Json(response) => (
            response.status,
            "application/json",
            response.body.as_slice(),
        ),
    };
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    )?;
    if status == 405 {
        writer.write_all(b"Allow: GET, HEAD\r\n")?;
    }
    writer.write_all(b"\r\n")?;
    if !head {
        writer.write_all(body)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::tests::TestDaemon;
    use serde_json::{Value, json};
    use std::io::Read;

    #[test]
    fn dispatches_read_only_requests() {
        let daemon = TestDaemon::new();
        let send = |method, path| {
            let request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let mut response = Vec::new();
            handle(&daemon.0, &mut request.as_bytes(), &mut response).unwrap();
            String::from_utf8(response).unwrap()
        };

        let dashboard = send("GET", "/?view=live");
        let (headers, body) = dashboard.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(headers.contains("Content-Type: text/html; charset=utf-8"));
        assert_eq!(body, DASHBOARD);

        let overview = send("GET", "/api/overview?poll=1");
        let (headers, body) = overview.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(headers.contains("Cache-Control: no-store"));
        assert!(headers.contains("Content-Type: application/json"));
        let overview: Value = serde_json::from_str(body).unwrap();
        assert_eq!(overview["counts"]["total"], 0);
        assert_eq!(overview["vms"], json!([]));

        let health = send("GET", "/healthz");
        let (headers, body) = health.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
        assert_eq!(body, r#"{"ok":true}"#);
        assert_eq!(send("HEAD", "/healthz"), format!("{headers}\r\n\r\n"));

        for path in ["/missing", "/api/vms/missing", "/api/vms/../example"] {
            assert!(send("GET", path).starts_with("HTTP/1.1 404 Not Found\r\n"));
        }
        let denied = send("POST", "/api/overview");
        assert!(denied.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        assert!(denied.contains("\r\nAllow: GET, HEAD\r\n"));
    }

    #[test]
    fn serves_tcp_and_stops_with_an_open_connection() -> Result<()> {
        static STOP: AtomicBool = AtomicBool::new(false);
        let daemon = TestDaemon::new();
        let (addr, worker) = match start("127.0.0.1:0".parse()?, Arc::clone(&daemon.0), &STOP) {
            Ok(server) => server,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied) =>
            {
                eprintln!("skipping loopback listener test: {error:#}");
                return Ok(());
            }
            Err(error) => return Err(error),
        };

        let response = (|| -> io::Result<_> {
            let mut stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            stream.set_write_timeout(Some(IO_TIMEOUT))?;
            stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
            let mut response = String::new();
            stream.read_to_string(&mut response)?;
            let idle = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
            Ok((response, idle))
        })();
        STOP.store(true, Ordering::Relaxed);
        worker.join().unwrap();
        let (response, _idle) = response?;
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("\r\nConnection: close\r\n"));
        assert!(response.ends_with("\r\n\r\n{\"ok\":true}"));
        Ok(())
    }
}
