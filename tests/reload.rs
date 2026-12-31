//! Configuration reload (CFG-06) on the fast path and on the general path.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use nero::config::parse_config_str_with_base;

/// `extra` goes before the only server block, `routes` into it.
fn config(listen: &str, extra: &str, routes: &str) -> String {
    format!(
        r#"
config_version = 1
{extra}
[[servers]]
listen = [{listen}]
server_names = ["localhost"]
{routes}
[[servers.routes]]
path_prefix = "/none"
root = "."
"#
    )
}

const LISTEN: &str = "\"127.0.0.1:0\"";
const NO_ADMIN: &str = "[admin]\nenabled = false";

fn files(root: &str) -> String {
    format!("[[servers.routes]]\npath_prefix = \"/\"\nroot = \"{root}\"")
}

fn proxy(upstream: SocketAddr) -> (String, &'static str) {
    (
        format!("{NO_ADMIN}\n[[upstreams]]\nname = \"app\"\ntargets = [\"{upstream}\"]"),
        "[[servers.routes]]\npath_prefix = \"/\"\nproxy = \"app\"",
    )
}

fn reload(ts: &mut TestServer, toml: &str, base: &Path) -> Result<(), String> {
    let (config, _) = parse_config_str_with_base(toml, base).expect("valid configuration");
    ts.running.reload(config).map_err(|err| err.to_string())
}

/// Connect; a general connection first sends a request that is handed over.
async fn open(addr: SocketAddr, general: bool) -> PlainConn {
    let mut conn = connect(addr).await.unwrap();
    if general {
        assert_eq!(get(&mut conn, "/none/x").await.status, 404);
    }
    conn
}

async fn get(conn: &mut PlainConn, path: &str) -> RawResponse {
    conn.send_str(&format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"))
        .await
        .unwrap();
    conn.read_response(false).await.unwrap()
}

fn two_sites() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for site in ["one", "two"] {
        std::fs::create_dir(dir.path().join(site)).unwrap();
        std::fs::write(dir.path().join(site).join("a.txt"), site).unwrap();
    }
    dir
}

#[tokio::test]
async fn open_connections_use_the_new_configuration_for_the_next_request() {
    let dir = two_sites();
    // Older files are cached, which must not outlive the configuration.
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    for site in ["one", "two"] {
        let file = std::fs::File::options()
            .write(true)
            .open(dir.path().join(site).join("a.txt"));
        file.unwrap().set_modified(old).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(3100)).await;

    let mut ts = start_server(&config(LISTEN, NO_ADMIN, &files("one")), dir.path()).await;
    let addr = ts.data_addr();
    let mut conns = [open(addr, false).await, open(addr, true).await];
    for conn in &mut conns {
        for _ in 0..2 {
            let response = get(conn, "/a.txt").await;
            assert_eq!(response.body_string(), "one");
            assert_eq!(response.header("x-new"), None);
        }
    }
    let headers = "[servers.headers]\nset = { \"X-New\" = \"1\" }\n".to_string();
    let next = config(LISTEN, NO_ADMIN, &(headers + &files("two")));
    reload(&mut ts, &next, dir.path()).unwrap();
    for conn in &mut conns {
        for _ in 0..2 {
            let response = get(conn, "/a.txt").await;
            assert_eq!(response.body_string(), "two");
            assert_eq!(response.header("x-new"), Some("1"));
            assert_eq!(response.header("connection"), None);
        }
    }
    assert_eq!(ts.data_addr(), addr);
    assert_eq!(ts.metrics().snapshot().accepted_connections, 2);
    ts.stop().await;
}

#[tokio::test]
async fn requests_in_flight_finish_with_the_old_configuration() {
    let slow = |name: &'static str, delay| {
        start_upstream(move |_| UpstreamReply::ok(name).delay(Duration::from_millis(delay)))
    };
    let (old, new) = (slow("old", 400).await, slow("new", 0).await);
    let dir = tempfile::tempdir().unwrap();
    let (extra, routes) = proxy(old.addr);
    let mut ts = start_server(&config(LISTEN, &extra, routes), dir.path()).await;
    let mut conns = [
        open(ts.data_addr(), false).await,
        open(ts.data_addr(), true).await,
    ];
    for conn in &mut conns {
        // The second request is already waiting while the first is served.
        let request = "POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nok";
        conn.send_str(&request.repeat(2)).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (extra, routes) = proxy(new.addr);
    reload(&mut ts, &config(LISTEN, &extra, routes), dir.path()).unwrap();
    for conn in &mut conns {
        for expected in ["old", "new"] {
            let response = conn.read_response(false).await.unwrap();
            assert_eq!(response.body_string(), expected);
        }
    }
    assert_eq!(old.requests.lock().unwrap().len(), 2);
    ts.stop().await;
}

#[tokio::test]
async fn a_reload_that_fails_changes_nothing() {
    let dir = two_sites();
    let mut ts = start_server(&config(LISTEN, NO_ADMIN, &files("one")), dir.path()).await;
    let mut conn = open(ts.data_addr(), false).await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = taken.local_addr().map(|addr| (taken, addr)).unwrap();
    let free = free_port();
    let listen = format!("{LISTEN}, \"127.0.0.1:{free}\", \"{}\"", taken.1);
    let next = config(&listen, NO_ADMIN, &files("two"));
    let error = reload(&mut ts, &next, dir.path()).unwrap_err();
    assert!(error.contains("cannot bind"), "{error}");
    assert_eq!(get(&mut conn, "/a.txt").await.body_string(), "one");
    assert_eq!(ts.data_addrs().len(), 1);
    // The address that could be bound was released again.
    assert!(connect(([127, 0, 0, 1], free).into()).await.is_err());
    ts.stop().await;
}

#[tokio::test]
async fn listeners_are_added_and_removed() {
    let upstream =
        start_upstream(|_| UpstreamReply::ok("app").delay(Duration::from_millis(300))).await;
    let dir = tempfile::tempdir().unwrap();
    let (extra, routes) = proxy(upstream.addr);
    let (first, second) = (free_port(), free_port());
    let listen = |port: u16| format!("\"127.0.0.1:{port}\"");
    let addr = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
    let text = config(&listen(first), &extra, routes);
    let mut ts = start_server(&text, dir.path()).await;
    let mut idle = open(addr(first), false).await;
    let mut busy = [
        open(addr(first), false).await,
        open(addr(first), true).await,
    ];
    for conn in &mut busy {
        conn.send_str("GET /x HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let text = config(&listen(second), &extra, routes);
    reload(&mut ts, &text, dir.path()).unwrap();
    assert_eq!(ts.data_addrs(), [addr(second)]);

    // The new address works, the old one is closed, its requests finish.
    let mut conn = open(addr(second), false).await;
    assert_eq!(get(&mut conn, "/x").await.body_string(), "app");
    assert!(connect(addr(first)).await.is_err());
    for conn in &mut busy {
        let response = conn.read_response(false).await.unwrap();
        assert_eq!(response.body_string(), "app");
        assert!(conn.read_to_end().await.is_empty());
    }
    assert!(idle.read_to_end().await.is_empty());
    ts.stop().await;
}

#[tokio::test]
async fn clients_do_not_get_a_new_burst() {
    let upstream = start_upstream(|_| UpstreamReply::ok("app")).await;
    let dir = tempfile::tempdir().unwrap();
    let (extra, routes) = proxy(upstream.addr);
    let limited = |burst: u32| {
        let limit = format!("rate_limit = {{ requests_per_second = 1, burst = {burst} }}");
        config(LISTEN, &extra, &format!("{routes}\n{limit}"))
    };
    let mut ts = start_server(&limited(2), dir.path()).await;
    let mut conn = open(ts.data_addr(), false).await;
    assert_eq!(get(&mut conn, "/").await.status, 200);
    assert_eq!(get(&mut conn, "/").await.status, 200);
    reload(&mut ts, &limited(2), dir.path()).unwrap();
    assert_eq!(get(&mut conn, "/").await.status, 429);
    // Another limit starts with a full bucket.
    reload(&mut ts, &limited(3), dir.path()).unwrap();
    assert_eq!(get(&mut conn, "/").await.status, 200);
    ts.stop().await;
}

#[tokio::test]
async fn limits_logging_and_the_admin_address_change_too() {
    let dir = two_sites();
    let extra = |admin: u16, limit: u32, access_log: bool| {
        format!(
            "[admin]\nlisten = \"127.0.0.1:{admin}\"\n[limits]\nmax_connections = {limit}\n\
             [logging]\naccess_log = {access_log}"
        )
    };
    let (first, second) = (free_port(), free_port());
    let text = config(LISTEN, &extra(first, 1, true), &files("one"));
    let mut ts = start_server(&text, dir.path()).await;
    let mut conn = open(ts.data_addr(), false).await;
    assert_eq!(get(&mut conn, "/a.txt").await.status, 200);
    let mut refused = connect(ts.data_addr()).await.unwrap();
    assert_eq!(refused.read_response(false).await.unwrap().status, 503);

    // A request is logged just after its response was sent.
    let logged = Duration::from_millis(100);
    tokio::time::sleep(logged).await;
    let text = config(LISTEN, &extra(second, 2, false), &files("one"));
    reload(&mut ts, &text, dir.path()).unwrap();
    let mut admitted = open(ts.data_addr(), false).await;
    assert_eq!(get(&mut admitted, "/a.txt").await.status, 200);
    assert_eq!(ts.admin_addr().unwrap().port(), second);
    let health = "GET /__internal/health HTTP/1.1\r\nHost: x\r\n\r\n";
    let response = request(ts.admin_addr().unwrap(), health).await;
    assert!(response.body_string().contains("\"requests_received\":2"));
    assert!(connect(([127, 0, 0, 1], first).into()).await.is_err());

    tokio::time::sleep(logged).await;
    let text = config(LISTEN, NO_ADMIN, &files("one"));
    reload(&mut ts, &text, dir.path()).unwrap();
    assert_eq!(ts.admin_addr(), None);
    let logs = ts.stop().await;
    assert_eq!(logs.matches("\"event\":\"access\"").count(), 1, "{logs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_request_fails_while_reloading_under_load() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = two_sites();
    let (extra, routes) = proxy(upstream.addr);
    let text = |site: &str| {
        let site = files(site).replace("\"/\"", "\"/files\"");
        config(LISTEN, &extra, &format!("{routes}\n{site}"))
    };
    let mut ts = start_server(&text("one"), dir.path()).await;
    let addr = ts.data_addr();
    let stop = Arc::new(AtomicBool::new(false));
    let mut clients = tokio::task::JoinSet::new();
    for client in 0..16 {
        let stop = stop.clone();
        clients.spawn(async move {
            let mut conn = open(addr, client % 2 == 1).await;
            let mut served = 0;
            while !stop.load(Ordering::Relaxed) {
                let body = "x".repeat(served % 7000);
                conn.send_str(&format!(
                    "POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ))
                .await
                .unwrap();
                let response = conn.read_response(false).await.unwrap();
                assert!(response.status == 200 && response.body == body.as_bytes());
                let file = get(&mut conn, "/files/a.txt").await.body_string();
                assert!(file == "one" || file == "two");
                served += 1;
            }
            served
        });
    }
    for round in 0..40 {
        let site = if round % 2 == 0 { "two" } else { "one" };
        reload(&mut ts, &text(site), dir.path()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.store(true, Ordering::Relaxed);
    let served = clients.join_all().await;
    assert!(served.iter().all(|served| *served > 0));
    // Every client kept its first connection.
    assert_eq!(ts.metrics().snapshot().accepted_connections, 16);
    assert_eq!(ts.metrics().snapshot().failed_requests, 0);
    ts.stop().await;
}
