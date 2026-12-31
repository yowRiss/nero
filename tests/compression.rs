//! Gzip (CMP-01 to CMP-03) on the fast path and on the general path. Both must
//! give the same result.

mod common;

use std::io::Read;
use std::net::SocketAddr;
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn config(upstream: SocketAddr, compression: &str) -> String {
    format!(
        r#"
config_version = 1
[runtime]
worker_threads = 1
[admin]
enabled = false
{compression}
[[upstreams]]
name = "app"
targets = ["{upstream}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
[[servers.routes]]
path_prefix = "/static"
root = "."
headers = {{ set = {{ "Cache-Control" = "public" }} }}
"#
    )
}

const ENABLED: &str = "[compression]\nenabled = true";

/// Connect; a general connection first sends a request that is handed over.
async fn open(addr: SocketAddr, general: bool) -> PlainConn {
    let mut conn = connect(addr).await.unwrap();
    if general {
        assert_eq!(send(&mut conn, "GET /static/none", "").await.status, 404);
    }
    conn
}

async fn send(conn: &mut PlainConn, line: &str, headers: &str) -> RawResponse {
    conn.send_str(&format!(
        "{line} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n"
    ))
    .await
    .unwrap();
    conn.read_response(line.starts_with("HEAD")).await.unwrap()
}

/// Send a request on both paths, compare the answers, and return one.
async fn both(conns: &mut [PlainConn; 2], line: &str, headers: &str) -> RawResponse {
    let [fast, general] = conns;
    let fast = send(fast, line, headers).await;
    let general = send(general, line, headers).await;
    let facts = |response: &RawResponse| {
        let mut headers: Vec<_> = response
            .headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .filter(|(name, _)| name != "date")
            .collect();
        headers.sort();
        (response.status, headers, content(response))
    };
    assert_eq!(facts(&fast), facts(&general), "{line} {headers}");
    fast
}

/// The body as the application sent it.
fn content(response: &RawResponse) -> Vec<u8> {
    if response.header("content-encoding") != Some("gzip") || response.body.is_empty() {
        return response.body.clone();
    }
    let mut out = Vec::new();
    let mut decoder = flate2::read::GzDecoder::new(&response.body[..]);
    decoder.read_to_end(&mut out).expect("complete gzip stream");
    out
}

fn text(len: usize) -> String {
    let words = (0..).map(|n: u32| format!("word{} ", n.wrapping_mul(2_654_435_761) % 5000));
    let mut out = String::new();
    for word in words {
        if out.len() >= len {
            break;
        }
        out.push_str(&word);
    }
    out.truncate(len);
    out
}

const GZIP: &str = "Accept-Encoding: gzip, deflate, br\r\n";

#[tokio::test]
async fn static_files_are_compressed_with_correct_validators() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    // In memory, on disk, and too large to be compressed as a whole.
    let sizes = [("a.html", 5000), ("b.js", 300_000), ("c.css", 3_000_000)];
    for (name, size) in sizes {
        std::fs::write(dir.path().join(name), text(size)).unwrap();
    }
    std::fs::write(dir.path().join("d.png"), text(5000)).unwrap();
    std::fs::write(dir.path().join("e.html"), text(1023)).unwrap();
    let ts = start_server(&config(upstream.addr, ENABLED), dir.path()).await;
    let mut conns = [
        open(ts.data_addr(), false).await,
        open(ts.data_addr(), true).await,
    ];
    for (name, size) in sizes {
        // The third request finds the file in the cache.
        let get = format!("GET /static/{name}");
        let mut response = both(&mut conns, &get, GZIP).await;
        for _ in 0..2 {
            response = both(&mut conns, &get, GZIP).await;
        }
        assert_eq!(response.header("content-encoding"), Some("gzip"));
        assert_eq!(response.header("vary"), Some("Accept-Encoding"));
        assert_eq!(response.header("accept-ranges"), None);
        assert_eq!(content(&response), text(size).as_bytes());
        assert!(response.body.len() < size / 2);
        let weak = response.header("etag").unwrap().to_string();
        assert!(weak.starts_with("W/\""), "{weak}");

        let plain = both(&mut conns, &get, "").await;
        assert_eq!(plain.header("content-encoding"), None);
        assert_eq!(plain.header("vary"), Some("Accept-Encoding"));
        assert_eq!(plain.header("accept-ranges"), Some("bytes"));
        assert_eq!(plain.body, text(size).as_bytes());
        let strong = plain.header("etag").unwrap().to_string();
        assert_eq!(weak, format!("W/{strong}"));

        // Either validator matches; the answer carries the one of its own 200.
        for (accept, own) in [(GZIP, &weak), ("", &strong)] {
            for known in [&weak, &strong] {
                let headers = format!("{accept}If-None-Match: {known}\r\n");
                let unmodified = both(&mut conns, &get, &headers).await;
                assert_eq!(unmodified.status, 304);
                assert_eq!(unmodified.header("etag"), Some(own.as_str()));
                assert_eq!(unmodified.header("vary"), Some("Accept-Encoding"));
                assert_eq!(unmodified.header("content-encoding"), None);
            }
        }

        // Ranges always come from the uncompressed file.
        let range = format!("{GZIP}Range: bytes=10-19\r\nIf-Range: {strong}\r\n");
        let part = both(&mut conns, &get, &range).await;
        assert_eq!((part.status, part.body.len()), (206, 10));
        assert_eq!(part.header("content-encoding"), None);
        assert_eq!(part.header("etag"), Some(strong.as_str()));

        let head = both(&mut conns, &format!("HEAD /static/{name}"), GZIP).await;
        assert_eq!(head.header("content-encoding"), Some("gzip"));
        assert_eq!(
            head.header("content-length"),
            response.header("content-length")
        );
    }
    for name in ["d.png", "e.html"] {
        let response = both(&mut conns, &format!("GET /static/{name}"), GZIP).await;
        assert_eq!(response.header("content-encoding"), None);
        assert_eq!(response.header("vary"), None);
        assert!(!response.header("etag").unwrap().starts_with("W/"));
    }
    for refused in ["gzip;q=0", "br", "identity"] {
        let accept = format!("Accept-Encoding: {refused}\r\n");
        let response = both(&mut conns, "GET /static/a.html", &accept).await;
        assert_eq!(response.header("content-encoding"), None);
    }
    ts.stop().await;
}

#[tokio::test]
async fn a_changed_file_is_compressed_again() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.html");
    std::fs::write(&file, text(5000)).unwrap();
    let ts = start_server(&config(upstream.addr, ENABLED), dir.path()).await;
    let mut conn = open(ts.data_addr(), false).await;
    // Old enough to be cached.
    tokio::time::sleep(Duration::from_millis(3100)).await;
    for _ in 0..3 {
        let response = send(&mut conn, "GET /static/a.html", GZIP).await;
        assert_eq!(content(&response), text(5000).as_bytes());
    }
    std::fs::write(&file, text(6000)).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let response = send(&mut conn, "GET /static/a.html", GZIP).await;
    assert_eq!(content(&response), text(6000).as_bytes());
    ts.stop().await;
}

#[tokio::test]
async fn proxied_responses_are_compressed_when_that_is_allowed() {
    let upstream = start_upstream(|req| {
        let json = UpstreamReply::status(200).header("Content-Type", "application/json");
        match req.target.as_str() {
            "/chunked" => json.with_body(text(200_000)).stream_chunks(7),
            "/large" => json.with_body(text(2_000_000)),
            "/error" => UpstreamReply::status(422)
                .header("Content-Type", "application/json")
                .with_body(text(3000)),
            "/small" => json.with_body(text(1000)),
            "/encoded" => json.header("Content-Encoding", "br").with_body(text(3000)),
            "/fixed" => json
                .header("Cache-Control", "no-transform")
                .with_body(text(3000)),
            "/image" => UpstreamReply::status(200)
                .header("Content-Type", "image/webp")
                .with_body(text(3000)),
            "/empty" => UpstreamReply::status(204),
            _ => json
                .header("ETag", "\"v1\"")
                .header("Vary", "Origin")
                .header("Accept-Ranges", "bytes")
                .with_body(text(3000 + req.body.len())),
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream.addr, ENABLED), dir.path()).await;
    let mut conns = [
        open(ts.data_addr(), false).await,
        open(ts.data_addr(), true).await,
    ];
    for (path, size) in [
        ("/", 3000),
        ("/chunked", 200_000),
        ("/large", 2_000_000),
        ("/error", 3000),
    ] {
        let response = both(&mut conns, &format!("GET {path}"), GZIP).await;
        assert_eq!(response.header("content-encoding"), Some("gzip"), "{path}");
        assert_eq!(content(&response), text(size).as_bytes());
        assert!(response.body.len() < size / 2);
        let plain = both(&mut conns, &format!("GET {path}"), "").await;
        assert_eq!(plain.header("content-encoding"), None);
        assert!(plain.headers_all("vary").contains(&"Accept-Encoding"));
        assert_eq!(plain.body, text(size).as_bytes());
    }
    let response = both(&mut conns, "GET /", GZIP).await;
    assert_eq!(response.header("etag"), Some("W/\"v1\""));
    assert_eq!(response.headers_all("vary"), ["Origin", "Accept-Encoding"]);
    assert_eq!(response.header("accept-ranges"), None);
    let head = both(&mut conns, "HEAD /", GZIP).await;
    assert_eq!(head.header("content-encoding"), Some("gzip"));
    assert_eq!(head.header("content-length"), None);

    for path in ["/small", "/encoded", "/fixed", "/image", "/empty"] {
        let response = both(&mut conns, &format!("GET {path}"), GZIP).await;
        assert_ne!(response.header("content-encoding"), Some("gzip"), "{path}");
        assert_eq!(response.header("vary"), None, "{path}");
    }
    let range = format!("{GZIP}Range: bytes=0-5\r\n");
    let response = both(&mut conns, "GET /", &range).await;
    assert_eq!(response.header("content-encoding"), None);

    // A request that follows in the same write is not disturbed.
    for conn in &mut conns {
        let post =
            format!("POST / HTTP/1.1\r\nHost: localhost\r\n{GZIP}Content-Length: 5\r\n\r\nhello");
        conn.send_str(&post.repeat(3)).await.unwrap();
        for _ in 0..3 {
            let response = conn.read_response(false).await.unwrap();
            assert_eq!(content(&response), text(3005).as_bytes());
        }
    }

    // HTTP/1.0 clients may not know gzip or chunked bodies.
    let old = format!("GET / HTTP/1.0\r\nHost: localhost\r\n{GZIP}\r\n");
    let response = request(ts.data_addr(), &old).await;
    assert_eq!(response.header("content-encoding"), None);
    ts.stop().await;
}

/// Parts of a streamed response must arrive when they are sent, and a response
/// that breaks off must not look complete.
#[tokio::test]
async fn streams_are_flushed_and_truncation_is_visible() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                let first = text(2000);
                let start = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                     Transfer-Encoding: chunked\r\n\r\n7d0\r\n{first}\r\n"
                );
                stream.write_all(start.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(600)).await;
                stream.write_all(b"5\r\nab").await.unwrap();
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(addr, ENABLED), dir.path()).await;
    for general in [false, true] {
        let mut conn = open(ts.data_addr(), general).await;
        let request = format!("GET / HTTP/1.1\r\nHost: localhost\r\n{GZIP}\r\n");
        conn.send_str(&request).await.unwrap();
        let mut received = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
        let mut part = [0; 4096];
        while let Ok(Ok(read)) =
            tokio::time::timeout_at(deadline, conn.stream.read(&mut part)).await
        {
            received.extend_from_slice(&part[..read]);
        }
        let start = find_bytes(&received, b"\x1f\x8b").expect("compressed data");
        let mut seen = Vec::new();
        let _ = flate2::read::GzDecoder::new(&received[start..]).read_to_end(&mut seen);
        assert_eq!(seen, text(2000).as_bytes(), "general: {general}");

        received.extend(conn.read_to_end().await);
        assert!(!received.ends_with(b"0\r\n\r\n"), "general: {general}");
    }
    ts.stop().await;
}

#[tokio::test]
async fn nothing_changes_while_compression_is_disabled() {
    let upstream = start_upstream(|_| {
        UpstreamReply::status(200)
            .header("Content-Type", "text/html")
            .with_body(text(5000))
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.html"), text(5000)).unwrap();
    let ts = start_server(&config(upstream.addr, ""), dir.path()).await;
    let mut conns = [
        open(ts.data_addr(), false).await,
        open(ts.data_addr(), true).await,
    ];
    for path in ["/", "/static/a.html"] {
        let response = both(&mut conns, &format!("GET {path}"), GZIP).await;
        assert_eq!(response.header("content-encoding"), None);
        assert_eq!(response.header("vary"), None);
        assert_eq!(response.body, text(5000).as_bytes());
    }
    ts.stop().await;
}
