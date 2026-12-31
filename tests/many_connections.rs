//! 10,000 open connections, in a process of its own.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use tokio::sync::Semaphore;

const CONNECTIONS: usize = 10_000;

/// Client and server share this process, so each connection needs two files.
fn raise_file_limit() {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    let limit = getrlimit(Resource::Nofile);
    let needed = 2 * CONNECTIONS as u64 + 3000;
    assert!(
        limit.maximum.is_none_or(|maximum| maximum >= needed),
        "this test needs a hard limit of {needed} open files (ulimit -Hn)"
    );
    if limit.current.is_some_and(|current| current < needed) {
        let current = Some(needed);
        setrlimit(Resource::Nofile, Rlimit { current, ..limit }).unwrap();
    }
}

fn resident_mib() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find(|line| line.starts_with("VmRSS"))
        .unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<usize>()
        .unwrap()
        / 1024
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ten_thousand_connections_are_served() {
    raise_file_limit();
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        r#"
config_version = 1
[runtime]
worker_threads = 2
[admin]
enabled = false
[limits]
max_connections = {CONNECTIONS}
[[upstreams]]
name = "app"
targets = ["{}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
"#,
        upstream.addr
    );
    let ts = start_server(&config, dir.path()).await;
    let addr = ts.data_addr();
    let started = Instant::now();
    let before = resident_mib();

    // All connections stay open; at most 200 requests run at a time.
    let running = Arc::new(Semaphore::new(200));
    let mut connections = Vec::with_capacity(CONNECTIONS);
    for round in 0..3 {
        let mut tasks = Vec::with_capacity(CONNECTIONS);
        for index in 0..CONNECTIONS {
            let running = running.clone();
            let conn = connections.pop();
            tasks.push(tokio::spawn(async move {
                let _permit = running.acquire_owned().await.unwrap();
                let mut conn = match conn {
                    Some(conn) => conn,
                    None => connect(addr).await.unwrap(),
                };
                let body = format!("{round}-{index}");
                let request = format!(
                    "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                conn.send_str(&request).await.unwrap();
                let response = conn.read_response(false).await.unwrap();
                assert_eq!((response.status, response.body_string()), (200, body));
                conn
            }));
        }
        for task in tasks {
            connections.push(task.await.unwrap());
        }
        let snapshot = ts.metrics().snapshot();
        assert_eq!(snapshot.active_connections, CONNECTIONS as u64);
        assert_eq!(snapshot.failed_requests, 0);
    }
    println!(
        "3 requests on each of {CONNECTIONS} connections in {:?}; client and server grew by {} MiB",
        started.elapsed(),
        resident_mib() - before
    );

    // One more is refused, and there is room again after a client leaves.
    let mut extra = connect(addr).await.unwrap();
    let _ = extra
        .send_str("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await;
    assert_eq!(extra.read_response(false).await.unwrap().status, 503);
    drop(connections.pop());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let response = request(
        addr,
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(response.await.status, 200);

    // Idle connections do not hold up the shutdown.
    let stopping = Instant::now();
    ts.stop().await;
    assert!(stopping.elapsed() < Duration::from_secs(5));
}
