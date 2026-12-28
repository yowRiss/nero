//! Shared helpers for integration tests: test server lifecycle, captured logs,
//! raw HTTP/1.1 client, and TLS client.
#![allow(dead_code)]

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nero::config::parse_config_str_with_base;
use nero::logger::Logger;
use nero::metrics::Metrics;
use nero::model::Config;
use nero::server::{self, RunningServer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// A writer that appends to a shared buffer so tests can inspect logs.
pub struct SharedWriter(pub Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Start a server from TOML (resolving relative paths against `base`).
pub async fn start_server(toml: &str, base: &Path) -> TestServer {
    let (config, warnings) = match parse_config_str_with_base(toml, base) {
        Ok(v) => v,
        Err(e) => panic!("invalid test configuration: {e}"),
    };
    let _ = warnings;
    start_config(config).await
}

/// Start a server from an already-built config snapshot.
pub async fn start_config(config: Arc<Config>) -> TestServer {
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(&config.logging, Box::new(SharedWriter(logs.clone())));
    let running = match server::start(config.clone(), logger.clone()).await {
        Ok(r) => r,
        Err(e) => panic!("server failed to start: {e}"),
    };
    TestServer {
        config,
        running,
        logger,
        logs,
    }
}

pub struct TestServer {
    pub config: Arc<Config>,
    pub running: RunningServer,
    pub logger: Arc<Logger>,
    pub logs: Arc<Mutex<Vec<u8>>>,
}

impl TestServer {
    pub fn data_addr(&self) -> SocketAddr {
        self.running.data_addrs()[0]
    }

    pub fn data_addrs(&self) -> &[SocketAddr] {
        self.running.data_addrs()
    }

    pub fn admin_addr(&self) -> Option<SocketAddr> {
        self.running.admin_addr()
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        self.running.metrics()
    }

    pub fn logs_text(&self) -> String {
        String::from_utf8_lossy(&self.logs.lock().unwrap()).into_owned()
    }

    /// Gracefully stop the server and flush logs.
    pub async fn stop(self) -> String {
        let TestServer { running, logs, .. } = self;
        running.shutdown().await;
        let guard = logs.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }
}

pub fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().expect("local addr").port()
}

/// Path to a TLS fixture under `tests/fixtures/tls/`.
pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tls")
        .join(name)
}

// ---------------------------------------------------------------------------
// Raw HTTP/1.1 client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub raw_head: String,
    pub informational: Vec<String>,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn body_string(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub struct HttpConn<S> {
    pub stream: S,
    buf: Vec<u8>,
    pub timeout: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> HttpConn<S> {
    pub fn new(stream: S) -> Self {
        HttpConn {
            stream,
            buf: Vec::new(),
            timeout: Duration::from_secs(10),
        }
    }

    pub async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data).await?;
        self.stream.flush().await
    }

    pub async fn send_str(&mut self, s: &str) -> io::Result<()> {
        self.send(s.as_bytes()).await
    }

    pub async fn shutdown_write(&mut self) -> io::Result<()> {
        self.stream.shutdown().await
    }

    async fn read_more(&mut self) -> io::Result<usize> {
        let mut tmp = [0u8; 16 * 1024];
        match tokio::time::timeout(self.timeout, self.stream.read(&mut tmp)).await {
            Ok(Ok(n)) => {
                self.buf.extend_from_slice(&tmp[..n]);
                Ok(n)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "client timed out waiting for server",
            )),
        }
    }

    async fn ensure(&mut self, needed: usize) -> io::Result<()> {
        while self.buf.len() < needed {
            if self.read_more().await? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before full response was read",
                ));
            }
        }
        Ok(())
    }

    async fn find_headers_end(&mut self) -> io::Result<usize> {
        loop {
            if let Some(pos) = find_bytes(&self.buf, b"\r\n\r\n") {
                return Ok(pos + 4);
            }
            if self.read_more().await? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed while reading response head",
                ));
            }
        }
    }

    async fn take_line(&mut self) -> io::Result<String> {
        loop {
            if let Some(pos) = find_bytes(&self.buf, b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
                self.buf.drain(..pos + 2);
                return Ok(line);
            }
            if self.read_more().await? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed while reading line",
                ));
            }
        }
    }

    /// Read one response (skipping 1xx interim responses). Pass `head = true`
    /// when the request method was HEAD so no body is consumed.
    pub async fn read_response(&mut self, head: bool) -> io::Result<RawResponse> {
        let mut informational = Vec::new();
        loop {
            let head_end = self.find_headers_end().await?;
            let raw_head = String::from_utf8_lossy(&self.buf[..head_end]).into_owned();
            self.buf.drain(..head_end);
            let mut lines = raw_head.split("\r\n");
            let status_line = lines.next().unwrap_or("");
            let mut parts = status_line.split_whitespace();
            let _version = parts.next().unwrap_or("");
            let status: u16 = parts
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad status line"))?;
            let mut headers: Vec<(String, String)> = Vec::new();
            for line in lines {
                if line.is_empty() {
                    continue;
                }
                if let Some((n, v)) = line.split_once(':') {
                    headers.push((n.trim().to_string(), v.trim().to_string()));
                }
            }
            if (100..200).contains(&status) && status != 101 {
                informational.push(raw_head.clone());
                continue;
            }
            let header = |name: &str| -> Option<String> {
                headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
            };
            let chunked = header("transfer-encoding")
                .map(|v| v.to_ascii_lowercase().contains("chunked"))
                .unwrap_or(false);
            let no_body = head || status == 204 || status == 304 || (100..200).contains(&status);
            let mut body = Vec::new();
            if !no_body {
                if chunked {
                    loop {
                        let line = self.take_line().await?;
                        let size_text = line.split(';').next().unwrap_or("").trim();
                        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "bad chunk size")
                        })?;
                        if size == 0 {
                            // Trailers end with an empty line.
                            loop {
                                let trailer = self.take_line().await?;
                                if trailer.is_empty() {
                                    break;
                                }
                            }
                            break;
                        }
                        self.ensure(size + 2).await?;
                        body.extend_from_slice(&self.buf[..size]);
                        self.buf.drain(..size + 2);
                    }
                } else if let Some(len) = header("content-length") {
                    let len: usize = len.trim().parse().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "bad content-length")
                    })?;
                    self.ensure(len).await?;
                    body.extend_from_slice(&self.buf[..len]);
                    self.buf.drain(..len);
                } else {
                    // Body is delimited by connection close.
                    loop {
                        if !self.buf.is_empty() {
                            body.append(&mut self.buf);
                        }
                        match self.read_more().await {
                            Ok(0) => break,
                            Ok(_) => continue,
                            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => break,
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
            return Ok(RawResponse {
                status,
                headers,
                body,
                raw_head,
                informational,
            });
        }
    }

    pub async fn read_to_end(&mut self) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.buf);
        loop {
            match self.read_more().await {
                Ok(0) => break,
                Ok(_) => out.extend_from_slice(&self.buf),
                Err(_) => break,
            }
            self.buf.clear();
        }
        out
    }
}

pub type PlainConn = HttpConn<TcpStream>;

pub async fn connect(addr: SocketAddr) -> io::Result<PlainConn> {
    let stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    Ok(HttpConn::new(stream))
}

/// One-shot request: connect, send raw bytes, read one response.
pub async fn request(addr: SocketAddr, raw: &str) -> RawResponse {
    let mut conn = connect(addr).await.expect("connect");
    conn.send_str(raw).await.expect("send request");
    conn.read_response(false).await.expect("read response")
}

/// One-shot request with explicit HEAD handling.
pub async fn request_with_head(addr: SocketAddr, raw: &str, head: bool) -> RawResponse {
    let mut conn = connect(addr).await.expect("connect");
    conn.send_str(raw).await.expect("send request");
    conn.read_response(head).await.expect("read response")
}

pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A small HTTP/1.1 upstream for proxy tests. Counts accepted connections and
/// records received requests.
pub struct TestUpstream {
    pub addr: SocketAddr,
    pub accepted: Arc<std::sync::atomic::AtomicUsize>,
    pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl TestUpstream {
    pub fn header(&self, name: &str) -> Option<String> {
        self.requests.lock().unwrap().last().and_then(|r| {
            r.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        })
    }
}

pub type Handler = dyn Fn(&RecordedRequest) -> UpstreamReply + Send + Sync + 'static;

pub struct UpstreamReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Duration,
    /// Number of body chunks to send (with a small delay) before finishing.
    pub stream_chunks: usize,
}

impl UpstreamReply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        UpstreamReply {
            status: 200,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body: body.into(),
            delay: Duration::ZERO,
            stream_chunks: 0,
        }
    }

    pub fn status(status: u16) -> Self {
        UpstreamReply {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            delay: Duration::ZERO,
            stream_chunks: 0,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn stream_chunks(mut self, n: usize) -> Self {
        self.stream_chunks = n;
        self
    }
}

/// Start a minimal HTTP/1.1 upstream on 127.0.0.1:0. The handler returns the
/// reply for each parsed request.
pub async fn start_upstream(
    handler: impl Fn(&RecordedRequest) -> UpstreamReply + Send + Sync + 'static,
) -> TestUpstream {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream");
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let handler: Arc<Handler> = Arc::new(handler);
    let accepted_c = accepted.clone();
    let requests_c = requests.clone();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _peer)) = listener.accept().await {
            accepted_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let handler = handler.clone();
            let requests = requests_c.clone();
            tokio::spawn(async move {
                let _ = handle_upstream_conn(stream, handler, requests).await;
            });
        }
    });
    TestUpstream {
        addr,
        accepted,
        requests,
        handle,
    }
}

impl Drop for TestUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn handle_upstream_conn(
    mut stream: TcpStream,
    handler: Arc<Handler>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
) -> io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        // Read one request head.
        let head_end = loop {
            if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                break pos + 4;
            }
            let mut tmp = [0u8; 8192];
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let raw_head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        buf.drain(..head_end);
        let mut lines = raw_head.split("\r\n");
        let mut request_line = lines.next().unwrap_or("").split_whitespace();
        let method = request_line.next().unwrap_or("").to_string();
        let target = request_line.next().unwrap_or("").to_string();
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in lines {
            if let Some((n, v)) = line.split_once(':') {
                headers.push((n.trim().to_string(), v.trim().to_string()));
            }
        }
        let header = |name: &str| -> Option<String> {
            headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        // Read body.
        let mut body = Vec::new();
        let chunked = header("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false);
        if chunked {
            loop {
                let line = loop {
                    if let Some(pos) = find_bytes(&buf, b"\r\n") {
                        let line = String::from_utf8_lossy(&buf[..pos]).into_owned();
                        buf.drain(..pos + 2);
                        break line;
                    }
                    let mut tmp = [0u8; 4096];
                    let n = stream.read(&mut tmp).await?;
                    if n == 0 {
                        return Ok(());
                    }
                    buf.extend_from_slice(&tmp[..n]);
                };
                let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
                    .unwrap_or(0);
                if size == 0 {
                    // trailers
                    loop {
                        if let Some(pos) = find_bytes(&buf, b"\r\n") {
                            let line = String::from_utf8_lossy(&buf[..pos]).into_owned();
                            buf.drain(..pos + 2);
                            if line.is_empty() {
                                break;
                            }
                        } else {
                            let mut tmp = [0u8; 4096];
                            let n = stream.read(&mut tmp).await?;
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                    }
                    break;
                }
                while buf.len() < size + 2 {
                    let mut tmp = [0u8; 8192];
                    let n = stream.read(&mut tmp).await?;
                    if n == 0 {
                        return Ok(());
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                body.extend_from_slice(&buf[..size]);
                buf.drain(..size + 2);
            }
        } else if let Some(len) = header("content-length") {
            let len: usize = len.trim().parse().unwrap_or(0);
            while buf.len() < len {
                let mut tmp = [0u8; 8192];
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            body.extend_from_slice(&buf[..len]);
            buf.drain(..len);
        }
        let recorded = RecordedRequest {
            method: method.clone(),
            target,
            headers,
            body,
        };
        requests.lock().unwrap().push(recorded.clone());
        let reply = handler(&recorded);
        if !reply.delay.is_zero() {
            tokio::time::sleep(reply.delay).await;
        }
        let mut out = format!("HTTP/1.1 {} Test\r\n", reply.status);
        let mut has_cl = false;
        for (name, value) in &reply.headers {
            if name.eq_ignore_ascii_case("content-length") {
                has_cl = true;
            }
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        let send_chunked = reply.stream_chunks > 0;
        let body = reply.body;
        if !has_cl {
            if send_chunked {
                out.push_str("Transfer-Encoding: chunked\r\n");
            } else {
                out.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
        }
        out.push_str("Connection: keep-alive\r\n\r\n");
        stream.write_all(out.as_bytes()).await?;
        if send_chunked {
            let chunk_len = body.len() / reply.stream_chunks.max(1);
            let chunk_len = chunk_len.max(1);
            let mut offset = 0;
            while offset < body.len() {
                let end = (offset + chunk_len).min(body.len());
                let data = &body[offset..end];
                stream
                    .write_all(format!("{:x}\r\n", data.len()).as_bytes())
                    .await?;
                stream.write_all(data).await?;
                stream.write_all(b"\r\n").await?;
                stream.flush().await?;
                offset = end;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            stream.write_all(b"0\r\n\r\n").await?;
        } else if !body.is_empty() {
            stream.write_all(&body).await?;
        }
        stream.flush().await?;
    }
}
