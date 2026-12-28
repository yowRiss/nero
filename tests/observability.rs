//! Monitoring, logging, response headers, unknown-host policy, and metrics.

mod common;

use std::time::Duration;

use common::*;
use serde_json::Value;

fn config_with(extra: &str, admin: &str) -> String {
    format!(
        r#"
config_version = 1
[logging]
level = "info"
{extra}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
{admin}
"#
    )
}

fn stdout_file(dir: &std::path::Path) {
    std::fs::write(dir.join("index.html"), b"hello monitoring").unwrap();
}

async fn get_json(addr: std::net::SocketAddr, path: &str) -> (u16, Value) {
    let r = request(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
    )
    .await;
    let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
    (r.status, v)
}

#[tokio::test]
async fn admin_health_and_stats_report_counters_and_are_not_counted() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    let admin = r#"
[admin]
enabled = true
listen = "127.0.0.1:0"
"#;
    let ts = start_server(&config_with("", admin), dir.path()).await;
    let admin_addr = ts.admin_addr().expect("admin listener");
    let data = ts.data_addr();

    // Two data requests, one 200 and one 404.
    for path in ["/", "/missing"] {
        let r = request(
            data,
            &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .await;
        let _ = r.status;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, health) = get_json(admin_addr, "/__internal/health").await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "running");
    assert_eq!(health["version"], "0.1.0");
    assert!(health["uptime_seconds"].is_u64());
    assert_eq!(health["requests_received"], 2);
    assert_eq!(health["responses_sent"], 2);
    assert_eq!(health["accepted_connections"], 2);
    assert_eq!(health["failed_requests"], 0);

    let (status, stats) = get_json(admin_addr, "/__internal/stats").await;
    assert_eq!(status, 200);
    assert_eq!(stats["requests_received"], 2);
    assert_eq!(stats["responses_sent"], 2);
    assert_eq!(stats["accepted_connections"], 2);
    assert_eq!(stats["failed_requests"], 0);
    assert!(stats["active_connections"].is_u64());

    // Admin requests are not counted.
    let (_, stats2) = get_json(admin_addr, "/__internal/stats").await;
    assert_eq!(stats2["requests_received"], 2);
    assert_eq!(stats2["responses_sent"], 2);
    assert_eq!(stats2["accepted_connections"], 2);

    // Admin methods and paths.
    let r = request(
        admin_addr,
        "POST /__internal/health HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 405);
    let r = request(
        admin_addr,
        "GET /nope HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 404);
    // /__internal/ready is P1 and must not exist in 0.1.0.
    let r = request(
        admin_addr,
        "GET /__internal/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 404);
    ts.stop().await;
}

#[tokio::test]
async fn health_reports_shutting_down_during_drain() {
    let dir = tempfile::tempdir().unwrap();
    let upstream =
        start_upstream(|_| UpstreamReply::ok("slow").delay(Duration::from_millis(400))).await;
    let cfg = format!(
        r#"
config_version = 1
[admin]
enabled = true
listen = "127.0.0.1:0"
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
    let admin_addr = ts.admin_addr().unwrap();
    let data = ts.data_addr();
    let TestServer { running, .. } = ts;

    let inflight = tokio::spawn(async move {
        let mut conn = connect(data).await.unwrap();
        conn.timeout = Duration::from_secs(10);
        conn.send_str("GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        conn.read_response(false).await.unwrap()
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let shutdown = tokio::spawn(async move {
        running.shutdown().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (status, health) = get_json(admin_addr, "/__internal/health").await;
    assert_eq!(status, 503, "health: {health}");
    assert_eq!(health["status"], "shutting_down");
    assert_eq!(inflight.await.unwrap().status, 200);
    shutdown.await.unwrap();
}

#[tokio::test]
async fn access_logs_are_structured_and_never_contain_secrets() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    let admin = "[admin]\nenabled = false\n";
    let ts = start_server(&config_with("", admin), dir.path()).await;
    let data = ts.data_addr();
    let r = request(
        data,
        "GET /?q=1 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer super-secret-token\r\nCookie: session=super-secret-cookie\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Allow the body-completion log to be enqueued before shutdown.
    let logs = ts.stop().await;
    assert!(
        !logs.contains("super-secret-token") && !logs.contains("super-secret-cookie"),
        "secrets leaked into logs: {logs}"
    );
    let access: Vec<Value> = logs
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v["event"] == "access")
        .collect();
    assert_eq!(access.len(), 1, "logs: {logs}");
    let a = &access[0];
    assert!(a["timestamp"].is_string());
    assert_eq!(a["level"], "info");
    assert!(a["request_id"].is_u64());
    assert_eq!(a["client_ip"], "127.0.0.1");
    assert_eq!(a["host"], "localhost");
    assert_eq!(a["method"], "GET");
    assert_eq!(a["path"], "/?q=1");
    assert_eq!(a["status"], 200);
    assert_eq!(a["bytes"], 16);
    assert!(a["duration_ms"].is_number());
    // Static responses have no upstream.
    assert_eq!(a["upstream"], "-");
    assert!(!logs.contains("Authorization"));
    assert!(!logs.contains("Cookie"));
}

#[tokio::test]
async fn access_log_can_be_disabled_and_text_format_works() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    let cfg = r#"
config_version = 1
[logging]
level = "info"
format = "json"
access_log = false
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
"#;
    let ts = start_server(cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let logs = ts.stop().await;
    assert!(!logs.contains("\"event\":\"access\""), "logs: {logs}");

    let dir2 = tempfile::tempdir().unwrap();
    stdout_file(dir2.path());
    let cfg = r#"
config_version = 1
[logging]
level = "info"
format = "text"
access_log = true
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
"#;
    let ts2 = start_server(cfg, dir2.path()).await;
    let r = request(
        ts2.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let logs = ts2.stop().await;
    let access_line = logs
        .lines()
        .find(|l| l.contains("INFO access"))
        .unwrap_or_else(|| panic!("no text access log in: {logs}"));
    assert!(access_line.contains("method=GET"), "{access_line}");
    assert!(access_line.contains("path=/"), "{access_line}");
    assert!(access_line.contains("status=200"), "{access_line}");
    assert!(access_line.contains("client_ip=127.0.0.1"), "{access_line}");
}

#[tokio::test]
async fn failed_requests_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    let dead_port = free_port();
    let cfg = format!(
        r#"
config_version = 1
[logging]
access_log = false
[admin]
enabled = true
listen = "127.0.0.1:0"
[[upstreams]]
name = "dead"
targets = ["127.0.0.1:{dead_port}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/api"
proxy = "dead"
[[servers.routes]]
path_prefix = "/"
root = "."
"#
    );
    let ts = start_server(&cfg, dir.path()).await;
    let data = ts.data_addr();
    let admin = ts.admin_addr().unwrap();
    let r = request(
        data,
        "GET /api/x HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 502);
    let r = request(
        data,
        "GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 404);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (_, stats) = get_json(admin, "/__internal/stats").await;
    assert_eq!(stats["requests_received"], 2);
    assert_eq!(stats["responses_sent"], 2);
    assert_eq!(stats["failed_requests"], 1, "stats: {stats}");
    ts.stop().await;
}

#[tokio::test]
async fn server_level_headers_apply_to_errors_and_route_headers_override() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    std::fs::create_dir_all(dir.path().join("assets")).unwrap();
    std::fs::write(dir.path().join("assets/app.js"), b"console.log(1)").unwrap();
    let cfg = r#"
config_version = 1
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[servers.headers]
set = { "Strict-Transport-Security" = "max-age=31536000", "X-Content-Type-Options" = "nosniff", "Cache-Control" = "no-cache" }
remove = ["X-Powered-By"]

[[servers.routes]]
path_prefix = "/assets"
root = "assets"
headers = { set = { "Cache-Control" = "public, max-age=60" } }

[[servers.routes]]
path_prefix = "/"
root = "."
"#;
    let ts = start_server(cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = request(
        addr,
        "GET /assets/app.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("strict-transport-security"),
        Some("max-age=31536000")
    );
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.header("cache-control"), Some("public, max-age=60"));
    assert_eq!(r.header("server"), Some("nero/0.1.0"));

    // Server headers apply to errors too.
    let r = request(
        addr,
        "GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 404);
    assert_eq!(
        r.header("strict-transport-security"),
        Some("max-age=31536000")
    );
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    ts.stop().await;
}

#[tokio::test]
async fn server_header_can_be_disabled() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    let cfg = r#"
config_version = 1
[http]
server_header = false
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
"#;
    let ts = start_server(cfg, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.header("server").is_none());
    ts.stop().await;
}

#[tokio::test]
async fn unknown_host_default_and_reject_policies() {
    let dir = tempfile::tempdir().unwrap();
    stdout_file(dir.path());
    let base = r#"
config_version = 1
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "."
"#;
    let ts = start_server(base, dir.path()).await;
    let r = request(
        ts.data_addr(),
        "GET / HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200, "default server should serve unknown hosts");
    ts.stop().await;

    let reject = base.replace("[admin]", "[http]\nunknown_host = \"reject\"\n[admin]");
    let ts2 = start_server(&reject, dir.path()).await;
    let r = request(
        ts2.data_addr(),
        "GET / HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 421, "raw head: {}", r.raw_head);
    // A known host still works.
    let r = request(
        ts2.data_addr(),
        "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    ts2.stop().await;
}
