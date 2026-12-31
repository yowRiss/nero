//! Rate limits (RL-01 to RL-03) on the fast path and on the general path.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::*;

/// `/limited` and `/static` allow three requests at once and one per second.
fn config(upstream: SocketAddr) -> String {
    format!(
        r#"
config_version = 1
[runtime]
worker_threads = 2
[admin]
enabled = false
[http]
trusted_proxies = ["127.0.0.1/32"]
[[upstreams]]
name = "app"
targets = ["{upstream}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[servers.headers]
set = {{ "X-Server" = "1" }}
[[servers.routes]]
path_prefix = "/"
proxy = "app"
[[servers.routes]]
path_prefix = "/limited"
proxy = "app"
rate_limit = {{ requests_per_second = 1, burst = 3 }}
headers = {{ set = {{ "X-Route" = "1" }} }}
[[servers.routes]]
path_prefix = "/static"
root = "."
rate_limit = {{ requests_per_second = 1, burst = 3 }}
[[servers.routes]]
path_prefix = "/none"
root = "."
"#
    )
}

/// Connect; a general connection first sends a request that is handed over.
async fn open(addr: SocketAddr, general: bool) -> PlainConn {
    let mut conn = connect(addr).await.unwrap();
    if general {
        let response = send(&mut conn, "GET /none/x", "9.9.9.9", "").await;
        assert_eq!(response.status, 404);
    }
    conn
}

async fn send(conn: &mut PlainConn, line: &str, client: &str, body: &str) -> RawResponse {
    let length = match body {
        "" => String::new(),
        body => format!("Content-Length: {}\r\n", body.len()),
    };
    conn.send_str(&format!(
        "{line} HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {client}\r\n{length}\r\n{body}"
    ))
    .await
    .unwrap();
    conn.read_response(line.starts_with("HEAD")).await.unwrap()
}

#[tokio::test]
async fn both_paths_refuse_alike_and_share_one_bucket() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "file").unwrap();
    let ts = start_server(&config(upstream.addr), dir.path()).await;

    // Index 0 is on the fast path, index 1 on the general path.
    let mut conns = [
        open(ts.data_addr(), false).await,
        open(ts.data_addr(), true).await,
    ];
    for (line, body) in [
        ("GET /static/a.txt", ""),
        ("GET /limited/x", ""),
        ("POST /limited/x", "{\"a\":1}"),
    ] {
        let client = format!("192.0.2.{}", line.len() + body.len());
        for path in [0, 1, 0] {
            assert_eq!(
                send(&mut conns[path], line, &client, body).await.status,
                200,
                "{line}"
            );
        }
        let mut refusals = Vec::new();
        // The connections stay usable, so the loop can go on with them.
        for conn in &mut conns {
            let refused = send(conn, line, &client, body).await;
            assert_eq!(refused.status, 429, "{line}");
            assert_eq!(refused.header("retry-after"), Some("1"));
            assert_eq!(refused.header("x-server"), Some("1"));
            assert_eq!(refused.header("connection"), None);
            let mut headers = refused.headers.clone();
            headers.retain(|(name, _)| name != "date");
            headers.sort();
            refusals.push((headers, refused.body_string()));
        }
        assert_eq!(refusals[0], refusals[1]);
    }
    // Refused requests never reached the upstream.
    assert_eq!(upstream.requests.lock().unwrap().len(), 6);
    let logs = ts.stop().await;
    assert_eq!(logs.matches("\"status\":429").count(), 6);
}

#[tokio::test]
async fn limits_are_per_client_and_per_route() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "file").unwrap();
    let ts = start_server(&config(upstream.addr), dir.path()).await;
    for general in [false, true] {
        let mut conn = open(ts.data_addr(), general).await;
        let net = if general { "2001:db8:1" } else { "2001:db8:2" };
        for host in 1..=3 {
            let client = format!("{net}:7::{host}");
            let response = send(&mut conn, "GET /limited", &client, "").await;
            assert_eq!(response.status, 200);
        }
        // The same /64, another /64, another route, and a route without limit.
        for (line, client, status) in [
            ("GET /limited", "7::ffff", 429),
            ("GET /limited", "8::1", 200),
            ("GET /static/a.txt", "7::1", 200),
            ("GET /", "7::1", 200),
        ] {
            let response = send(&mut conn, line, &format!("{net}:{client}"), "").await;
            assert_eq!(response.status, status, "{line} {client}");
        }
        // Tokens come back with time.
        tokio::time::sleep(Duration::from_millis(1050)).await;
        let response = send(&mut conn, "GET /limited", &format!("{net}:7::1"), "").await;
        assert_eq!(response.status, 200);
    }
    ts.stop().await;
}

#[tokio::test]
async fn a_forged_address_does_not_get_a_new_bucket() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    let text = config(upstream.addr).replace("127.0.0.1/32", "10.0.0.0/8");
    let ts = start_server(&text, dir.path()).await;
    for general in [false, true] {
        let mut conn = open(ts.data_addr(), general).await;
        for host in 0..4 {
            let client = format!("192.0.2.{host}");
            let response = send(&mut conn, "GET /limited", &client, "").await;
            let refused = general || host == 3;
            assert_eq!(response.status, if refused { 429 } else { 200 });
        }
    }
    ts.stop().await;
}

#[tokio::test]
async fn a_refused_upload_gets_its_answer_and_the_connection_closes() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    let ts = start_server(&config(upstream.addr), dir.path()).await;
    for general in [false, true] {
        let client = if general { "192.0.2.1" } else { "192.0.2.2" };
        let mut conn = open(ts.data_addr(), general).await;
        for _ in 0..3 {
            let response = send(&mut conn, "GET /limited", client, "").await;
            assert_eq!(response.status, 200);
        }
        // Only the start of the body is sent before the answer arrives.
        conn.send_str(&format!(
            "POST /limited HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {client}\r\n\
             Content-Length: 500000\r\n\r\nstart"
        ))
        .await
        .unwrap();
        let response = conn.read_response(false).await.unwrap();
        assert_eq!(response.status, 429);
        if !general {
            // The general path closes without announcing it.
            assert_eq!(response.header("connection"), Some("close"));
        }
        assert!(conn.read_to_end().await.is_empty());
    }
    assert_eq!(upstream.requests.lock().unwrap().len(), 6);
    ts.stop().await;
}

/// 300 people behind one address start at the same moment: the burst decides.
#[tokio::test]
async fn a_shared_address_needs_a_burst_for_everyone() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    for (burst, expected) in [(100, 100), (300, 300)] {
        let text = config(upstream.addr).replace("burst = 3", &format!("burst = {burst}"));
        let ts = start_server(&text, dir.path()).await;
        let addr = ts.data_addr();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..300 {
            tasks.spawn(async move {
                let mut conn = connect(addr).await.unwrap();
                send(&mut conn, "POST /limited/login", "192.0.2.1", "{}").await
            });
        }
        let responses = tasks.join_all().await;
        let served = responses.iter().filter(|r| r.status == 200).count();
        // One more token may arrive while the requests come in.
        assert!((expected..=expected + 2).contains(&served), "{served}");
        ts.stop().await;
    }
}
