//! Behavior of the plain-HTTP fast path and its hand-over to the general path.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Static files on `/`, a proxy on `/api`. One worker makes pooling exact.
fn config(upstream: std::net::SocketAddr, extra: &str) -> String {
    format!(
        r#"
config_version = 1
[runtime]
worker_threads = 1
[admin]
enabled = false
[[upstreams]]
name = "app"
targets = ["{upstream}"]
response_timeout = "500ms"
{extra}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
[[servers.routes]]
path_prefix = "/api"
proxy = "app"
"#
    )
}

/// Write a file that is old enough to be cached.
fn write_old(path: &std::path::Path, content: &[u8], age: u64) {
    std::fs::write(path, content).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(age))
        .unwrap();
}

/// An upstream that answers each request with the next raw reply; `true` closes
/// the connection after it.
async fn raw_upstream(
    replies: Vec<(&'static str, bool)>,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (accepted_c, seen_c) = (accepted.clone(), seen.clone());
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted_c.fetch_add(1, Ordering::SeqCst);
            let mut received = Vec::new();
            loop {
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => received.extend_from_slice(&chunk[..n]),
                }
                if !received.ends_with(b"\r\n\r\n") {
                    continue;
                }
                seen_c
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(std::mem::take(&mut received)).unwrap());
                let (reply, close) = replies.next().expect("unexpected extra request");
                // Two writes, so the head and body arrive separately.
                let middle = reply.len() / 2;
                stream.write_all(&reply.as_bytes()[..middle]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                stream.write_all(&reply.as_bytes()[middle..]).await.unwrap();
                if close {
                    break;
                }
            }
        }
    });
    (addr, accepted, seen)
}

/// Changes to a cached file are noticed after at most one millisecond.
const VALIDATED: Duration = Duration::from_millis(2);

const NO_UPSTREAM: &str = "127.0.0.1:9";

#[tokio::test]
async fn cached_files_follow_every_kind_of_change() {
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(NO_UPSTREAM.parse().unwrap(), ""), dir.path()).await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    // One size kept in memory, one sent with sendfile.
    for (name, size) in [("small.txt", 100), ("big.bin", 300_000)] {
        let path = dir.path().join(name);
        let raw = format!("GET /{name} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        write_old(&path, &vec![b'a'; size], 60);
        // ctime cannot be set, so wait until the file counts as settled.
        tokio::time::sleep(Duration::from_millis(3100)).await;
        for _ in 0..3 {
            conn.send_str(&raw).await.unwrap();
            let r = conn.read_response(false).await.unwrap();
            assert_eq!((r.status, r.body), (200, vec![b'a'; size]));
        }
        // Edited in place with the same size and mtime.
        write_old(&path, &vec![b'b'; size], 60);
        tokio::time::sleep(VALIDATED).await;
        conn.send_str(&raw).await.unwrap();
        assert_eq!(
            conn.read_response(false).await.unwrap().body,
            vec![b'b'; size]
        );
        // Replaced by another file.
        let replacement = dir.path().join("replacement");
        write_old(&replacement, b"short", 60);
        std::fs::rename(&replacement, &path).unwrap();
        tokio::time::sleep(VALIDATED).await;
        conn.send_str(&raw).await.unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().body, b"short");
    }
    std::fs::remove_file(dir.path().join("small.txt")).unwrap();
    tokio::time::sleep(VALIDATED).await;
    conn.send_str("GET /small.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(conn.read_response(false).await.unwrap().status, 404);
    ts.stop().await;
}

#[tokio::test]
async fn one_connection_can_mix_both_paths() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let ts = start_server(&config(upstream.addr, ""), dir.path()).await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    conn.send_str(
        "GET /a.txt HTTP/1.1\r\nHost: localhost\r\n\r\n\
         HEAD /a.txt HTTP/1.1\r\nHost: localhost\r\n\r\n\
         GET /a.txt HTTP/1.1\r\nHost: localhost\r\nRange: bytes=2-4\r\n\r\n\
         POST /api HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nbody\
         GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let r = conn.read_response(false).await.unwrap();
    assert_eq!((r.status, r.body_string().as_str()), (200, "0123456789"));
    assert!(r.header("date").is_some());
    let r = conn.read_response(true).await.unwrap();
    assert_eq!((r.status, r.header("content-length")), (200, Some("10")));
    let r = conn.read_response(false).await.unwrap();
    assert_eq!((r.status, r.body_string().as_str()), (206, "234"));
    let r = conn.read_response(false).await.unwrap();
    assert_eq!((r.status, r.body_string().as_str()), (200, "body"));
    assert_eq!(conn.read_response(false).await.unwrap().status, 404);
    assert!(conn.read_to_end().await.is_empty());
    let metrics = ts.metrics().snapshot();
    assert_eq!((metrics.requests_received, metrics.responses_sent), (5, 5));
    ts.stop().await;
}

#[tokio::test]
async fn upstream_framings_are_relayed_and_connections_reused() {
    let (addr, accepted, seen) = raw_upstream(vec![
        ("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nServer: x\r\nConnection: X-Hop\r\nX-Hop: 1\r\n\r\nhello", false),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;e=1\r\nde\r\n0\r\n\r\n", false),
        ("HTTP/1.1 103 Early Hints\r\nLink: </x>\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n", false),
        ("HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n", false),
        ("HTTP/1.1 200 OK\r\n\r\nuntil the end", true),
        ("HTTP/1.1 304 Not Modified\r\nETag: \"1\"\r\n\r\n", false),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, ""), dir.path()).await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    for (method, status, body) in [
        ("GET", 200, "hello"),
        ("GET", 200, "abcde"),
        ("GET", 204, ""),
        ("HEAD", 200, ""),
        ("GET", 200, "until the end"),
        ("GET", 304, ""),
    ] {
        conn.send_str(&format!(
            "{method} /api/x?q=%20 HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 6.6.6.6\r\nTE: trailers\r\n\r\n"
        ))
        .await
        .unwrap();
        let r = conn.read_response(method == "HEAD").await.unwrap();
        assert_eq!((r.status, r.body_string().as_str()), (status, body));
        assert!(r.header("x-hop").is_none());
        assert!(r.header("server").unwrap().starts_with("nero/"));
        assert_eq!(r.headers_all("date").len(), 1);
    }
    // Only the response that ended with its connection needed a new one.
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
    let first = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        first.starts_with("get /api/x?q=%20 http/1.1\r\n"),
        "{first}"
    );
    assert!(
        first.contains("\r\nx-forwarded-for: 127.0.0.1\r\n"),
        "{first}"
    );
    assert!(
        first.contains("\r\nx-forwarded-host: localhost\r\n"),
        "{first}"
    );
    assert!(
        !first.contains("6.6.6.6") && !first.contains("\r\nte:"),
        "{first}"
    );
    ts.stop().await;
}

#[tokio::test]
async fn broken_upstream_responses_never_look_complete() {
    let dir = tempfile::tempdir().unwrap();
    for (reply, expected) in [
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello!",
            502,
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            502,
        ),
        ("HTTP/1.1 101 Switching Protocols\r\n\r\n", 502),
        ("garbage\r\n\r\n", 502),
        ("", 502),
    ] {
        let (addr, ..) = raw_upstream(vec![(reply, true)]).await;
        let ts = start_server(&config(addr, "max_retries = 0"), dir.path()).await;
        let raw = "GET /api HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        assert_eq!(
            request(ts.data_addr(), raw).await.status,
            expected,
            "{reply:?}"
        );
        ts.stop().await;
    }
    for reply in [
        "HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\ncut",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nabc",
    ] {
        let (addr, ..) = raw_upstream(vec![(reply, true)]).await;
        let ts = start_server(&config(addr, "max_retries = 0"), dir.path()).await;
        let mut conn = connect(ts.data_addr()).await.unwrap();
        conn.send_str("GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert!(conn.read_response(false).await.is_err(), "{reply:?}");
        assert_eq!(ts.metrics().snapshot().failed_requests, 1);
        ts.stop().await;
    }
}

#[tokio::test]
async fn a_connection_closed_by_the_upstream_is_replaced() {
    // The upstream closes after each reply without announcing it.
    let ok = ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", true);
    let (addr, accepted, _) = raw_upstream(vec![ok; 5]).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, ""), dir.path()).await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    for _ in 0..5 {
        conn.send_str("GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().status, 200);
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 5);
    ts.stop().await;
}

#[tokio::test]
async fn large_bodies_are_relayed_unchanged() {
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let reply = body.clone();
    let upstream = start_upstream(move |req| {
        let reply = UpstreamReply::ok(reply.clone());
        if req.target.contains("chunked") {
            reply.stream_chunks(7)
        } else {
            reply
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big.bin"), &body).unwrap();
    let ts = start_server(&config(upstream.addr, ""), dir.path()).await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    for target in ["/api", "/api?chunked", "/big.bin"] {
        conn.send_str(&format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n"))
            .await
            .unwrap();
        let r = conn.read_response(false).await.unwrap();
        assert!(r.status == 200 && r.body == body, "{target}");
    }
    ts.stop().await;
}

#[tokio::test]
async fn shutdown_closes_idle_connections_at_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
    let ts = start_server(&config(NO_UPSTREAM.parse().unwrap(), ""), dir.path()).await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    conn.send_str("GET /a.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(conn.read_response(false).await.unwrap().status, 200);
    tokio::time::timeout(Duration::from_secs(5), ts.stop())
        .await
        .expect("an idle connection must not delay shutdown");
}
