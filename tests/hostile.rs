//! Request smuggling, and peers that are slow or go away. Cases that exist on
//! both paths run on both.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn config(upstream: SocketAddr, extra: &str) -> String {
    format!(
        r#"
config_version = 1
[runtime]
worker_threads = 1
[admin]
enabled = false
{extra}
[[upstreams]]
name = "app"
targets = ["{upstream}"]
max_retries = 0
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
[[servers.routes]]
path_prefix = "/static"
root = "."
"#
    )
}

/// Connect; a general connection first sends a request that is handed over.
async fn open(addr: SocketAddr, general: bool) -> PlainConn {
    let mut conn = connect(addr).await.unwrap();
    if general {
        conn.send_str("GET /static/none HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().status, 404);
    }
    conn
}

/// An upstream that keeps every byte it gets and never answers.
async fn recording_upstream() -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let record = received.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let record = record.clone();
            tokio::spawn(async move {
                let mut part = [0; 4096];
                while let Ok(read @ 1..) = stream.read(&mut part).await {
                    record.lock().unwrap().extend_from_slice(&part[..read]);
                }
            });
        }
    });
    (addr, received)
}

const SMUGGLED: &str = "GET /smuggled HTTP/1.1\r\nHost: localhost\r\n\r\n";

#[tokio::test]
async fn unclear_request_framing_is_refused() {
    let (upstream, received) = recording_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream, ""), dir.path()).await;
    for headers in [
        "Content-Length: 5\r\nContent-Length: 6",
        "Content-Length: 6\r\nContent-Length: 5",
        "Content-Length: 5\r\nX: y\r\ncontent-length: 0",
        "Content-Length: 5, 6",
        "Content-Length: +5",
        "Content-Length: -5",
        "Content-Length: 0x5",
        "Content-Length: 5 5",
        "Content-Length:",
        "Content-Length: 18446744073709551616",
        "Content-Length : 5",
        "Content-Length: 5\r\nTransfer-Encoding: chunked",
        "Transfer-Encoding: chunked\r\nContent-Length: 5",
        "Content-Length: 5\r\nTransfer-Encoding: identity",
        "Content-Length: 5\r\nTransfer-Encoding:",
        "Transfer-Encoding: chunked\r\nContent-Length:",
        "Transfer-Encoding: xchunked",
        "Transfer-Encoding: identity",
        "Transfer-Encoding: chunked, identity",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: identity",
        "Transfer-Encoding : chunked",
        "Transfer-Encoding: \"chunked\"",
        "Transfer-Encoding: \x0bchunked",
        "X: y\r\n Transfer-Encoding: chunked",
        "Transfer-Encoding:\r\n chunked",
        "X: y\rTransfer-Encoding: chunked",
    ] {
        for general in [false, true] {
            for body in ["0\r\n\r\n", "5\r\nhello\r\n0\r\n\r\n"] {
                let mut conn = open(ts.data_addr(), general).await;
                let raw = format!(
                    "POST / HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n\r\n{body}{SMUGGLED}"
                );
                conn.send_str(&raw).await.unwrap();
                let case = format!("{headers:?}, general: {general}");
                let response = conn.read_response(false).await.expect(&case);
                assert_eq!(response.status, 400, "{case}");
                assert!(conn.read_to_end().await.is_empty(), "{case} must close");
            }
        }
    }
    let seen = received.lock().unwrap().clone();
    assert!(seen.is_empty(), "{}", String::from_utf8_lossy(&seen));
    ts.stop().await;
}

#[tokio::test]
async fn broken_chunks_end_the_connection() {
    let (upstream, received) = recording_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream, ""), dir.path()).await;
    for body in [
        "5\r\nhelloXX0\r\n\r\n",
        "5\r\nhello0\r\n\r\n",
        "4\r\nhello\r\n0\r\n\r\n",
        "g\r\nhello\r\n0\r\n\r\n",
        "-5\r\nhello\r\n0\r\n\r\n",
        "0x5\r\nhello\r\n0\r\n\r\n",
        "\r\nhello\r\n0\r\n\r\n",
        "5\nhello\r\n0\r\n\r\n",
        "5\r\nhello\n0\r\n\r\n",
        "10000000000000005\r\nhello\r\n0\r\n\r\n",
    ] {
        for general in [false, true] {
            let mut conn = open(ts.data_addr(), general).await;
            let raw = format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n{body}{SMUGGLED}"
            );
            conn.send_str(&raw).await.unwrap();
            let case = format!("{body:?}, general: {general}");
            let response = conn.read_response(false).await.expect(&case);
            assert_eq!(response.status, 400, "{case}");
            assert!(conn.read_to_end().await.is_empty(), "{case} must close");
        }
    }
    // The head may have been sent on, but no end of the body, and nothing after.
    let seen = String::from_utf8_lossy(&received.lock().unwrap()).into_owned();
    assert!(!seen.contains("smuggled"), "{seen}");
    assert!(!seen.contains("\r\n0\r\n\r\n"), "{seen}");
    ts.stop().await;
}

/// Equal lengths are clear (RFC 9112 §6.3), and are sent on as a single one.
#[tokio::test]
async fn repeated_equal_lengths_are_merged() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let record = heads.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\nhello") {
                head.push(stream.read_u8().await.unwrap());
            }
            record
                .lock()
                .unwrap()
                .push(String::from_utf8(head).unwrap());
            let reply = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nok";
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, ""), dir.path()).await;
    for general in [false, true] {
        let mut conn = open(ts.data_addr(), general).await;
        conn.send_str(
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello",
        )
        .await
        .unwrap();
        let response = conn.read_response(false).await.unwrap();
        assert_eq!(
            (response.status, response.body_string()),
            (200, "ok".into())
        );
        assert_eq!(
            response.headers_all("content-length"),
            ["2"],
            "general: {general}"
        );
    }
    // Upload and response in the same way on the fast path only.
    let mut conn = open(ts.data_addr(), false).await;
    conn.send_str("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello")
        .await
        .unwrap();
    let response = conn.read_response(false).await.unwrap();
    assert_eq!(response.headers_all("content-length"), ["2"]);
    for head in heads.lock().unwrap().iter() {
        let lengths = head
            .to_ascii_lowercase()
            .matches("content-length: 5\r\n")
            .count();
        assert_eq!(lengths, 1, "{head}");
    }
    ts.stop().await;
}

/// Requests behind a POST are answered in order, however the bytes arrive, and
/// a body that looks like a request stays a body.
#[tokio::test]
async fn pipelining_after_a_post_keeps_the_boundaries() {
    let upstream = start_upstream(|req| {
        let body = String::from_utf8_lossy(&req.body);
        UpstreamReply::ok(format!("{} {} {body}", req.method, req.target))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream.addr, ""), dir.path()).await;
    let post = |target: &str, body: &str| {
        format!(
            "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let chunked = "POST /4 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
                   3\r\nabc\r\n0\r\n\r\n";
    let raw = [
        post("/1", SMUGGLED),
        "GET /2 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
        post("/3", ""),
        chunked.to_string(),
        post("/5", "0\r\n\r\n"),
        "GET /6 HTTP/1.1\r\nHost: localhost\r\n\r\n".to_string(),
    ]
    .concat();
    let expected = [
        format!("POST /1 {SMUGGLED}"),
        "GET /2 ".to_string(),
        "POST /3 ".to_string(),
        "POST /4 abc".to_string(),
        "POST /5 0\r\n\r\n".to_string(),
        "GET /6 ".to_string(),
    ];
    for general in [false, true] {
        for step in [1, 7, 64, 150, raw.len()] {
            let mut conn = open(ts.data_addr(), general).await;
            conn.stream.set_nodelay(true).unwrap();
            for part in raw.as_bytes().chunks(step) {
                conn.send(part).await.unwrap();
                tokio::task::yield_now().await;
            }
            for expected in &expected {
                let response = conn.read_response(false).await.unwrap();
                assert_eq!(&response.body_string(), expected, "step {step}");
            }
        }
    }
    assert_eq!(upstream.requests.lock().unwrap().len(), 2 * 5 * 6);
    ts.stop().await;
}

/// Wait until every connection of the server ended.
async fn assert_all_closed(ts: &TestServer) {
    for _ in 0..200 {
        if ts.metrics().snapshot().active_connections == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("connections are left: {:?}", ts.metrics().snapshot());
}

/// Clients that send too slowly, or do not read, lose their connection and do
/// not hold up others on the same worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_clients_are_dropped_and_do_not_disturb_others() {
    let upstream = start_upstream(|req| match req.target.as_str() {
        "/large" => UpstreamReply::ok(vec![b'x'; 30_000_000]),
        _ => UpstreamReply::ok("quick"),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let timeouts = "[timeouts]\nheader_read = \"600ms\"\nbody_read = \"600ms\"\nwrite = \"600ms\"";
    let ts = start_server(&config(upstream.addr, timeouts), dir.path()).await;
    let addr = ts.data_addr();
    let mut slow = Vec::new();
    for general in [false, true] {
        for index in 0..20 {
            // A head that never ends, although bytes keep coming.
            slow.push(tokio::spawn(async move {
                let mut conn = open(addr, general).await;
                conn.send_str("GET / HTTP/1.1\r\n").await.unwrap();
                for _ in 0..40 {
                    if conn.send_str("X: 1\r\n").await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                assert!(conn.stream.write_all(b"X: 1\r\n").await.is_err());
            }));
            // A body that stops.
            slow.push(tokio::spawn(async move {
                let mut conn = open(addr, general).await;
                conn.send_str("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n\r\nab")
                    .await
                    .unwrap();
                assert_eq!(conn.read_response(false).await.unwrap().status, 408);
                assert!(conn.read_to_end().await.is_empty());
            }));
            // A response that is not read.
            if index >= 3 {
                continue;
            }
            slow.push(tokio::spawn(async move {
                let mut conn = open(addr, general).await;
                conn.send_str("GET /large HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(2500)).await;
                let mut read = 0;
                let mut part = vec![0; 65536];
                while let Ok(count @ 1..) = conn.stream.read(&mut part).await {
                    read += count;
                }
                assert!(read < 30_000_000, "the response must be cut off");
            }));
        }
    }
    let mut conn = open(addr, false).await;
    // If a worker waited for its slow clients, nearly every request would be
    // late. A few may be on a busy machine.
    let mut late = 0;
    for _ in 0..50 {
        let started = std::time::Instant::now();
        conn.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(conn.read_response(false).await.unwrap().status, 200);
        late += usize::from(started.elapsed() > Duration::from_millis(300));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(late <= 5, "{late} of 50 requests were late");
    drop(conn);
    for client in slow {
        client.await.unwrap();
    }
    assert_all_closed(&ts).await;
    ts.stop().await;
}

/// Clients that vanish in the middle of a request leave nothing behind, and
/// their partial requests never look complete to the upstream.
#[tokio::test]
async fn clients_that_vanish_leave_nothing_behind() {
    let upstream =
        start_upstream(|_| UpstreamReply::ok("ok").delay(Duration::from_millis(50))).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream.addr, ""), dir.path()).await;
    let large = format!(
        "POST /cut HTTP/1.1\r\nHost: localhost\r\nContent-Length: 500000\r\n\r\n{}",
        "x".repeat(200_000)
    );
    for raw in [
        "POST /cut HTTP/1.1\r\nHost: loc",
        "POST /cut HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n\r\nabc",
        "POST /cut HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nabc",
        &large,
        "GET /waiting HTTP/1.1\r\nHost: localhost\r\n\r\n",
    ] {
        for general in [false, true] {
            for reset in [false, true] {
                let mut conn = open(ts.data_addr(), general).await;
                conn.send_str(raw).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                if reset {
                    rustix::net::sockopt::set_socket_linger(&conn.stream, Some(Duration::ZERO))
                        .unwrap();
                }
            }
        }
    }
    assert_all_closed(&ts).await;
    {
        let requests = upstream.requests.lock().unwrap();
        assert!(requests.iter().all(|request| request.target != "/cut"));
    }
    let mut conn = open(ts.data_addr(), false).await;
    conn.send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(conn.read_response(false).await.unwrap().status, 200);
    ts.stop().await;
}

/// An upstream that goes away in the middle of its response: the client must
/// see that the response is incomplete, and the next request must work.
#[tokio::test]
async fn an_upstream_that_vanishes_cuts_the_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                let head = String::from_utf8(head).unwrap();
                if head.starts_with("POST") {
                    let mut body = [0; 5];
                    stream.read_exact(&mut body).await.unwrap();
                }
                let (reply, reset) = match head.split(' ').nth(1).unwrap() {
                    "/length" => ("HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\ncut", false),
                    "/length-reset" => ("HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\ncut", true),
                    "/chunked" => (
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\ncut\r\n",
                        false,
                    ),
                    "/chunked-reset" => (
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\ncut",
                        true,
                    ),
                    "/close-reset" => ("HTTP/1.1 200 OK\r\n\r\ncut", true),
                    "/head" => ("HTTP/1.1 200 OK\r\nContent-", false),
                    "/head-reset" => ("HTTP/1.1 200 OK\r\nContent-", true),
                    _ => (
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                        false,
                    ),
                };
                stream.write_all(reply.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                if reset {
                    let _ = rustix::net::sockopt::set_socket_linger(&stream, Some(Duration::ZERO));
                }
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, ""), dir.path()).await;
    for general in [false, true] {
        for method in ["GET", "POST"] {
            let request = |target: &str| match method {
                "GET" => format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
                _ => format!(
                    "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello"
                ),
            };
            for target in [
                "/length",
                "/length-reset",
                "/chunked",
                "/chunked-reset",
                "/close-reset",
            ] {
                let mut conn = open(ts.data_addr(), general).await;
                conn.send_str(&request(target)).await.unwrap();
                let case = format!("{method} {target}, general: {general}");
                let seen = String::from_utf8_lossy(&conn.read_to_end().await).into_owned();
                assert!(seen.starts_with("HTTP/1.1 200 "), "{case}: {seen}");
                assert!(!seen.contains("\r\n0\r\n"), "{case} looks complete: {seen}");
            }
            for target in ["/head", "/head-reset"] {
                let mut conn = open(ts.data_addr(), general).await;
                conn.send_str(&request(target)).await.unwrap();
                assert_eq!(conn.read_response(false).await.unwrap().status, 502);
                // The client did nothing wrong and may go on.
                conn.send_str(&request("/")).await.unwrap();
                assert_eq!(conn.read_response(false).await.unwrap().status, 200);
            }
        }
    }
    assert_all_closed(&ts).await;
    // Both paths log how much of a cut response was sent.
    let logs = ts.stop().await;
    let cut = logs
        .lines()
        .filter(|line| line.contains("\"status\":200") && !line.contains("\"/\""));
    let sizes: Vec<_> = cut
        .map(|line| {
            line.split("\"bytes\":")
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
        })
        .collect();
    assert_eq!(sizes, ["3"; 20], "{logs}");
}
