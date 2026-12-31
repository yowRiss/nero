//! Small, dependency-light HTTP helpers shared by the server core, the static
//! file handler, and the reverse proxy.

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HOST,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, RETRY_AFTER, SERVER, TE, TRAILER,
    TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, HeaderName, Response, StatusCode};
use http_body::Body;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, Full};

/// Boxed error used by response and request bodies.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Response body type used throughout NERO. `Unsync` avoids requiring every
/// streaming body (including `Incoming` and `File`) to be `Sync`.
pub type ResBody = UnsyncBoxBody<Bytes, BoxError>;

/// Request body type used when forwarding to an upstream.
pub type ReqBody = UnsyncBoxBody<Bytes, BoxError>;

/// Wrap any body in [`ResBody`].
pub fn box_body<B>(body: B) -> ResBody
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    body.map_err(Into::into).boxed_unsync()
}

/// An empty body.
pub fn body_empty() -> ResBody {
    Empty::<Bytes>::new()
        .map_err(|never| -> BoxError { match never {} })
        .boxed_unsync()
}

/// A body holding a fixed buffer.
pub fn body_full(bytes: impl Into<Bytes>) -> ResBody {
    Full::new(bytes.into())
        .map_err(|never| -> BoxError { match never {} })
        .boxed_unsync()
}

/// The reason phrase for a status code, without the trailing detail.
pub fn status_text(status: StatusCode) -> String {
    format!(
        "{} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Error")
    )
}

/// Write an HTTP/1.1 status line.
pub fn write_status_line(out: &mut Vec<u8>, status: StatusCode) {
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status.as_str().as_bytes());
    out.push(b' ');
    out.extend_from_slice(status.canonical_reason().unwrap_or("Unknown").as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// Write one header line.
pub fn write_header(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.extend_from_slice(name);
    out.extend_from_slice(b": ");
    out.extend_from_slice(value);
    out.extend_from_slice(b"\r\n");
}

/// Write a status line and all `headers`, without the final blank line.
pub fn write_head_fields(out: &mut Vec<u8>, status: StatusCode, headers: &HeaderMap) {
    write_status_line(out, status);
    for (name, value) in headers {
        write_header(out, name.as_str().as_bytes(), value.as_bytes());
    }
}

/// Write a `Date` header for the current second. The formatted value is reused
/// within that second.
pub fn write_date(out: &mut Vec<u8>) {
    thread_local! {
        static CACHED: std::cell::RefCell<(u64, String)> =
            const { std::cell::RefCell::new((0, String::new())) };
    }
    let now = SystemTime::now();
    let second = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    CACHED.with_borrow_mut(|(cached_second, text)| {
        if *cached_second != second || text.is_empty() {
            *cached_second = second;
            *text = httpdate::fmt_http_date(now);
        }
        write_header(out, b"date", text.as_bytes());
    });
}

/// The HTML body of a generic error page.
pub fn error_page(status: StatusCode) -> String {
    let text = status_text(status);
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{text}</title></head>\
         <body><h1>{text}</h1></body></html>\n"
    )
}

/// Build a safe, generic error page. It never contains internal paths,
/// addresses, or stack traces (PRD §7).
pub fn error_response(status: StatusCode) -> Response<ResBody> {
    let mut resp = text_response(status, error_page(status));
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, http::HeaderValue::from_static("no-store"));
    resp
}

/// The answer to a client that used up its rate limit (RL-02).
pub fn rate_limited_response(retry_after: u64) -> Response<ResBody> {
    let mut resp = error_response(StatusCode::TOO_MANY_REQUESTS);
    resp.headers_mut()
        .insert(RETRY_AFTER, http::HeaderValue::from(retry_after));
    resp
}

/// A response with `text/plain; charset=utf-8` content.
pub fn text_response(status: StatusCode, body: impl Into<Bytes>) -> Response<ResBody> {
    let bytes = body.into();
    let mut resp = Response::new(body_full(bytes.clone()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(v) = http::HeaderValue::from_str(&bytes.len().to_string()) {
        resp.headers_mut().insert(CONTENT_LENGTH, v);
    }
    resp
}

/// A JSON response (used by monitoring endpoints).
pub fn json_response(status: StatusCode, value: &serde_json::Value) -> Response<ResBody> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(body_full(body.clone()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    if let Ok(v) = http::HeaderValue::from_str(&body.len().to_string()) {
        resp.headers_mut().insert(CONTENT_LENGTH, v);
    }
    resp
}

/// Make a response safe for a `HEAD` request: preserve `Content-Length` and
/// drop the body while keeping all other headers.
pub fn strip_body_for_head(resp: &mut Response<ResBody>) {
    let status = resp.status();
    let body_allowed = !(status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED);
    if body_allowed && !resp.headers().contains_key(CONTENT_LENGTH) {
        if let Some(len) = resp.body().size_hint().exact() {
            if let Ok(v) = http::HeaderValue::from_str(&len.to_string()) {
                resp.headers_mut().insert(CONTENT_LENGTH, v);
            }
        }
    }
    *resp.body_mut() = body_empty();
}

// ---------------------------------------------------------------------------
// Path normalization
// ---------------------------------------------------------------------------

/// Why a request path was rejected during normalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// A percent escape was malformed or decoded bytes were not UTF-8.
    MalformedEncoding,
    /// A decoded path contained a NUL byte.
    NulByte,
    /// A `..` segment was present (traversal attempt).
    Traversal,
    /// The path did not start with `/`.
    NotAbsolute,
}

impl PathError {
    /// The status code NERO returns for this class of malformed target.
    pub fn status(self) -> StatusCode {
        match self {
            PathError::Traversal => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_REQUEST,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            PathError::MalformedEncoding => "malformed percent-encoding in request path",
            PathError::NulByte => "NUL byte in request path",
            PathError::Traversal => "path traversal is not allowed",
            PathError::NotAbsolute => "request path must be absolute",
        }
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a path exactly once.
pub fn percent_decode(input: &str) -> Result<Vec<u8>, PathError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = bytes.get(i + 1).copied().and_then(hex_val);
                let lo = bytes.get(i + 2).copied().and_then(hex_val);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h << 4) | l);
                        i += 3;
                    }
                    _ => return Err(PathError::MalformedEncoding),
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(out)
}

/// Normalize a request path once for routing, access rules, and file access.
///
/// The path is percent-decoded exactly once, NUL bytes and `..` segments are
/// rejected, `.` segments and repeated slashes are removed, and a trailing
/// slash is preserved. The result always starts with `/`.
pub fn normalize_path(raw: &str) -> Result<String, PathError> {
    if !raw.starts_with('/') {
        return Err(PathError::NotAbsolute);
    }
    let decoded = percent_decode(raw)?;
    if decoded.contains(&0) {
        return Err(PathError::NulByte);
    }
    let text = String::from_utf8(decoded).map_err(|_| PathError::MalformedEncoding)?;
    let trailing_slash = text.ends_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in text.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(PathError::Traversal),
            s => segments.push(s),
        }
    }
    let mut out = String::with_capacity(text.len());
    out.push('/');
    out.push_str(&segments.join("/"));
    if trailing_slash && !segments.is_empty() {
        out.push('/');
    }
    Ok(out)
}

/// Glob matching with `*` (any sequence, including `/`) and `?` (one char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // Iterative backtracking; no regex dependency.
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut marked = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            marked = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            marked += 1;
            ti = marked;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// True when the path contains a dot-prefixed segment that is not under
/// `/.well-known/`.
pub fn is_dotfile_path(path: &str) -> bool {
    if path == "/.well-known" || path.starts_with("/.well-known/") {
        return false;
    }
    path.split('/')
        .any(|seg| seg.starts_with('.') && seg.len() > 1)
}

/// Does the route-level access rule deny a client address?
pub fn ip_denied(ip: std::net::IpAddr, allow: &[ipnet::IpNet], deny: &[ipnet::IpNet]) -> bool {
    if deny.iter().any(|net| net.contains(&ip)) {
        return true;
    }
    if !allow.is_empty() && !allow.iter().any(|net| net.contains(&ip)) {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Headers
// ---------------------------------------------------------------------------

/// Headers that must never be changed by configuration (framing and
/// hop-by-hop). Compared case-insensitively.
pub fn is_blocked_config_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "upgrade"
            | "content-length"
            | "host"
    )
}

/// Remove hop-by-hop headers in both directions, including headers named in
/// `Connection` (Tech Design §5.3).
pub fn remove_hop_by_hop(headers: &mut HeaderMap) {
    let mut extra: Vec<HeaderName> = Vec::new();
    if let Some(conn) = headers.get(CONNECTION) {
        if let Ok(s) = conn.to_str() {
            for token in s.split(',') {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                if let Ok(name) = HeaderName::from_bytes(token.as_bytes()) {
                    extra.push(name);
                }
            }
        }
    }
    for name in [
        CONNECTION,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
    ] {
        headers.remove(name);
    }
    for name in extra {
        headers.remove(name);
    }
    // `Host` is end-to-end and must be preserved or rebuilt by the proxy.
    let _ = HOST;
}

// ---------------------------------------------------------------------------
// MIME types
// ---------------------------------------------------------------------------

/// Built-in MIME table. Config `http.mime_types` overrides/adds entries.
pub fn builtin_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json",
        "map" => "application/json",
        "txt" | "text" | "log" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    })
}

/// Determine the content type for a file path using config overrides first.
///
/// Returns a borrowed/static string whenever possible so the hot path does not
/// allocate for every request.
pub fn mime_for_path<'a>(path: &str, overrides: &'a HashMap<String, String>) -> Cow<'a, str> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let Some((_, ext)) = file_name.rsplit_once('.') else {
        return Cow::Borrowed("application/octet-stream");
    };
    if ext.is_empty() {
        return Cow::Borrowed("application/octet-stream");
    }
    if ext.bytes().any(|b| b.is_ascii_uppercase()) {
        let lower = ext.to_ascii_lowercase();
        if let Some(t) = overrides.get(&lower) {
            return Cow::Borrowed(t.as_str());
        }
        return Cow::Borrowed(builtin_mime(&lower).unwrap_or("application/octet-stream"));
    }
    if let Some(t) = overrides.get(ext) {
        return Cow::Borrowed(t.as_str());
    }
    Cow::Borrowed(builtin_mime(ext).unwrap_or("application/octet-stream"))
}

// ---------------------------------------------------------------------------
// Conditional requests, ETags, ranges
// ---------------------------------------------------------------------------

/// Build a strong ETag from modification time and file size.
pub fn make_etag(modified: SystemTime, len: u64) -> String {
    let (secs, nanos) = match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs(), d.subsec_nanos()),
        Err(_) => (0, 0),
    };
    format!("\"{:x}-{:x}-{:x}\"", secs, nanos, len)
}

fn opaque_tag(tag: &str) -> &str {
    let t = tag.trim();
    let t = t.strip_prefix("W/").unwrap_or(t);
    t.trim()
}

/// Compare a candidate entity tag (weak comparison, as used by
/// `If-None-Match`) against a list header value. `*` matches anything.
pub fn etag_list_matches(header: &str, etag: &str) -> bool {
    let header = header.trim();
    if header == "*" {
        return true;
    }
    header
        .split(',')
        .any(|cand| opaque_tag(cand) == opaque_tag(etag))
}

/// True when `If-None-Match` (if present) matches the current ETag.
pub fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> Option<bool> {
    let value = headers.get(IF_NONE_MATCH)?.to_str().ok()?;
    Some(etag_list_matches(value, etag))
}

/// True when the resource has not been modified since `If-Modified-Since`.
pub fn not_modified_since(headers: &HeaderMap, modified: SystemTime) -> Option<bool> {
    let value = headers.get(IF_MODIFIED_SINCE)?.to_str().ok()?;
    let since = httpdate::parse_http_date(value.trim()).ok()?;
    // Truncate mtime to whole seconds for comparison (HTTP dates have 1s resolution).
    let mtime = modified
        .duration_since(UNIX_EPOCH)
        .map(|d| UNIX_EPOCH + std::time::Duration::from_secs(d.as_secs()))
        .unwrap_or(UNIX_EPOCH);
    Some(mtime <= since)
}

/// Result of parsing a `Range` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeSpec {
    /// No usable single range (absent, unsupported unit, or multiple ranges):
    /// serve the full representation.
    None,
    /// The range cannot be satisfied; reply `416`.
    Unsatisfiable,
    /// Inclusive byte range `(start, end)`.
    Single(u64, u64),
}

/// Parse a single byte range against a representation of `len` bytes.
/// Multiple ranges are reported as [`RangeSpec::None`] (full file) until
/// multi-range responses are implemented (PRD ST-12, P2).
pub fn parse_range(value: &str, len: u64) -> RangeSpec {
    let value = value.trim();
    let Some(spec) = value.strip_prefix("bytes=") else {
        return RangeSpec::None;
    };
    if spec.contains(',') {
        return RangeSpec::None;
    }
    let Some((start_s, end_s)) = spec.trim().split_once('-') else {
        return RangeSpec::None;
    };
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        // Suffix range: -N
        let Ok(suffix) = end_s.parse::<u64>() else {
            return RangeSpec::None;
        };
        if suffix == 0 || len == 0 {
            return RangeSpec::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return RangeSpec::Single(start, len - 1);
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return RangeSpec::None;
    };
    let (end, explicit_end) = if end_s.is_empty() {
        (len.saturating_sub(1), false)
    } else {
        match end_s.parse::<u64>() {
            Ok(e) => (e, true),
            Err(_) => return RangeSpec::None,
        }
    };
    if start >= len || len == 0 {
        return RangeSpec::Unsatisfiable;
    }
    if explicit_end && start > end {
        return RangeSpec::None;
    }
    RangeSpec::Single(start, end.min(len - 1))
}

/// Does `If-Range` allow the range to be applied? Strong ETag comparison for
/// ETag values; date comparison for HTTP dates.
pub fn if_range_allows(headers: &HeaderMap, etag: &str, modified: SystemTime) -> bool {
    let Some(value) = headers.get(IF_RANGE) else {
        return true;
    };
    let Ok(text) = value.to_str() else {
        return false;
    };
    let text = text.trim();
    if text.starts_with('"') {
        text == etag
    } else if text.starts_with("W/") {
        false
    } else if let Ok(date) = httpdate::parse_http_date(text) {
        let mtime = modified
            .duration_since(UNIX_EPOCH)
            .map(|d| UNIX_EPOCH + std::time::Duration::from_secs(d.as_secs()))
            .unwrap_or(UNIX_EPOCH);
        mtime <= date
    } else {
        false
    }
}

/// Format a `Content-Range` header value for a single range.
pub fn content_range(start: u64, end: u64, len: u64) -> String {
    format!("bytes {}-{}/{}", start, end, len)
}

/// 416 response with `Content-Range: bytes */len`.
pub fn range_not_satisfiable(len: u64) -> Response<ResBody> {
    let mut resp = error_response(StatusCode::RANGE_NOT_SATISFIABLE);
    if let Ok(v) = http::HeaderValue::from_str(&format!("bytes */{}", len)) {
        resp.headers_mut().insert(CONTENT_RANGE, v);
    }
    resp
}

/// Default `Server` header value.
pub fn server_header_value() -> http::HeaderValue {
    static SERVER_VALUE: std::sync::OnceLock<http::HeaderValue> = std::sync::OnceLock::new();
    SERVER_VALUE
        .get_or_init(|| {
            http::HeaderValue::from_str(&format!("nero/{}", crate::model::VERSION))
                .unwrap_or_else(|_| http::HeaderValue::from_static("nero"))
        })
        .clone()
}

/// Remove or replace the `Server` header according to `http.server_header`.
pub fn apply_server_header(headers: &mut HeaderMap, enabled: bool) {
    if enabled {
        headers.insert(SERVER, server_header_value());
    } else {
        headers.remove(SERVER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(normalize_path("/a/b").unwrap(), "/a/b");
        assert_eq!(normalize_path("/a//b/").unwrap(), "/a/b/");
        assert_eq!(normalize_path("/a/./b").unwrap(), "/a/b");
        assert_eq!(normalize_path("/a%20b").unwrap(), "/a b");
        assert_eq!(
            normalize_path("/%2e%2e/x").unwrap_err(),
            PathError::Traversal
        );
        assert_eq!(normalize_path("/a/../b").unwrap_err(), PathError::Traversal);
        assert_eq!(normalize_path("/a%00b").unwrap_err(), PathError::NulByte);
        assert_eq!(
            normalize_path("/a%zz").unwrap_err(),
            PathError::MalformedEncoding
        );
        // Double-encoded dots decode once to literal text, not traversal.
        assert_eq!(normalize_path("/%252e%252e/x").unwrap(), "/%2e%2e/x");
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.env", ".env"));
        assert!(glob_match("*.env", "prod.env"));
        assert!(!glob_match("*.env", "prod.env.bak"));
        assert!(glob_match("/private/*", "/private/a/b"));
        assert!(glob_match("a?c", "abc"));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), RangeSpec::Single(0, 99));
        assert_eq!(parse_range("bytes=0-", 1000), RangeSpec::Single(0, 999));
        assert_eq!(parse_range("bytes=-100", 1000), RangeSpec::Single(900, 999));
        assert_eq!(
            parse_range("bytes=990-1200", 1000),
            RangeSpec::Single(990, 999)
        );
        assert_eq!(parse_range("bytes=1000-", 1000), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1,3-4", 1000), RangeSpec::None);
        assert_eq!(parse_range("items=0-1", 1000), RangeSpec::None);
    }

    #[test]
    fn dotfiles() {
        assert!(is_dotfile_path("/.env"));
        assert!(is_dotfile_path("/a/.git/config"));
        assert!(!is_dotfile_path("/.well-known/acme-challenge/x"));
        assert!(!is_dotfile_path("/index.html"));
    }

    #[test]
    fn etag_matching() {
        assert!(etag_list_matches("\"abc\"", "\"abc\""));
        assert!(etag_list_matches("W/\"abc\", \"def\"", "\"abc\""));
        assert!(etag_list_matches("*", "\"abc\""));
        assert!(!etag_list_matches("\"def\"", "\"abc\""));
    }

    #[test]
    fn normalize_path_never_produces_unsafe_paths() {
        let alphabet = b"/.%aAbBcC0123456789\0?&#";
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..5000 {
            let len = (next() % 24) as usize;
            let mut input = String::from("/");
            for _ in 0..len {
                let byte = alphabet[(next() as usize) % alphabet.len()];
                input.push(byte as char);
            }
            if let Ok(path) = normalize_path(&input) {
                assert!(path.starts_with('/'));
                assert!(!path.contains('\0'));
                assert!(
                    path.split('/').all(|seg| seg != ".." && seg != "."),
                    "unsafe normalized path {path:?} from {input:?}"
                );
            }
        }
    }

    #[test]
    fn blocked_headers() {
        assert!(is_blocked_config_header("Transfer-Encoding"));
        assert!(is_blocked_config_header("content-length"));
        assert!(!is_blocked_config_header("cache-control"));
    }
}
