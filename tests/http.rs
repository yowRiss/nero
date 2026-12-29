//! HTTP/1.1 protocol behavior: keep-alive, HTTP/1.0, framing rejection,
//! limits, timeouts, Expect: 100-continue, and graceful shutdown.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use nero::logger::Logger;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

async fn write_file(dir: &std::path::Path, rel: &str, content: &[u8]) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn server_config(extra: &str) -> String {
    format!(
        r#"
config_version = 1
[admin]
enabled = false
[logging]
level = "debug"
{extra}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
"#
    )
}

#[tokio::test]
async fn get_keep_alive_head_and_http10() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"<h1>hello</h1>").await;
    write_file(dir.path(), "data.txt", b"hello world").await;
    let ts = start_server(&server_config(""), dir.path()).await;
    let addr = ts.data_addr();

    let mut conn = connect(addr).await.unwrap();
    conn.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let r1 = conn.read_response(false).await.unwrap();
    assert_eq!(r1.status, 200);
    assert_eq!(r1.body_string(), "<h1>hello</h1>");
    assert_eq!(r1.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(r1.header("content-length"), Some("14"));
    assert_eq!(r1.header("accept-ranges"), Some("bytes"));
    assert!(r1.header("etag").is_some());
    assert!(r1.header("last-modified").is_some());
    assert_eq!(r1.header("server"), Some("nero/0.1.0"));
    assert!(r1.header("date").is_some());

    // Second request reuses the same connection.
    conn.send_str("GET /data.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let r2 = conn.read_response(false).await.unwrap();
    assert_eq!(r2.status, 200);
    assert_eq!(r2.body_string(), "hello world");
    assert_eq!(r2.header("content-type"), Some("text/plain; charset=utf-8"));

    // HEAD keeps headers and Content-Length but sends no body.
    conn.send_str("HEAD /data.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let r3 = conn.read_response(true).await.unwrap();
    assert_eq!(r3.status, 200);
    assert_eq!(r3.header("content-length"), Some("11"));
    assert!(r3.body.is_empty());
    // Connection still usable after HEAD.
    conn.send_str("GET /data.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let r4 = conn.read_response(false).await.unwrap();
    assert_eq!(r4.status, 200);

    // HTTP/1.0 without Host is accepted (HTTP-01).
    let r5 = request(addr, "GET /data.txt HTTP/1.0\r\n\r\n").await;
    assert_eq!(r5.status, 200);
    assert_eq!(r5.body_string(), "hello world");

    // 404 and 405.
    let r6 = request(
        addr,
        "GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r6.status, 404);
    assert!(r6.body_string().contains("404"));

    let r7 = request(
        addr,
        "POST /data.txt HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r7.status, 405);
    assert_eq!(r7.header("allow"), Some("GET, HEAD"));
    ts.stop().await;
}

#[tokio::test]
async fn framing_errors_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let ts = start_server(&server_config(""), dir.path()).await;
    let addr = ts.data_addr();

    // Content-Length plus Transfer-Encoding is ambiguous (HTTP-08).
    let r = request(
        addr,
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 400, "raw head: {}", r.raw_head);

    // Conflicting Content-Length values.
    let r = request(
        addr,
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello",
    )
    .await;
    assert_eq!(r.status, 400, "raw head: {}", r.raw_head);

    // Missing Host on HTTP/1.1.
    let r = request(addr, "GET / HTTP/1.1\r\n\r\n").await;
    assert_eq!(r.status, 400, "raw head: {}", r.raw_head);

    // Duplicate Host headers are rejected.
    let r = request(
        addr,
        "GET / HTTP/1.1\r\nHost: localhost\r\nHost: other.example\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 400, "raw head: {}", r.raw_head);

    // Garbage request line.
    let r = request(addr, "NOT-HTTP\r\n\r\n").await;
    assert_eq!(r.status, 400, "raw head: {}", r.raw_head);
    ts.stop().await;
}

#[tokio::test]
async fn header_limits_return_431() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let cfg = r#"
[limits]
max_header_bytes = "1KiB"
"#;
    let ts = start_server(&server_config(cfg), dir.path()).await;
    let addr = ts.data_addr();

    let big = format!(
        "GET / HTTP/1.1\r\nHost: localhost\r\nX-Big: {}\r\n\r\n",
        "a".repeat(4096)
    );
    let r = request(addr, &big).await;
    assert_eq!(r.status, 431, "raw head: {}", r.raw_head);

    // Too many headers.
    let cfg = r#"
[limits]
max_headers = 3
"#;
    let dir2 = tempfile::tempdir().unwrap();
    write_file(dir2.path(), "index.html", b"ok").await;
    let ts2 = start_server(&server_config(cfg), dir2.path()).await;
    let r = request(
        ts2.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nX-A: 1\r\nX-B: 2\r\nX-C: 3\r\nX-D: 4\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 431, "raw head: {}", r.raw_head);
    ts.stop().await;
    ts2.stop().await;
}

#[tokio::test]
async fn slow_header_client_gets_408() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let cfg = r#"
[timeouts]
header_read = "200ms"
"#;
    let ts = start_server(&server_config(cfg), dir.path()).await;
    let addr = ts.data_addr();

    let mut conn = connect(addr).await.unwrap();
    conn.timeout = Duration::from_secs(3);
    let started = std::time::Instant::now();
    conn.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    let r = conn.read_response(false).await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(r.status, 408, "raw head: {}", r.raw_head);
    assert!(
        elapsed >= Duration::from_millis(150),
        "too fast: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(2), "too slow: {elapsed:?}");

    // A slow body is also rejected with 408 by the core/proxy path.
    ts.stop().await;
}

#[tokio::test]
async fn idle_keep_alive_connection_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let cfg = r#"
[timeouts]
keep_alive_idle = "200ms"
"#;
    let ts = start_server(&server_config(cfg), dir.path()).await;
    let addr = ts.data_addr();
    let mut conn = connect(addr).await.unwrap();
    conn.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let r = conn.read_response(false).await.unwrap();
    assert_eq!(r.status, 200);
    conn.timeout = Duration::from_secs(2);
    let started = std::time::Instant::now();
    let rest = conn.read_to_end().await;
    let elapsed = started.elapsed();
    assert!(rest.is_empty());
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_secs(2),
        "idle timeout elapsed: {elapsed:?}"
    );
    ts.stop().await;
}

#[tokio::test]
async fn body_size_limit_returns_413_for_content_length_and_chunked() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let cfg = r#"
[limits]
max_body_size = "100B"
"#;
    let ts = start_server(&server_config(cfg), dir.path()).await;
    let addr = ts.data_addr();

    // Declared Content-Length over the limit: rejected without reading the body.
    let mut conn = connect(addr).await.unwrap();
    conn.send_str(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 200\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let r = conn.read_response(false).await.unwrap();
    assert_eq!(r.status, 413);

    // Chunked body over the limit: bounded reading still yields 413.
    let chunk = "x".repeat(150);
    let req = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        chunk.len(),
        chunk
    );
    let r = request(addr, &req).await;
    assert_eq!(r.status, 413, "raw head: {}", r.raw_head);
    ts.stop().await;
}

#[tokio::test]
async fn expect_100_continue_is_supported() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = false
[[upstreams]]
name = "echo"
targets = ["{}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "echo"
"#,
        upstream.addr
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();
    let mut conn = connect(addr).await.unwrap();
    conn.timeout = Duration::from_secs(5);
    conn.send_str(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n",
    )
    .await
    .unwrap();
    // Read the interim response directly from the stream.
    let mut interim = Vec::new();
    let mut tmp = [0u8; 256];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !interim.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = tokio::time::timeout_at(deadline, conn.stream.read(&mut tmp))
            .await
            .expect("interim response timeout")
            .unwrap();
        if n == 0 {
            break;
        }
        interim.extend_from_slice(&tmp[..n]);
    }
    let interim_text = String::from_utf8_lossy(&interim);
    assert!(
        interim_text.starts_with("HTTP/1.1 100"),
        "interim: {interim_text:?}"
    );
    conn.send_str("hello").await.unwrap();
    let r = conn.read_response(false).await.unwrap();
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "hello");
    ts.stop().await;
}

#[tokio::test]
async fn graceful_shutdown_finishes_inflight_requests() {
    let dir = tempfile::tempdir().unwrap();
    let upstream =
        start_upstream(|_| UpstreamReply::ok("slow-body").delay(Duration::from_millis(300))).await;
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = false
[runtime]
shutdown_timeout = "5s"
[[upstreams]]
name = "slow"
targets = ["{}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "slow"
"#,
        upstream.addr
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();
    let TestServer { running, .. } = ts;

    let inflight = tokio::spawn(async move {
        let mut conn = connect(addr).await.unwrap();
        conn.timeout = Duration::from_secs(10);
        conn.send_str("GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        conn.read_response(false).await.unwrap()
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let started = std::time::Instant::now();
    running.shutdown().await;
    let elapsed = started.elapsed();
    let resp = inflight.await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body_string(), "slow-body");
    assert!(
        elapsed >= Duration::from_millis(150),
        "returned too early: {elapsed:?}"
    );
    // Listener is closed after shutdown.
    assert!(TcpStream::connect(addr).await.is_err());
}

#[tokio::test]
async fn shutdown_deadline_aborts_stuck_requests() {
    let dir = tempfile::tempdir().unwrap();
    let upstream =
        start_upstream(|_| UpstreamReply::ok("too-slow").delay(Duration::from_secs(5))).await;
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = false
[runtime]
shutdown_timeout = "300ms"
[[upstreams]]
name = "slow"
targets = ["{}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "slow"
"#,
        upstream.addr
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();
    let TestServer { running, .. } = ts;
    let inflight = tokio::spawn(async move {
        let mut conn = connect(addr).await.unwrap();
        conn.timeout = Duration::from_secs(5);
        let _ = conn
            .send_str("GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        conn.read_response(false).await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let started = std::time::Instant::now();
    running.shutdown().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown took {elapsed:?}"
    );
    // The in-flight request must not complete with a full 200 from the 5s upstream.
    if let Ok(resp) = inflight.await.unwrap() {
        assert_ne!(resp.status, 200);
    }
}

#[tokio::test]
async fn connection_limit_returns_503_over_limit() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let cfg = r#"
[limits]
max_connections = 2
"#;
    let ts = start_server(&server_config(cfg), dir.path()).await;
    let addr = ts.data_addr();

    let mut c1 = connect(addr).await.unwrap();
    c1.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(c1.read_response(false).await.unwrap().status, 200);
    let mut c2 = connect(addr).await.unwrap();
    c2.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(c2.read_response(false).await.unwrap().status, 200);

    // Third concurrent connection exceeds the limit.
    let r = request(
        addr,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 503, "raw head: {}", r.raw_head);

    // Closing a connection frees a slot for a subsequent request.
    drop(c1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let r = request(
        addr,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    drop(c2);
    ts.stop().await;
}

#[tokio::test]
async fn ipv6_listener_serves_requests_when_available() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"v6").await;
    let cfg = server_config("").replace("listen = [\"127.0.0.1:0\"]", "listen = [\"[::1]:0\"]");
    let (config, _) = nero::config::parse_config_str_with_base(&cfg, dir.path()).unwrap();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_writer(&config.logging, Box::new(SharedWriter(logs)));
    let running = match nero::server::start(config, logger).await {
        Ok(r) => r,
        Err(e) => {
            // Some sandboxes disable IPv6 loopback; skip rather than fail.
            eprintln!("skipping IPv6 listener test: {e}");
            return;
        }
    };
    let addr = running.data_addrs()[0];
    assert!(addr.is_ipv6());
    let r = request(
        addr,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body_string(), "v6");
    running.shutdown().await;
}

#[tokio::test]
async fn pipelined_ambiguous_framing_is_rejected_and_closes() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let ts = start_server(&server_config(""), dir.path()).await;

    let mut conn = connect(ts.data_addr()).await.unwrap();
    conn.send_str(
        "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n\
         POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n\
         GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(conn.read_response(false).await.unwrap().status, 200);
    let rejected = conn.read_response(false).await.unwrap();
    assert_eq!(rejected.status, 400, "raw head: {}", rejected.raw_head);
    assert_eq!(rejected.header("connection"), Some("close"));
    assert!(
        conn.read_to_end().await.is_empty(),
        "no request after the rejected one may be answered"
    );
    ts.stop().await;
}

#[tokio::test]
async fn valid_pipelined_requests_with_bodies_are_all_answered() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let ts = start_server(&server_config(""), dir.path()).await;

    let mut conn = connect(ts.data_addr()).await.unwrap();
    conn.send_str(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello\
         POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n\
         GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await
    .unwrap();
    for expected in [405, 405, 200] {
        assert_eq!(conn.read_response(false).await.unwrap().status, expected);
    }
    ts.stop().await;
}

#[tokio::test]
async fn error_pages_are_served_as_html() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok").await;
    let ts = start_server(&server_config(""), dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 404);
    assert!(r.body_string().starts_with("<!doctype html>"));
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    ts.stop().await;
}
