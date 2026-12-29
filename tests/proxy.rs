//! Reverse proxy behavior: forwarding, headers, streaming, limits, timeouts,
//! error mapping, and bounded retries (PRD §5.5).

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

fn proxy_config(upstream: std::net::SocketAddr, extra_route: &str, extra_upstream: &str) -> String {
    format!(
        r#"
config_version = 1
[admin]
enabled = false
[logging]
level = "debug"
[[upstreams]]
name = "app"
targets = ["{upstream}"]
{extra_upstream}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
{extra_route}
"#
    )
}

#[tokio::test]
async fn proxy_forwards_request_and_filters_hop_by_hop_headers() {
    let upstream = start_upstream(|req| {
        let mut reply = UpstreamReply::status(201)
            .header("Content-Type", "text/plain")
            .header("X-Upstream", "yes")
            .header("Connection", "keep-alive, X-Hop-Resp")
            .header("Keep-Alive", "timeout=5")
            .header("X-Hop-Resp", "remove-me")
            .with_body(format!("got {} {}", req.method, req.target));
        if req.method == "HEAD" {
            reply.body.clear();
        }
        reply
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&proxy_config(upstream.addr, "", ""), dir.path()).await;
    let addr = ts.data_addr();

    let r = request(
        addr,
        "POST /api/items?x=1&y=2 HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: text/plain\r\nContent-Length: 5\r\n\
         Authorization: Bearer secret-token\r\nCookie: session=abc\r\n\
         X-Forwarded-For: 203.0.113.9\r\nX-Forwarded-Proto: https\r\n\
         X-Forwarded-Host: evil.example\r\nX-Remove-Me: 1\r\n\
         Connection: keep-alive, X-Remove-Me\r\n\r\nhello",
    )
    .await;
    assert_eq!(r.status, 201, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "got POST /api/items?x=1&y=2");
    assert_eq!(r.header("x-upstream"), Some("yes"));
    assert!(r.header("x-hop-resp").is_none());
    assert!(r.header("keep-alive").is_none());

    let recorded = upstream.requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    let req = &recorded[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.target, "/api/items?x=1&y=2");
    assert_eq!(req.body, b"hello");
    let get = |name: &str| {
        req.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    // Original Host is preserved by default (PX-05, Tech Design §5.3).
    assert_eq!(get("host"), Some("localhost"));
    // Untrusted forwarded headers are replaced with values derived from the peer.
    assert_eq!(get("x-forwarded-for"), Some("127.0.0.1"));
    assert_eq!(get("x-forwarded-proto"), Some("http"));
    assert_eq!(get("x-forwarded-host"), Some("localhost"));
    // Hop-by-hop headers named in Connection are removed.
    assert!(get("x-remove-me").is_none());
    assert!(get("connection").is_none());
    assert!(get("keep-alive").is_none());
    assert!(get("expect").is_none());
    // End-to-end request headers are preserved.
    assert_eq!(get("authorization"), Some("Bearer secret-token"));
    assert_eq!(get("cookie"), Some("session=abc"));
    // Hyper framed the request body from the forwarded size hint.
    assert_eq!(get("content-length"), Some("5"));
    ts.stop().await;
}

#[tokio::test]
async fn proxy_streams_request_and_response_bodies() {
    let upstream = start_upstream(|req| {
        let mut reply = UpstreamReply::ok(req.body.clone()).stream_chunks(8);
        reply.status = 200;
        reply
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&proxy_config(upstream.addr, "", ""), dir.path()).await;
    let addr = ts.data_addr();

    let body = "0123456789abcdef".repeat(4096); // 64 KiB
    let req = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let r = request(addr, &req).await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body.len(), body.len());
    assert_eq!(r.body_string(), body);
    assert_eq!(upstream.requests.lock().unwrap()[0].body, body.as_bytes());
    ts.stop().await;
}

#[tokio::test]
async fn proxy_enforces_route_body_limit() {
    let upstream = start_upstream(|_| UpstreamReply::ok("should not be called")).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(
        &proxy_config(upstream.addr, "max_body_size = \"100B\"", ""),
        dir.path(),
    )
    .await;
    let addr = ts.data_addr();

    let r = request(
        addr,
        &format!(
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{}",
            "x".repeat(200)
        ),
    )
    .await;
    assert_eq!(r.status, 413);

    let chunk = "y".repeat(200);
    let req = format!(
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        chunk.len(),
        chunk
    );
    let r = request(addr, &req).await;
    assert_eq!(r.status, 413, "raw head: {}", r.raw_head);
    assert!(
        upstream.requests.lock().unwrap().is_empty(),
        "upstream must not be called for oversized requests"
    );
    ts.stop().await;
}

#[tokio::test]
async fn proxy_maps_upstream_failures_to_502_and_504() {
    // Reserve a port and close it so connecting fails.
    let dead_port = free_port();
    let dead_addr = format!("127.0.0.1:{dead_port}");
    let dir = tempfile::tempdir().unwrap();
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = false
[[upstreams]]
name = "dead"
targets = ["{dead_addr}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "dead"
"#
    );
    let ts = start_server(&cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 502, "raw head: {}", r.raw_head);
    ts.stop().await;

    // Upstream that delays beyond the response timeout -> 504.
    let slow =
        start_upstream(|_| UpstreamReply::ok("late").delay(Duration::from_millis(800))).await;
    let dir2 = tempfile::tempdir().unwrap();
    let cfg = proxy_config(slow.addr, "", "response_timeout = \"200ms\"");
    let ts2 = start_server(&cfg, dir2.path()).await;
    let started = std::time::Instant::now();
    let r = request(
        ts2.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status, 504, "raw head: {}", r.raw_head);
    assert!(elapsed < Duration::from_millis(700), "took {elapsed:?}");
    ts2.stop().await;
}

#[tokio::test]
async fn proxy_route_response_timeout_override() {
    let slow =
        start_upstream(|_| UpstreamReply::ok("late").delay(Duration::from_millis(600))).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = proxy_config(
        slow.addr,
        "response_timeout = \"150ms\"",
        "response_timeout = \"5s\"",
    );
    let ts = start_server(&cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 504, "raw head: {}", r.raw_head);
    ts.stop().await;
}

/// A TCP listener that accepts a connection, reads part of the request, and
/// closes without sending a response.
async fn start_black_hole_upstream() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_c = accepted.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            accepted_c.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                drop(stream);
            });
        }
    });
    (addr, accepted)
}

#[tokio::test]
async fn non_idempotent_requests_are_never_retried() {
    let (bad, accepted) = start_black_hole_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = proxy_config(bad, "", "max_retries = 3\nresponse_timeout = \"1s\"");
    let ts = start_server(&cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "POST /submit HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata",
    )
    .await;
    assert_eq!(r.status, 502, "raw head: {}", r.raw_head);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "non-idempotent request must be attempted exactly once"
    );
    ts.stop().await;
}

#[tokio::test]
async fn idempotent_requests_without_body_are_retried_up_to_max_retries() {
    let (bad, accepted) = start_black_hole_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = proxy_config(bad, "", "max_retries = 2\nresponse_timeout = \"1s\"");
    let ts = start_server(&cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 502, "raw head: {}", r.raw_head);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        3,
        "one initial attempt plus two retries expected"
    );
    ts.stop().await;
}

#[tokio::test]
async fn trusted_proxy_resolution_controls_forwarded_for_and_access_rules() {
    let upstream = start_upstream(|_| UpstreamReply::ok("ok")).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = false
[http]
trusted_proxies = ["127.0.0.0/8", "10.0.0.0/8"]
[[upstreams]]
name = "app"
targets = ["{addr}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
[[servers.routes]]
path_prefix = "/denied"
proxy = "app"
deny_ips = ["203.0.113.0/24"]
"#,
        addr = upstream.addr
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();
    let r = request(
        addr,
        "GET / HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 203.0.113.5, 10.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        upstream.header("x-forwarded-for").as_deref(),
        Some("203.0.113.5")
    );
    // Access rules use the resolved client IP, not the TCP peer.
    let r = request(
        addr,
        "GET /denied HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 203.0.113.5\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 403);
    // Without a trusted XFF header the peer (127.0.0.1) is allowed.
    let r = request(
        addr,
        "GET /denied HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    ts.stop().await;
}

#[tokio::test]
async fn untrusted_forwarded_for_is_ignored_and_replaced() {
    let upstream = start_upstream(|_| UpstreamReply::ok("ok")).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = false
[[upstreams]]
name = "app"
targets = ["{addr}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
allow_ips = ["203.0.113.0/24"]
"#,
        addr = upstream.addr
    );
    let ts = start_server(&cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 203.0.113.5\r\nConnection: close\r\n\r\n",
    )
    .await;
    // The forged XFF did not change the untrusted client's identity.
    assert_eq!(r.status, 403);
    assert!(upstream.requests.lock().unwrap().is_empty());
    ts.stop().await;
}

#[tokio::test]
async fn proxy_reuses_upstream_connections() {
    let upstream = start_upstream(|_| UpstreamReply::ok("pong")).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&proxy_config(upstream.addr, "", ""), dir.path()).await;
    let addr = ts.data_addr();
    let mut conn = connect(addr).await.unwrap();
    for _ in 0..3 {
        conn.send_str("GET /ping HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let r = conn.read_response(false).await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body_string(), "pong");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        upstream.accepted.load(Ordering::SeqCst),
        1,
        "three proxied requests should reuse one upstream connection"
    );
    ts.stop().await;
}

#[tokio::test]
async fn slow_request_body_times_out_with_408() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(
        &proxy_config(upstream.addr, "body_read_timeout = \"200ms\"", ""),
        dir.path(),
    )
    .await;
    let addr = ts.data_addr();
    let mut conn = connect(addr).await.unwrap();
    conn.timeout = Duration::from_secs(4);
    let started = std::time::Instant::now();
    conn.send_str(
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    // Send one byte of the declared body, then stall.
    conn.send_str("a").await.unwrap();
    let r = conn.read_response(false).await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(r.status, 408, "raw head: {}", r.raw_head);
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_secs(3),
        "body timeout elapsed: {elapsed:?}"
    );
    ts.stop().await;
}

#[tokio::test]
async fn response_timeout_does_not_count_a_steady_upload() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(
        &proxy_config(upstream.addr, "", "response_timeout = \"300ms\""),
        dir.path(),
    )
    .await;
    let mut conn = connect(ts.data_addr()).await.unwrap();
    conn.send_str("POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 8\r\n\r\n")
        .await
        .unwrap();
    // 800 ms in total, with one pause longer than the response timeout.
    for pause in [50, 50, 50, 50, 50, 50, 450, 50] {
        tokio::time::sleep(Duration::from_millis(pause)).await;
        conn.send_str("x").await.unwrap();
    }
    let r = conn.read_response(false).await.unwrap();
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "xxxxxxxx");
    ts.stop().await;
}

#[tokio::test]
async fn response_timeout_applies_after_the_upload_and_to_a_stuck_upstream() {
    // Answers too late once the body has arrived.
    let slow = start_upstream(|_| UpstreamReply::ok("late").delay(Duration::from_secs(5))).await;
    // Accepts connections but never reads, so a large upload cannot progress.
    let stuck = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stuck_addr = stuck.local_addr().unwrap();
    let holder = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = stuck.accept().await {
            held.push(stream);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    for (addr, size) in [(slow.addr, 5), (stuck_addr, 32 * 1024 * 1024)] {
        let ts = start_server(
            &proxy_config(
                addr,
                "max_body_size = \"64MiB\"",
                "response_timeout = \"300ms\"",
            ),
            dir.path(),
        )
        .await;
        let stream = tokio::net::TcpStream::connect(ts.data_addr())
            .await
            .unwrap();
        let (mut read, mut write) = stream.into_split();
        let sender = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let head = format!(
                "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {size}\r\n\r\n"
            );
            let _ = write.write_all(head.as_bytes()).await;
            let _ = write.write_all(&vec![b'x'; size]).await;
            // Keep the write half open until the response was read.
            std::future::pending::<()>().await;
        });
        let mut status = [0u8; 12];
        tokio::time::timeout(Duration::from_secs(4), read.read_exact(&mut status))
            .await
            .expect("the response timeout must fire")
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 504", "body size {size}");
        if addr == stuck_addr {
            // The abandoned upstream connection is released, which in turn
            // closes the client connection long before its 60 s idle timeout.
            let mut rest = Vec::new();
            let closed =
                tokio::time::timeout(Duration::from_secs(10), read.read_to_end(&mut rest)).await;
            assert!(closed.is_ok(), "the stuck upload was never released");
        }
        sender.abort();
        drop(read);
        ts.stop().await;
    }
    holder.abort();
}

#[tokio::test]
async fn forwarded_proto_is_kept_only_from_trusted_proxies() {
    let upstream = start_upstream(|_| UpstreamReply::ok("ok")).await;
    let dir = tempfile::tempdir().unwrap();
    for (trusted, sent, expected) in [
        ("127.0.0.0/8", "X-Forwarded-Proto: https\r\n", "https"),
        ("127.0.0.0/8", "X-Forwarded-Proto: https, http\r\n", "http"),
        ("127.0.0.0/8", "X-Forwarded-Proto: gopher\r\n", "http"),
        ("127.0.0.0/8", "", "http"),
        ("10.0.0.0/8", "X-Forwarded-Proto: https\r\n", "http"),
    ] {
        let cfg = proxy_config(upstream.addr, "", "").replace(
            "[logging]",
            &format!("[http]\ntrusted_proxies = [\"{trusted}\"]\n[logging]"),
        );
        let ts = start_server(&cfg, dir.path()).await;
        let raw = format!("GET / HTTP/1.1\r\nHost: localhost\r\n{sent}Connection: close\r\n\r\n");
        assert_eq!(request(ts.data_addr(), &raw).await.status, 200);
        assert_eq!(
            upstream.header("x-forwarded-proto").as_deref(),
            Some(expected),
            "trusted {trusted}, sent {sent:?}"
        );
        ts.stop().await;
    }
}
