//! Proxied requests with a body, on the fast path and on the general path.
//! Unless noted otherwise, both must give the same result.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    Fast,
    General,
}

const BOTH: [Path; 2] = [Path::Fast, Path::General];

/// One worker makes pooling exact.
fn config(upstream: SocketAddr, upstream_extra: &str, route_extra: &str) -> String {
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
{upstream_extra}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
{route_extra}
[[servers.routes]]
path_prefix = "/static"
root = "."
[[servers.routes]]
path_prefix = "/denied"
proxy = "app"
deny_ips = ["127.0.0.0/8"]
"#
    )
}

/// Connect, and for the general path send a request the fast path hands over;
/// the connection then stays there. Static files keep it from the upstream.
async fn open(addr: SocketAddr, path: Path) -> PlainConn {
    let mut conn = connect(addr).await.unwrap();
    if path == Path::General {
        conn.send_str("GET /static/none HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().status, 404);
    }
    conn
}

/// The general path sends header names in lower case, the fast path as they are.
fn served_by(request: &RecordedRequest) -> Path {
    if request.headers.iter().any(|(name, _)| name == "X-Case") {
        Path::Fast
    } else {
        Path::General
    }
}

fn post(target: &str, body: &str) -> String {
    format!(
        "POST {target} HTTP/1.1\r\nHost: localhost\r\nX-Case: 1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

const GET: &str = "GET /after HTTP/1.1\r\nHost: localhost\r\nX-Case: 1\r\n\r\n";

/// An upstream that runs `serve` for every connection.
async fn raw_upstream<F, R>(serve: F) -> (SocketAddr, Arc<AtomicUsize>)
where
    F: Fn(TcpStream, usize) -> R + Send + 'static,
    R: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let index = count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(serve(stream, index));
        }
    });
    (addr, accepted)
}

/// Read a request head byte by byte, so that the body stays in the socket.
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    Some(String::from_utf8(head).unwrap())
}

#[tokio::test]
async fn both_paths_forward_the_same_request_and_response() {
    let upstream = start_upstream(|req| {
        UpstreamReply::status(201)
            .header("X-Reply", "1")
            .with_body(format!("{} {}", req.method, req.body.len()))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream.addr, "", ""), dir.path()).await;

    let big = "x".repeat(300_000);
    let cases = [
        ("POST", Some("{\"a\":1}")),
        ("PUT", Some("put")),
        ("PATCH", Some("patch")),
        ("DELETE", Some("why")),
        ("POST", Some("")),
        ("PUT", Some("")),
        ("DELETE", Some("")),
        ("DELETE", None),
        // Around and above the size of the first read.
        ("POST", Some(&big[..3900])),
        ("POST", Some(&big[..4096])),
        ("POST", Some(&big[..9000])),
        ("POST", Some(&big[..])),
    ];
    let mut seen = Vec::new();
    for path in BOTH {
        let mut conn = open(ts.data_addr(), path).await;
        let mut results = Vec::new();
        for (method, body) in cases {
            let length = body.map_or(String::new(), |body| {
                format!("Content-Length: {}\r\n", body.len())
            });
            conn.send_str(&format!(
                "{method} /a/b?c=%20d HTTP/1.1\r\nHost: localhost\r\nX-Case: 1\r\n\
                 X-Forwarded-For: 6.6.6.6\r\nForwarded: for=6.6.6.6\r\nCookie: a=b\r\n\
                 Content-Type: application/json\r\n{length}\r\n{}",
                body.unwrap_or("")
            ))
            .await
            .unwrap();
            let response = conn.read_response(false).await.unwrap();
            let mut headers = response.headers.clone();
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("date"));
            headers.iter_mut().for_each(|h| h.0.make_ascii_lowercase());
            headers.sort();
            results.push((response.status, headers, response.body));
        }
        let mut requests = std::mem::take(&mut *upstream.requests.lock().unwrap());
        assert_eq!(requests.len(), cases.len());
        let mut forwarded = Vec::new();
        for (request, (method, body)) in requests.iter_mut().zip(cases) {
            assert_eq!(served_by(request), path, "{method}");
            assert_eq!(request.body, body.unwrap_or("").as_bytes());
            request
                .headers
                .iter_mut()
                .for_each(|h| h.0.make_ascii_lowercase());
            request.headers.sort();
            forwarded.push((request.target.clone(), request.headers.clone()));
        }
        seen.push((forwarded, results));
    }
    assert_eq!(seen[0].1, seen[1].1, "responses differ");
    assert_eq!(seen[0].0, seen[1].0, "upstream requests differ");
    ts.stop().await;
}

#[tokio::test]
async fn a_connection_stays_on_the_fast_path_after_a_body() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream.addr, "", ""), dir.path()).await;
    let mut conn = open(ts.data_addr(), Path::Fast).await;
    // Pipelined, so the end of each body must be found exactly.
    let big = "0123456789".repeat(2_000);
    let raw = [
        &post("/1", "one"),
        GET,
        &post("/2", &big),
        &post("/3", ""),
        GET,
    ]
    .concat();
    conn.send_str(&raw).await.unwrap();
    for expected in ["one", "", &big, "", ""] {
        let response = conn.read_response(false).await.unwrap();
        assert_eq!(
            (response.status, response.body_string().as_str()),
            (200, expected)
        );
    }
    let requests = upstream.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|r| served_by(r) == Path::Fast));
    assert_eq!(upstream.accepted.load(Ordering::SeqCst), 1);
    let log = ts.stop().await;
    let access: Vec<_> = log.lines().filter(|l| l.contains("\"access\"")).collect();
    assert_eq!(access.len(), 5);
    assert!(access[0].contains("\"method\":\"POST\"") && access[0].contains("\"path\":\"/1\""));
}

#[tokio::test]
async fn refusals_are_the_same_on_both_paths() {
    let upstream = start_upstream(|_| UpstreamReply::ok("reached")).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
    let cfg = config(upstream.addr, "", "max_body_size = \"100B\"");
    let ts = start_server(&cfg, dir.path()).await;
    let long = "x".repeat(101);
    for (raw, status) in [
        (post("/", &long), 413),
        (post("/", &long[..100]), 200),
        (post("/static/a.txt", "x"), 405),
        (post("/denied", "x"), 403),
        (post("/a/../../b", "x"), 403),
        (post("/", "x").replace("Host: localhost", "Host: "), 400),
    ] {
        for path in BOTH {
            let mut conn = open(ts.data_addr(), path).await;
            conn.send_str(&raw).await.unwrap();
            let response = conn.read_response(false).await.unwrap();
            assert_eq!(response.status, status, "{path:?} {raw:?}");
        }
    }
    assert_eq!(upstream.requests.lock().unwrap().len(), 2);
    ts.stop().await;
}

#[tokio::test]
async fn an_early_answer_reaches_the_client() {
    // Answers after the head and closes, or keeps the connection open.
    for close in [true, false] {
        let (addr, accepted) = raw_upstream(move |mut stream, _| async move {
            while read_head(&mut stream).await.is_some() {
                let reply = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 6\r\n\r\ndenied";
                stream.write_all(reply).await.unwrap();
                if close {
                    return;
                }
                // The rest of the body is never read.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ts = start_server(&config(addr, "", "max_body_size = \"64MiB\""), dir.path()).await;
        for path in BOTH {
            let mut conn = open(ts.data_addr(), path).await;
            let head = "POST /up HTTP/1.1\r\nHost: localhost\r\nContent-Length: 30000000\r\n\r\n";
            conn.send_str(head).await.unwrap();
            conn.send(&[b'x'; 50_000]).await.unwrap();
            let response = conn.read_response(false).await.unwrap();
            assert_eq!(
                (response.status, response.body_string().as_str()),
                (401, "denied"),
                "{path:?} close={close}"
            );
        }
        // Nobody may reuse a connection that still expects body bytes.
        let mut conn = open(ts.data_addr(), Path::Fast).await;
        conn.send_str(GET).await.unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().status, 401);
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
        ts.stop().await;
    }
}

#[tokio::test]
async fn the_answer_may_be_streamed_while_the_body_is_uploaded() {
    const SIZE: usize = 20_000_000;
    let (addr, _) = raw_upstream(|mut stream, _| async move {
        read_head(&mut stream).await.unwrap();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        let (mut read, mut write) = stream.split();
        let _ = tokio::io::copy(&mut read, &mut write).await;
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, "", "max_body_size = \"64MiB\""), dir.path()).await;
    for path in BOTH {
        let conn = open(ts.data_addr(), path).await;
        let (mut read, mut write) = conn.stream.into_split();
        let sender = tokio::spawn(async move {
            let head =
                format!("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {SIZE}\r\n\r\n");
            write.write_all(head.as_bytes()).await.unwrap();
            let body: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
            write.write_all(&body).await.unwrap();
            write
        });
        // Let every buffer on the way fill up before reading anything.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut received = Vec::new();
        let mut chunk = vec![0; 65536];
        while find_bytes(&received[..received.len().min(1000)], b"\r\n\r\n")
            .is_none_or(|head| received.len() < head + 4 + SIZE)
        {
            let read = tokio::time::timeout(Duration::from_secs(5), read.read(&mut chunk));
            let read = read
                .await
                .expect("both directions must keep moving")
                .unwrap();
            assert_ne!(read, 0, "{path:?}: closed after {} bytes", received.len());
            received.extend_from_slice(&chunk[..read]);
        }
        let body = &received[received.len() - SIZE..];
        assert!(body.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
        drop(sender.await.unwrap());
    }
    ts.stop().await;
}

#[tokio::test]
async fn a_body_is_never_sent_twice() {
    // Every connection answers once, then reads one more request and closes
    // without an answer: the upstream may have acted on that request.
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let heads = Arc::new(Mutex::new(Vec::new()));
        let log = heads.clone();
        let (addr, _) = raw_upstream(move |mut stream, _| {
            let log = log.clone();
            async move {
                for answer in [true, false] {
                    let Some(head) = read_head(&mut stream).await else {
                        return;
                    };
                    log.lock().unwrap().push(head);
                    let _ = stream.read_exact(&mut [0; 4]).await;
                    if answer {
                        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                        stream.write_all(reply).await.unwrap();
                    }
                }
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ts = start_server(&config(addr, "max_retries = 3", ""), dir.path()).await;
        for path in BOTH {
            heads.lock().unwrap().clear();
            let mut conn = open(ts.data_addr(), path).await;
            for status in [200, 502] {
                let raw = post("/", "data").replacen("POST", method, 1);
                conn.send_str(&raw).await.unwrap();
                let response = conn.read_response(false).await.unwrap();
                assert_eq!(response.status, status, "{path:?} {method}");
            }
            assert_eq!(heads.lock().unwrap().len(), 2, "{path:?} {method}");
        }
        ts.stop().await;
    }
}

#[tokio::test]
async fn an_empty_post_is_never_repeated_but_an_empty_put_is() {
    for (method, attempts) in [("POST", 1), ("PATCH", 1), ("PUT", 3), ("DELETE", 3)] {
        let (addr, accepted) = raw_upstream(|mut stream, _| async move {
            read_head(&mut stream).await;
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ts = start_server(&config(addr, "max_retries = 2", ""), dir.path()).await;
        for path in BOTH {
            accepted.store(0, Ordering::SeqCst);
            let mut conn = open(ts.data_addr(), path).await;
            let raw = post("/", "").replacen("POST", method, 1);
            conn.send_str(&raw).await.unwrap();
            assert_eq!(conn.read_response(false).await.unwrap().status, 502);
            assert_eq!(
                accepted.load(Ordering::SeqCst),
                attempts,
                "{path:?} {method}"
            );
        }
        ts.stop().await;
    }
}

#[tokio::test]
async fn a_pooled_connection_the_upstream_just_closed_is_not_used_for_a_post() {
    // Closes right after each answer without announcing it.
    let (addr, accepted) = raw_upstream(|mut stream, _| async move {
        read_head(&mut stream).await.unwrap();
        stream.read_exact(&mut [0; 4]).await.unwrap();
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        stream.write_all(reply).await.unwrap();
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, "", ""), dir.path()).await;
    let mut conn = open(ts.data_addr(), Path::Fast).await;
    for _ in 0..20 {
        conn.send_str(&post("/", "data")).await.unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().status, 200);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 20);
    ts.stop().await;
}

#[tokio::test]
async fn a_failed_upload_leaves_nothing_behind() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(upstream.addr, "", "body_read_timeout = \"200ms\"");
    let ts = start_server(&cfg, dir.path()).await;
    for path in BOTH {
        // The client stalls in the middle of the body.
        let mut conn = open(ts.data_addr(), path).await;
        let partial = "POST /slow HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n\r\nabc";
        conn.send_str(partial).await.unwrap();
        assert_eq!(
            conn.read_response(false).await.unwrap().status,
            408,
            "{path:?}"
        );
        assert!(conn.read_to_end().await.is_empty(), "{path:?} must close");
        // The client goes away in the middle of the body.
        let mut conn = open(ts.data_addr(), path).await;
        conn.send_str(partial).await.unwrap();
        drop(conn);
        // Later requests are not affected.
        let mut conn = open(ts.data_addr(), path).await;
        conn.send_str(&post("/", "next")).await.unwrap();
        let response = conn.read_response(false).await.unwrap();
        assert_eq!((response.status, response.body), (200, b"next".to_vec()));
    }
    // Incomplete requests never count as requests at the upstream.
    let requests = upstream.requests.lock().unwrap().clone();
    assert!(requests.iter().all(|request| request.body == b"next"));
    ts.stop().await;
}

#[tokio::test]
async fn a_dead_upstream_gives_502_and_keeps_the_connection() {
    let dead = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
    let ts = start_server(&config(dead, "", ""), dir.path()).await;
    for path in BOTH {
        let mut conn = open(ts.data_addr(), path).await;
        for _ in 0..2 {
            conn.send_str(&post("/", "data")).await.unwrap();
            assert_eq!(
                conn.read_response(false).await.unwrap().status,
                502,
                "{path:?}"
            );
        }
        conn.send_str("GET /static/a.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(
            conn.read_response(false).await.unwrap().body,
            b"a",
            "{path:?}"
        );
    }
    ts.stop().await;
}
