//! End-to-end static file serving and routing tests.
//!
//! These drive the real server (config parser, routing, response header
//! application, middleware) over TCP rather than calling `handle_static`
//! directly. Each test listens on an ephemeral port and disables the admin
//! listener so tests can run in parallel.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime};

use common::*;

fn write_file(dir: &Path, rel: &str, content: &[u8]) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// Build a config with one server. `global` is inserted before `[[servers]]`,
/// `server_extra` directly under the server, and `routes` after it.
fn server_config(global: &str, server_extra: &str, routes: &str) -> String {
    format!(
        r#"
config_version = 1
[admin]
enabled = false
[logging]
level = "debug"
{global}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
{server_extra}
{routes}
"#
    )
}

/// One server with a single static route `/` rooted at the temp directory.
fn simple_config() -> String {
    server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
    )
}

fn build_request(method: &str, target: &str, headers: &[(&str, &str)]) -> String {
    let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (name, value) in headers {
        raw.push_str(name);
        raw.push_str(": ");
        raw.push_str(value);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    raw
}

async fn get(addr: SocketAddr, target: &str) -> RawResponse {
    request(addr, &build_request("GET", target, &[])).await
}

async fn get_with(addr: SocketAddr, target: &str, headers: &[(&str, &str)]) -> RawResponse {
    request(addr, &build_request("GET", target, headers)).await
}

async fn head_with(addr: SocketAddr, target: &str, headers: &[(&str, &str)]) -> RawResponse {
    request_with_head(addr, &build_request("HEAD", target, headers), true).await
}

async fn post_with_body(addr: SocketAddr, target: &str, body: &str) -> RawResponse {
    let raw = format!(
        "POST {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    request(addr, &raw).await
}

fn future_http_date() -> String {
    httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(3_600))
}

// ---------------------------------------------------------------------------
// Basic serving, MIME types, HEAD
// ---------------------------------------------------------------------------

#[tokio::test]
async fn basic_get_head_and_mime_overrides() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "hello.txt", b"hello world");
    write_file(dir.path(), "page.html", b"<h1>hi</h1>");
    write_file(dir.path(), "data.json", b"{\"ok\":true}");
    write_file(dir.path(), "font.xyz", b"custom");

    let cfg = server_config(
        "[http.mime_types]\nxyz = \"application/x-custom\"",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "hello world");
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.header("content-length"), Some("11"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    let etag = r.header("etag").expect("ETag header");
    assert!(etag.starts_with('"') && etag.ends_with('"'), "etag: {etag}");
    assert!(r.header("last-modified").is_some());
    assert!(
        r.header("server")
            .map(|v| v.starts_with("nero/"))
            .unwrap_or(false),
        "default Server header missing: {:?}",
        r.header("server")
    );

    // HEAD has the same metadata headers but no body.
    let r = head_with(addr, "/hello.txt", &[]).await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.header("content-length"), Some("11"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert!(r.header("etag").is_some());
    assert!(r.header("last-modified").is_some());

    let r = get(addr, "/page.html").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(r.body_string(), "<h1>hi</h1>");

    let r = get(addr, "/data.json").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("application/json"));

    // The `[http.mime_types]` override wins over the built-in table.
    let r = get(addr, "/font.xyz").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("application/x-custom"));
    assert_eq!(r.body_string(), "custom");

    ts.stop().await;
}

#[tokio::test]
async fn not_found_and_method_not_allowed() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "hello.txt", b"hello world");
    let ts = start_server(&simple_config(), dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/missing").await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    assert!(r.body_string().contains("404"));
    assert!(r
        .header("content-type")
        .unwrap_or("")
        .starts_with("text/html"));

    // POST to a static route is 405 with Allow.
    let r = post_with_body(addr, "/hello.txt", "").await;
    assert_eq!(r.status, 405, "raw head: {}", r.raw_head);
    assert_eq!(r.header("allow"), Some("GET, HEAD"));
    assert!(r.body_string().contains("405"));

    let r = request(addr, &build_request("DELETE", "/hello.txt", &[])).await;
    assert_eq!(r.status, 405, "raw head: {}", r.raw_head);
    assert_eq!(r.header("allow"), Some("GET, HEAD"));

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Directories and index files
// ---------------------------------------------------------------------------

#[tokio::test]
async fn directory_redirect_index_order_and_no_listing() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "ordered/first.html", b"first");
    write_file(dir.path(), "ordered/second.html", b"second");
    write_file(dir.path(), "ordered/index.html", b"index");
    write_file(dir.path(), "second-only/second.html", b"second-only");
    write_file(dir.path(), "second-only/index.html", b"index-only");
    write_file(dir.path(), "only-index/index.html", b"only-index");
    write_file(dir.path(), "empty/note.txt", b"not a listing");

    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "."
index = ["first.html", "second.html", "index.html"]
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    // `/dir` redirects to `/dir/`, keeping the query string.
    let r = get(addr, "/ordered?x=1&y=2").await;
    assert_eq!(r.status, 301, "raw head: {}", r.raw_head);
    assert_eq!(r.header("location"), Some("/ordered/?x=1&y=2"));
    assert!(r.body.is_empty());

    let r = get(addr, "/ordered").await;
    assert_eq!(r.status, 301, "raw head: {}", r.raw_head);
    assert_eq!(r.header("location"), Some("/ordered/"));

    let r = head_with(addr, "/ordered", &[]).await;
    assert_eq!(r.status, 301, "raw head: {}", r.raw_head);
    assert_eq!(r.header("location"), Some("/ordered/"));
    assert!(r.body.is_empty());

    // Index entries are tried in configured order: first.html beats the rest.
    let r = get(addr, "/ordered/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "first");
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));

    // second.html is earlier than index.html, so it wins here.
    let r = get(addr, "/second-only/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "second-only");

    // index.html is still found when the earlier entries are absent.
    let r = get(addr, "/only-index/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "only-index");

    // No index entry: 404, and no directory listing is generated.
    let r = get(addr, "/empty/").await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    let body = r.body_string();
    assert!(
        !body.contains("note.txt"),
        "directory listing leaked: {body}"
    );
    assert!(!body.contains("not a listing"));

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// SPA fallback
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spa_fallback_only_for_html_and_only_when_configured() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/home.txt", b"home");
    write_file(dir.path(), "appsite/index.html", b"<html>app</html>");
    write_file(dir.path(), "appsite/app.js", b"console.log('app')");

    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/app"
root = "appsite"
fallback = "/index.html"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    // A browser navigation to a client-side route gets the fallback.
    let r = get_with(addr, "/app/dashboard", &[("Accept", "text/html")]).await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "<html>app</html>");
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(r.header("content-length"), Some("16"));

    // Accept is case-insensitive and may be a list.
    let r = get_with(
        addr,
        "/app/another-route",
        &[("Accept", "TEXT/HTML,application/xhtml+xml")],
    )
    .await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "<html>app</html>");

    // Missing assets are not replaced with the HTML fallback.
    let r = get_with(addr, "/app/missing.js", &[("Accept", "*/*")]).await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("app"));

    let r = get_with(addr, "/app/missing.png", &[("Accept", "image/*")]).await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);

    // A real file wins even when the request accepts HTML.
    let r = get_with(addr, "/app/app.js", &[("Accept", "text/html")]).await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "console.log('app')");

    // The same missing navigation on a route without fallback is a 404.
    let r = get_with(addr, "/dashboard", &[("Accept", "text/html")]).await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    let r = get_with(addr, "/missing", &[("Accept", "text/html")]).await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);

    // The fallback route still serves its directory index normally.
    let r = get(addr, "/app/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "<html>app</html>");

    // HEAD fallback keeps the representation headers and drops the body.
    let r = head_with(addr, "/app/dashboard", &[("Accept", "text/html")]).await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-length"), Some("16"));
    assert!(r.body.is_empty());

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Dotfiles and deny_paths
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dotfiles_are_denied_but_well_known_and_allow_dotfiles_work() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/.env", b"SECRET=1");
    write_file(
        dir.path(),
        "site/.well-known/acme-challenge/token",
        b"token-ok",
    );
    write_file(dir.path(), "site/visible.txt", b"visible");
    write_file(dir.path(), "site/.git/config", b"git-secret");

    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/open"
root = "site"
allow_dotfiles = true
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/.env").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("SECRET"));

    let r = head_with(addr, "/.env", &[]).await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());

    // Dotfiles nested in a directory are denied too.
    let r = get(addr, "/.git/config").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("git-secret"));

    // `/.well-known/` is allowed by default.
    let r = get(addr, "/.well-known/acme-challenge/token").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "token-ok");

    let r = get(addr, "/visible.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "visible");

    // allow_dotfiles permits serving them through that route.
    let r = get(addr, "/open/.env").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "SECRET=1");
    let r = get(addr, "/open/.git/config").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "git-secret");

    ts.stop().await;
}

#[tokio::test]
async fn deny_paths_block_names_and_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "prod.env", b"SECRET=1");
    write_file(dir.path(), "a/b/prod.env", b"SECRET=2");
    write_file(dir.path(), "private/secret.txt", b"private-secret");
    write_file(dir.path(), "private/nested/secret.txt", b"nested-secret");
    write_file(dir.path(), "public.txt", b"public");

    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "."
deny_paths = ["*.env", "/private/*"]
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    for path in [
        "/prod.env",
        "/a/b/prod.env",
        "/private/secret.txt",
        "/private/nested/secret.txt",
        "/private/missing.txt",
    ] {
        let r = get(addr, path).await;
        assert_eq!(r.status, 403, "path {path}: raw head: {}", r.raw_head);
        let body = r.body_string();
        assert!(!body.contains("SECRET"));
        assert!(!body.contains("private-secret"));
        assert!(!body.contains("nested-secret"));
    }

    let r = get(addr, "/public.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "public");

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Traversal and symlink escapes
// ---------------------------------------------------------------------------

fn assert_traversal_blocked(r: &RawResponse, target: &str) {
    assert!(
        matches!(r.status, 400 | 403 | 404),
        "target {target} got status {} (head: {})",
        r.status,
        r.raw_head
    );
    let body = r.body_string();
    assert!(
        !body.contains("OUTSIDE_SECRET"),
        "target {target} leaked a file outside the root: {body}"
    );
    assert!(
        !body.contains("root:x:"),
        "target {target} leaked /etc/passwd: {body}"
    );
}

#[tokio::test]
async fn traversal_attempts_never_escape_the_root() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/index.html", b"inside-root");
    write_file(dir.path(), "outside.txt", b"OUTSIDE_SECRET");

    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    for target in [
        "/../outside.txt",
        "/%2e%2e/outside.txt",
        "/%252e%252e/outside.txt",
        "/../etc/passwd",
        "/%2e%2e/%2e%2e/etc/passwd",
        "/%252e%252e/%252e%252e/etc/passwd",
        "/..%2foutside.txt",
        "/a%00b",
    ] {
        let r = get(addr, target).await;
        assert_traversal_blocked(&r, target);
    }

    // Sanity check: normal files inside the root are still served.
    let r = get(addr, "/index.html").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "inside-root");

    ts.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escape_is_forbidden_but_inside_symlink_works() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "outside.txt", b"OUTSIDE_SECRET");
    write_file(dir.path(), "site/real.txt", b"inside");
    symlink(
        dir.path().join("outside.txt"),
        dir.path().join("site/escape.txt"),
    )
    .unwrap();
    symlink(dir.path(), dir.path().join("site/outdir")).unwrap();
    symlink(
        dir.path().join("site/real.txt"),
        dir.path().join("site/alias.txt"),
    )
    .unwrap();

    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/escape.txt").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("OUTSIDE_SECRET"));

    let r = get(addr, "/outdir/outside.txt").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("OUTSIDE_SECRET"));

    // A symlink whose target stays inside the root is fine.
    let r = get(addr, "/alias.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "inside");

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Conditional requests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn conditional_requests_use_etag_and_last_modified() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "hello.txt", b"hello world");
    let ts = start_server(&simple_config(), dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    let etag = r.header("etag").expect("ETag").to_string();
    let last_modified = r
        .header("last-modified")
        .expect("Last-Modified")
        .to_string();

    // Matching If-None-Match -> 304, no body, no Content-Length.
    let r = get_with(addr, "/hello.txt", &[("If-None-Match", &etag)]).await;
    assert_eq!(r.status, 304, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());
    assert!(r.header("content-length").is_none());
    assert_eq!(r.header("etag"), Some(etag.as_str()));
    assert_eq!(r.header("last-modified"), Some(last_modified.as_str()));

    // Wildcard If-None-Match also matches.
    let r = get_with(addr, "/hello.txt", &[("If-None-Match", "*")]).await;
    assert_eq!(r.status, 304, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());

    // If-Modified-Since at (or after) the mtime -> 304.
    let r = get_with(addr, "/hello.txt", &[("If-Modified-Since", &last_modified)]).await;
    assert_eq!(r.status, 304, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());

    let future = future_http_date();
    let r = get_with(addr, "/hello.txt", &[("If-Modified-Since", &future)]).await;
    assert_eq!(r.status, 304, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());

    // Non-matching If-None-Match wins over a future If-Modified-Since.
    let r = get_with(
        addr,
        "/hello.txt",
        &[
            ("If-None-Match", "\"not-this-etag\""),
            ("If-Modified-Since", &future),
        ],
    )
    .await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "hello world");

    // HEAD with matching validator is 304 with an empty body.
    let r = head_with(addr, "/hello.txt", &[("If-None-Match", &etag)]).await;
    assert_eq!(r.status, 304, "raw head: {}", r.raw_head);
    assert!(r.body.is_empty());
    assert!(r.header("content-length").is_none());

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Ranges and If-Range
// ---------------------------------------------------------------------------

#[tokio::test]
async fn byte_ranges_and_if_range() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "hello.txt", b"hello world");
    let ts = start_server(&simple_config(), dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200);
    let etag = r.header("etag").expect("ETag").to_string();

    // bytes=0-3
    let r = get_with(addr, "/hello.txt", &[("Range", "bytes=0-3")]).await;
    assert_eq!(r.status, 206, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes 0-3/11"));
    assert_eq!(r.header("content-length"), Some("4"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.body_string(), "hell");

    // Suffix range: last four bytes.
    let r = get_with(addr, "/hello.txt", &[("Range", "bytes=-4")]).await;
    assert_eq!(r.status, 206, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes 7-10/11"));
    assert_eq!(r.body_string(), "orld");

    // Open-ended range.
    let r = get_with(addr, "/hello.txt", &[("Range", "bytes=6-")]).await;
    assert_eq!(r.status, 206, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes 6-10/11"));
    assert_eq!(r.header("content-length"), Some("5"));
    assert_eq!(r.body_string(), "world");

    // Unsatisfiable range -> 416 with `bytes */len`.
    let r = get_with(addr, "/hello.txt", &[("Range", "bytes=999-")]).await;
    assert_eq!(r.status, 416, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes */11"));
    assert!(r.body_string().contains("416"));

    // Multiple ranges are served as the full representation.
    let r = get_with(addr, "/hello.txt", &[("Range", "bytes=0-1,3-4")]).await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-length"), Some("11"));
    assert!(r.header("content-range").is_none());
    assert_eq!(r.body_string(), "hello world");

    // If-Range with the current ETag -> 206.
    let r = get_with(
        addr,
        "/hello.txt",
        &[("Range", "bytes=0-3"), ("If-Range", &etag)],
    )
    .await;
    assert_eq!(r.status, 206, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes 0-3/11"));
    assert_eq!(r.body_string(), "hell");

    // If-Range mismatch -> full 200.
    let r = get_with(
        addr,
        "/hello.txt",
        &[("Range", "bytes=0-3"), ("If-Range", "\"not-the-etag\"")],
    )
    .await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-length"), Some("11"));
    assert!(r.header("content-range").is_none());
    assert_eq!(r.body_string(), "hello world");

    // Range on HEAD keeps the 206 headers but sends no body.
    let r = head_with(addr, "/hello.txt", &[("Range", "bytes=0-3")]).await;
    assert_eq!(r.status, 206, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes 0-3/11"));
    assert_eq!(r.header("content-length"), Some("4"));
    assert!(r.body.is_empty());

    // HEAD with an unsatisfiable range -> 416, no body.
    let r = head_with(addr, "/hello.txt", &[("Range", "bytes=999-")]).await;
    assert_eq!(r.status, 416, "raw head: {}", r.raw_head);
    assert_eq!(r.header("content-range"), Some("bytes */11"));
    assert!(r.body.is_empty());

    ts.stop().await;
}

#[tokio::test]
async fn large_file_streams_and_range_seeks() {
    let dir = tempfile::tempdir().unwrap();
    let content: Vec<u8> = (0..(256 * 1024 + 17) as u32)
        .map(|i| (i % 251) as u8)
        .collect();
    write_file(dir.path(), "big.bin", &content);
    let ts = start_server(&simple_config(), dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/big.bin").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(
        r.header("content-length"),
        Some(content.len().to_string().as_str())
    );
    assert_eq!(r.body, content);

    // A range starting well past the first 64 KiB read still seeks correctly.
    let r = get_with(addr, "/big.bin", &[("Range", "bytes=100000-100009")]).await;
    assert_eq!(r.status, 206, "raw head: {}", r.raw_head);
    assert_eq!(
        r.header("content-range"),
        Some("bytes 100000-100009/262161")
    );
    assert_eq!(r.body, &content[100_000..100_010]);

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Server-level and route-level response headers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn server_headers_apply_to_success_and_error_responses() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/hello.txt", b"hello");
    let cfg = server_config(
        "",
        r#"headers = { set = { "X-Server" = "yes", "X-Common" = "server", "X-Remove" = "server" } }"#,
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.header("x-server"), Some("yes"));
    assert_eq!(r.header("x-common"), Some("server"));
    assert_eq!(r.header("x-remove"), Some("server"));

    // Server headers also apply to 404, 405, and 403.
    let r = get(addr, "/missing").await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    assert_eq!(r.header("x-server"), Some("yes"));
    assert_eq!(r.header("x-common"), Some("server"));
    assert_eq!(r.header("x-remove"), Some("server"));

    let r = post_with_body(addr, "/hello.txt", "").await;
    assert_eq!(r.status, 405, "raw head: {}", r.raw_head);
    assert_eq!(r.header("x-server"), Some("yes"));

    ts.stop().await;
}

#[tokio::test]
async fn route_headers_override_and_remove_server_headers() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/hello.txt", b"hello");
    write_file(dir.path(), "site/.env", b"secret");
    let cfg = server_config(
        "",
        r#"headers = { set = { "X-Server" = "yes", "X-Common" = "server", "X-Remove" = "server" } }"#,
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"
headers = { set = { "X-Common" = "route", "X-Route" = "route" }, remove = ["X-Remove", "Last-Modified"] }
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.header("x-server"), Some("yes"));
    // Route set overrides the server value for the same name.
    assert_eq!(r.header("x-common"), Some("route"));
    assert_eq!(r.header("x-route"), Some("route"));
    // Route remove wins over the server's value.
    assert!(r.header("x-remove").is_none());
    // Route headers can remove headers supplied by the handler too.
    assert!(r.header("last-modified").is_none());
    assert_eq!(r.body_string(), "hello");

    // Route headers apply to errors generated inside the route.
    let r = get(addr, "/missing").await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    assert_eq!(r.header("x-server"), Some("yes"));
    assert_eq!(r.header("x-common"), Some("route"));
    assert_eq!(r.header("x-route"), Some("route"));
    assert!(r.header("x-remove").is_none());

    let r = get(addr, "/.env").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert_eq!(r.header("x-route"), Some("route"));
    assert_eq!(r.header("x-common"), Some("route"));

    ts.stop().await;
}

#[tokio::test]
async fn server_header_can_be_disabled() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "hello.txt", b"hello");
    let cfg = server_config(
        "[http]\nserver_header = false",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert!(r.header("server").is_none());

    let r = get(addr, "/missing").await;
    assert_eq!(r.status, 404, "raw head: {}", r.raw_head);
    assert!(r.header("server").is_none());

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Route matching
// ---------------------------------------------------------------------------

#[tokio::test]
async fn route_matching_uses_longest_prefix_and_segment_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/x.txt", b"site-x");
    write_file(dir.path(), "site/apix/x.txt", b"apix-site");
    write_file(dir.path(), "site/pxish", b"pxish-site");
    write_file(dir.path(), "api/x.txt", b"api-x");
    write_file(dir.path(), "api/index.html", b"api-index");
    write_file(dir.path(), "api/users-ish", b"api-usersish");
    write_file(dir.path(), "users/x.txt", b"users-x");
    write_file(dir.path(), "users/index.html", b"users-index");

    let upstream =
        start_upstream(|req| UpstreamReply::ok(format!("upstream:{} {}", req.method, req.target)))
            .await;
    let upstream_block = format!(
        "[[upstreams]]\nname = \"echo\"\ntargets = [\"{}\"]\n",
        upstream.addr
    );
    let cfg = server_config(
        &upstream_block,
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/api"
root = "api"

[[servers.routes]]
path_prefix = "/api/users"
root = "users"

[[servers.routes]]
path_prefix = "/px"
proxy = "echo"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    // `/` route.
    let r = get(addr, "/x.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "site-x");

    // `/api` route strips its prefix.
    let r = get(addr, "/api/x.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "api-x");

    // `/api/users` is a longer prefix than `/api` and wins.
    let r = get(addr, "/api/users/x.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "users-x");

    // `/api` must not match `/apix` on a partial segment.
    let r = get(addr, "/apix/x.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "apix-site");

    // `/api/users` must not match `/api/users-ish`.
    let r = get(addr, "/api/users-ish").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "api-usersish");

    // `/px` proxy route must not match `/pxish`; the static `/` route serves it.
    let r = get(addr, "/pxish").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "pxish-site");

    // Exact route prefixes still redirect directories and serve indexes.
    let r = get(addr, "/api").await;
    assert_eq!(r.status, 301, "raw head: {}", r.raw_head);
    assert_eq!(r.header("location"), Some("/api/"));

    let r = get(addr, "/api/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "api-index");

    let r = get(addr, "/api/users/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "users-index");

    // The proxy action is selected for `/px` and receives the full path.
    let r = get(addr, "/px/thing?x=1").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "upstream:GET /px/thing?x=1");
    assert_eq!(upstream.requests.lock().unwrap().len(), 1);

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Per-route body limits and timeouts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn per_route_max_body_size_returns_413() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/hello.txt", b"hello world");
    let cfg = server_config(
        "[limits]\nmax_body_size = \"1MiB\"",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/small"
root = "site"
max_body_size = "10B"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    // Global default allows the body, so the static handler returns 405.
    let r = post_with_body(addr, "/hello.txt", "01234567890123456789").await;
    assert_eq!(r.status, 405, "raw head: {}", r.raw_head);
    assert_eq!(r.header("allow"), Some("GET, HEAD"));

    // The `/small` route rejects a declared Content-Length over its limit.
    let r = post_with_body(addr, "/small/hello.txt", "01234567890123456789").await;
    assert_eq!(r.status, 413, "raw head: {}", r.raw_head);
    assert!(r.body_string().contains("413"));

    // A body within the route limit still reaches the static handler.
    let r = post_with_body(addr, "/small/hello.txt", "hello").await;
    assert_eq!(r.status, 405, "raw head: {}", r.raw_head);
    assert_eq!(r.header("allow"), Some("GET, HEAD"));

    // Chunked bodies are bounded by the same per-route limit.
    let body = "01234567890123456789";
    let raw = format!(
        "POST /small/hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        body.len(),
        body
    );
    let r = request(addr, &raw).await;
    assert_eq!(r.status, 413, "raw head: {}", r.raw_head);

    ts.stop().await;
}

#[tokio::test]
async fn per_route_body_read_timeout_returns_408() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/hello.txt", b"hello world");
    let cfg = server_config(
        "[timeouts]\nbody_read = \"5s\"",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/slow"
root = "site"
body_read_timeout = "200ms"
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    // Declare a 10-byte body, send only 3 bytes, and wait for the per-route
    // timeout to fire.
    let mut conn = connect(addr).await.unwrap();
    conn.timeout = Duration::from_secs(3);
    conn.send_str(
        "POST /slow/hello.txt HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc",
    )
    .await
    .unwrap();
    let started = std::time::Instant::now();
    let r = conn.read_response(false).await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(r.status, 408, "raw head: {}", r.raw_head);
    assert!(
        elapsed >= Duration::from_millis(120),
        "timeout fired too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "timeout too slow: {elapsed:?}"
    );

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// IP access rules
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ip_access_rules_use_the_peer_when_proxy_is_untrusted() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/hello.txt", b"hello");
    let cfg = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/allow"
root = "site"
allow_ips = ["203.0.113.0/24"]

[[servers.routes]]
path_prefix = "/deny"
root = "site"
deny_ips = ["127.0.0.0/8"]

[[servers.routes]]
path_prefix = "/deny-other"
root = "site"
deny_ips = ["203.0.113.0/24"]
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    let r = get(addr, "/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);

    // 127.0.0.1 is not in 203.0.113.0/24, so the allow rule rejects it.
    let r = get(addr, "/allow/hello.txt").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("hello"));

    // Because the peer is untrusted, a forged X-Forwarded-For is ignored.
    let r = get_with(
        addr,
        "/allow/hello.txt",
        &[("X-Forwarded-For", "203.0.113.5")],
    )
    .await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("hello"));

    // deny_ips matches the TCP peer.
    let r = get(addr, "/deny/hello.txt").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);

    // A deny rule for a different range leaves the peer allowed.
    let r = get(addr, "/deny-other/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "hello");

    ts.stop().await;
}

#[tokio::test]
async fn trusted_proxy_forwarded_for_controls_access_rules() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "site/hello.txt", b"hello");
    let cfg = server_config(
        "[http]\ntrusted_proxies = [\"127.0.0.0/8\"]",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "site"

[[servers.routes]]
path_prefix = "/allow"
root = "site"
allow_ips = ["203.0.113.0/24"]

[[servers.routes]]
path_prefix = "/deny"
root = "site"
deny_ips = ["203.0.113.0/24"]
"#,
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();

    // Trusted proxy: X-Forwarded-For is used as the client identity.
    let r = get_with(
        addr,
        "/allow/hello.txt",
        &[("X-Forwarded-For", "203.0.113.5")],
    )
    .await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "hello");

    let r = get_with(
        addr,
        "/allow/hello.txt",
        &[("X-Forwarded-For", "198.51.100.7")],
    )
    .await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);

    // Without X-Forwarded-For the peer address is the client, and it is not
    // in the allow list.
    let r = get(addr, "/allow/hello.txt").await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);

    // deny_ips applies to the resolved client, not the proxy peer.
    let r = get_with(
        addr,
        "/deny/hello.txt",
        &[("X-Forwarded-For", "203.0.113.5")],
    )
    .await;
    assert_eq!(r.status, 403, "raw head: {}", r.raw_head);
    assert!(!r.body_string().contains("hello"));

    // Without X-Forwarded-For the resolved client is 127.0.0.1, which the
    // deny rule does not cover.
    let r = get(addr, "/deny/hello.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "hello");

    ts.stop().await;
}

#[tokio::test]
async fn overlapping_roots_do_not_share_symlink_permissions() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "secret.txt", b"SECRET");
    write_file(dir.path(), "app/index.html", b"app");
    std::os::unix::fs::symlink("../secret.txt", dir.path().join("app/link.txt")).unwrap();
    let config = server_config(
        "",
        "",
        r#"
[[servers.routes]]
path_prefix = "/"
root = "app"
[[servers.routes]]
path_prefix = "/wide"
root = "."
"#,
    );
    let ts = start_server(&config, dir.path()).await;
    let addr = ts.data_addr();
    assert_eq!(get(addr, "/link.txt").await.status, 403);
    // The wider root may serve the file, which puts the path in the cache.
    assert_eq!(get(addr, "/wide/app/link.txt").await.status, 200);
    assert_eq!(get(addr, "/link.txt").await.status, 403);
    ts.stop().await;
}

#[tokio::test]
async fn replaced_file_is_served_whole_with_a_new_etag() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "app.js", b"old");
    let ts = start_server(&simple_config(), dir.path()).await;
    let addr = ts.data_addr();
    let old = get(addr, "/app.js").await;
    assert_eq!(old.body, b"old");

    write_file(dir.path(), "app.js.tmp", b"new and longer");
    std::fs::rename(dir.path().join("app.js.tmp"), dir.path().join("app.js")).unwrap();
    let old_etag = old.header("etag").unwrap();
    let new = get_with(addr, "/app.js", &[("If-None-Match", old_etag)]).await;
    assert_eq!(new.status, 200);
    assert_eq!(new.body, b"new and longer");
    assert_ne!(new.header("etag"), Some(old_etag));
    let head = request_with_head(addr, &build_request("HEAD", "/app.js", &[]), true).await;
    assert_eq!(head.header("content-length"), Some("14"));
    assert_eq!(head.header("etag"), new.header("etag"));
    ts.stop().await;
}

#[tokio::test]
async fn directory_redirect_never_points_at_another_host() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "docs/index.html", b"docs");
    let ts = start_server(&simple_config(), dir.path()).await;
    let r = get(ts.data_addr(), "//docs?x=1").await;
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("/docs/?x=1"));
    ts.stop().await;
}
