//! Static file serving: bounded-buffer streaming, conditional requests,
//! single byte ranges, directory indexes, and SPA fallback.
//!
//! [`handle_static`] implements PRD §5.4 and Technical Design §5.2. It does
//! not apply configured response headers or the `Server` header; the server
//! core adds those after the handler returns.

use std::collections::HashMap;
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{
    ACCEPT, ACCEPT_RANGES, ALLOW, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    LAST_MODIFIED, LOCATION, RANGE,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncSeekExt, ReadBuf};

use crate::compress::FullHeaders;
use crate::http_util::{
    body_empty, body_full, box_body, content_range, error_response, glob_match,
    if_none_match_matches, if_range_allows, is_dotfile_path, make_etag, mime_for_path,
    not_modified_since, parse_range, range_not_satisfiable, strip_body_for_head, RangeSpec,
    ResBody,
};
use crate::model::{Config, RequestMeta, RouteAction, RouteConfig};

/// Largest chunk read from a file per body frame.
const CHUNK_SIZE: usize = 64 * 1024;

/// Entry point for `RouteAction::Static`.
pub async fn handle_static(
    meta: &RequestMeta,
    req_headers: &HeaderMap,
    route: &RouteConfig,
    config: &Config,
) -> Response<ResBody> {
    let is_head = meta.method == Method::HEAD;

    // 1. Only GET and HEAD. The request body is never read.
    if meta.method != Method::GET && !is_head {
        let mut resp = error_response(StatusCode::METHOD_NOT_ALLOWED);
        resp.headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return resp;
    }

    let RouteAction::Static { root } = &route.action else {
        // The core only calls this handler for static routes; stay safe anyway.
        return error_for(StatusCode::INTERNAL_SERVER_ERROR, is_head);
    };
    match locate(&meta.path, route).await {
        Located::File {
            canonical,
            mime_name,
            ..
        } => serve_file(meta, req_headers, config, &canonical, &mime_name).await,
        Located::NeedsSlash => redirect_to_directory(meta),
        Located::Missing => {
            fallback_or_not_found(meta, req_headers, route, config, root, is_head).await
        }
        Located::OtherRoute => error_for(StatusCode::NOT_FOUND, is_head),
        Located::Denied => error_for(StatusCode::FORBIDDEN, is_head),
        Located::Error => error_for(StatusCode::INTERNAL_SERVER_ERROR, is_head),
    }
}

/// What a request path refers to on a static route.
pub(crate) enum Located {
    File {
        /// The path below the root as requested, before symlinks are resolved.
        candidate: PathBuf,
        canonical: PathBuf,
        /// Name that selects the MIME type.
        mime_name: String,
    },
    /// A directory requested without its trailing slash.
    NeedsSlash,
    /// Nothing to serve; the SPA fallback may apply.
    Missing,
    Denied,
    /// The path does not belong to this route.
    OtherRoute,
    Error,
}

/// Apply every access rule of a static route and find the file for a
/// normalized request path.
pub(crate) async fn locate(path: &str, route: &RouteConfig) -> Located {
    let RouteAction::Static { root } = &route.action else {
        return Located::Error;
    };
    // Defensive: never slice a path that the core did not select this route for.
    if !route.matches_path(path) {
        return Located::OtherRoute;
    }
    // 2. Denied path patterns apply to the original request path.
    if path_denied(path, &route.deny_paths) {
        return Located::Denied;
    }
    // 3. Dotfiles are denied by default (`/.well-known/` is exempt).
    if !route.allow_dotfiles && is_dotfile_path(path) {
        return Located::Denied;
    }
    // 4. Resolve the request path beneath the document root.
    let relative = route.relative_path(path);
    let Some(candidate) = join_under(root, relative) else {
        return Located::Denied;
    };
    let directory = match resolve_under_root(&candidate, root).await {
        Resolution::File(canonical) => {
            return Located::File {
                candidate,
                canonical,
                mime_name: relative.to_string(),
            }
        }
        Resolution::Directory(directory) => directory,
        Resolution::Missing => return Located::Missing,
        Resolution::Denied => return Located::Denied,
        Resolution::Error => return Located::Error,
    };
    // 5. Directories always redirect to their trailing-slash form.
    if !path.ends_with('/') {
        return Located::NeedsSlash;
    }
    for index_name in &route.index {
        if !route.allow_dotfiles && is_dotfile_name(index_name) {
            continue;
        }
        let Some(candidate) = join_under(&directory, index_name) else {
            continue;
        };
        match resolve_under_root(&candidate, root).await {
            Resolution::File(canonical) => {
                return Located::File {
                    candidate,
                    canonical,
                    mime_name: index_name.clone(),
                }
            }
            Resolution::Denied => return Located::Denied,
            Resolution::Error => return Located::Error,
            Resolution::Directory(_) | Resolution::Missing => continue,
        }
    }
    Located::Missing
}

/// Validators and representation headers of one file version.
pub(crate) struct Described {
    pub(crate) etag: String,
    pub(crate) modified: SystemTime,
    last_modified: String,
    content_type: HeaderValue,
    len: u64,
}

pub(crate) fn describe(
    metadata: &std::fs::Metadata,
    mime_name: &str,
    config: &Config,
) -> Described {
    let modified = file_modified(metadata);
    Described::new(metadata.len(), modified, mime_name, config)
}

impl Described {
    fn new(len: u64, modified: SystemTime, mime_name: &str, config: &Config) -> Self {
        let content_type = mime_for_path(mime_name, &config.http.mime_types);
        Described {
            etag: make_etag(modified, len),
            modified,
            last_modified: httpdate::fmt_http_date(modified),
            content_type: HeaderValue::from_str(&content_type)
                .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            len,
        }
    }

    /// Headers for a full (`200`) or `304` response.
    pub(crate) fn headers(&self, status: StatusCode) -> HeaderMap {
        let mut headers = HeaderMap::with_capacity(8);
        if status != StatusCode::NOT_MODIFIED {
            headers.insert(CONTENT_TYPE, self.content_type.clone());
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            headers.insert(CONTENT_LENGTH, HeaderValue::from(self.len));
        }
        insert_str(&mut headers, ETAG, &self.etag);
        insert_str(&mut headers, LAST_MODIFIED, &self.last_modified);
        headers
    }
}

// ---------------------------------------------------------------------------
// Path resolution
// ---------------------------------------------------------------------------

/// A resolved path kept briefly so repeat requests skip the canonicalize/stat
/// round-trips (each of which is a blocking-pool hop). File metadata is never
/// cached: it always comes from the file being served.
#[derive(Clone)]
struct CachedFile {
    canonical: PathBuf,
    checked: Instant,
}

/// The subset of file metadata the static handler needs.
#[derive(Clone, Copy)]
struct FileMetadata {
    len: u64,
    modified: SystemTime,
}

/// Per-process cache of resolved static files. Entries live for
/// [`CACHE_TTL`] and the map is bounded to [`CACHE_CAPACITY`] entries, so
/// neither memory nor staleness grows without bound.
static FILE_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedFile>>> = OnceLock::new();

const CACHE_TTL: Duration = Duration::from_secs(1);
const CACHE_CAPACITY: usize = 4096;

fn file_cache() -> &'static Mutex<HashMap<PathBuf, CachedFile>> {
    FILE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_lookup(candidate: &Path) -> Option<CachedFile> {
    let mut cache = file_cache().lock().ok()?;
    match cache.get(candidate) {
        Some(entry) if entry.checked.elapsed() < CACHE_TTL => Some(entry.clone()),
        Some(_) => {
            cache.remove(candidate);
            None
        }
        None => None,
    }
}

fn cache_store(candidate: &Path, entry: CachedFile) {
    if let Ok(mut cache) = file_cache().lock() {
        if cache.len() >= CACHE_CAPACITY {
            cache.clear();
        }
        cache.insert(candidate.to_path_buf(), entry);
    }
}

/// Outcome of resolving a candidate path beneath the document root.
enum Resolution {
    /// A regular file inside the root.
    File(PathBuf),
    /// A directory inside the root.
    Directory(PathBuf),
    /// The path does not exist (or is not a regular file/directory).
    Missing,
    /// The path exists but is forbidden (permission denied or symlink escape).
    Denied,
    /// An unexpected I/O error.
    Error,
}

/// Build a filesystem path beneath `root` from a normalized, slash-separated
/// relative path. Only normal components are accepted.
fn join_under(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains('\0') {
            return None;
        }
        path.push(segment);
    }
    Some(path)
}

/// Map an I/O error kind to the status code NERO reports.
fn status_for_io_error(err: &io::Error) -> StatusCode {
    match err.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => StatusCode::NOT_FOUND,
        io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn resolution_for_error(err: &io::Error) -> Resolution {
    match status_for_io_error(err) {
        StatusCode::NOT_FOUND => Resolution::Missing,
        StatusCode::FORBIDDEN => Resolution::Denied,
        _ => Resolution::Error,
    }
}

/// Canonicalize `candidate`, verify it stays beneath `root`, and classify it.
///
/// Regular files are cached for [`CACHE_TTL`] to keep the hot path to one
/// blocking-pool hop (the actual file open). The cache is shared by all routes,
/// whose roots may overlap, so containment is checked against this route's
/// `root` on every lookup.
async fn resolve_under_root(candidate: &Path, root: &Path) -> Resolution {
    if let Some(entry) = cache_lookup(candidate) {
        if !entry.canonical.starts_with(root) {
            return Resolution::Denied;
        }
        return Resolution::File(entry.canonical);
    }
    let canonical = match tokio::fs::canonicalize(candidate).await {
        Ok(path) => path,
        Err(err) => return resolution_for_error(&err),
    };
    // `Path::starts_with` compares whole components, so `/root2` is not
    // treated as being inside `/root`.
    if !canonical.starts_with(root) {
        return Resolution::Denied;
    }
    match tokio::fs::metadata(&canonical).await {
        Ok(metadata) if metadata.is_dir() => Resolution::Directory(canonical),
        Ok(metadata) if metadata.is_file() => {
            cache_store(
                candidate,
                CachedFile {
                    canonical: canonical.clone(),
                    checked: Instant::now(),
                },
            );
            Resolution::File(canonical)
        }
        Ok(_) => Resolution::Missing,
        Err(err) => resolution_for_error(&err),
    }
}

// ---------------------------------------------------------------------------
// Deny patterns and dotfiles
// ---------------------------------------------------------------------------

/// True when a `deny_paths` pattern matches the request path. Patterns with a
/// `/` match the full normalized path; patterns without one match any path
/// segment (i.e. a file name).
fn path_denied(path: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        if pattern.contains('/') {
            glob_match(pattern, path)
        } else {
            path.split('/').any(|segment| glob_match(pattern, segment))
        }
    })
}

/// True when any segment of an index name looks like a dotfile.
fn is_dotfile_name(name: &str) -> bool {
    name.split('/')
        .any(|segment| segment.starts_with('.') && segment.len() > 1)
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

/// Complete a response, preserving headers but dropping the body for `HEAD`.
fn finish_for_head(mut resp: Response<ResBody>, is_head: bool) -> Response<ResBody> {
    if is_head {
        strip_body_for_head(&mut resp);
    }
    resp
}

/// A generic, safe error response for the given status.
fn error_for(status: StatusCode, is_head: bool) -> Response<ResBody> {
    finish_for_head(error_response(status), is_head)
}

/// Insert a header value, returning whether it was valid.
fn insert_str(headers: &mut HeaderMap, name: HeaderName, value: &str) -> bool {
    match HeaderValue::from_str(value) {
        Ok(value) => {
            headers.insert(name, value);
            true
        }
        Err(_) => false,
    }
}

/// 301 redirect from `/dir` to `/dir/`, preserving the query string.
fn redirect_to_directory(meta: &RequestMeta) -> Response<ResBody> {
    // Browsers read a leading `//` as the start of a host name.
    let mut location = format!("/{}", meta.raw_path.trim_start_matches('/'));
    if !location.ends_with('/') {
        location.push('/');
    }
    if let Some(query) = &meta.query {
        if !query.is_empty() {
            location.push('?');
            location.push_str(query);
        }
    }
    let mut resp = Response::new(body_empty());
    *resp.status_mut() = StatusCode::MOVED_PERMANENTLY;
    let value =
        HeaderValue::from_str(&location).or_else(|_| HeaderValue::from_bytes(location.as_bytes()));
    if let Ok(value) = value {
        resp.headers_mut().insert(LOCATION, value);
    }
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    resp
}

/// True when the request's `Accept` header mentions `text/html`.
fn accepts_html(req_headers: &HeaderMap) -> bool {
    req_headers.get_all(ACCEPT).iter().any(|value| {
        value
            .to_str()
            .map(|text| text.to_ascii_lowercase().contains("text/html"))
            .unwrap_or(false)
    })
}

/// Serve the configured SPA fallback when the request accepts HTML, otherwise
/// return 404.
async fn fallback_or_not_found(
    meta: &RequestMeta,
    req_headers: &HeaderMap,
    route: &RouteConfig,
    config: &Config,
    root: &Path,
    is_head: bool,
) -> Response<ResBody> {
    if !accepts_html(req_headers) {
        return error_for(StatusCode::NOT_FOUND, is_head);
    }
    let Some(fallback) = route.fallback.as_deref() else {
        return error_for(StatusCode::NOT_FOUND, is_head);
    };
    let normalized = if fallback.starts_with('/') {
        fallback.to_string()
    } else {
        format!("/{fallback}")
    };
    // Internal files that would themselves be denied are treated as absent.
    if !route.allow_dotfiles && is_dotfile_path(&normalized) {
        return error_for(StatusCode::NOT_FOUND, is_head);
    }
    if path_denied(&normalized, &route.deny_paths) {
        return error_for(StatusCode::NOT_FOUND, is_head);
    }
    let Some(candidate) = join_under(root, &normalized) else {
        return error_for(StatusCode::NOT_FOUND, is_head);
    };
    match resolve_under_root(&candidate, root).await {
        Resolution::File(canonical) => {
            serve_file(meta, req_headers, config, &canonical, &normalized).await
        }
        Resolution::Denied => error_for(StatusCode::FORBIDDEN, is_head),
        Resolution::Error => error_for(StatusCode::INTERNAL_SERVER_ERROR, is_head),
        Resolution::Missing | Resolution::Directory(_) => error_for(StatusCode::NOT_FOUND, is_head),
    }
}

/// Metadata modification time, clamped to a range that HTTP dates can encode.
///
/// `httpdate::fmt_http_date` panics for times before the Unix epoch or at or
/// after year 10000, so those (and any metadata error) fall back to the epoch.
fn file_modified(metadata: &std::fs::Metadata) -> SystemTime {
    const MAX_HTTP_DATE_SECS: u64 = 253_402_300_800;
    match metadata.modified() {
        Ok(time) => match time.duration_since(UNIX_EPOCH) {
            Ok(elapsed) if elapsed.as_secs() < MAX_HTTP_DATE_SECS => time,
            _ => UNIX_EPOCH,
        },
        Err(_) => UNIX_EPOCH,
    }
}

/// Contents of a file about to be served.
enum Opened {
    /// `HEAD`: no body is needed.
    MetadataOnly,
    /// A small file, read together with its metadata in one blocking call.
    Memory(Bytes),
    Stream(File),
}

/// Open a resolved file and read the metadata of that same open file, so the
/// validators and length always describe the bytes that are sent even when the
/// path is replaced concurrently. `HEAD` only needs the metadata. Returns
/// `None` when the path is no longer a regular file.
async fn open_file(path: &Path, is_head: bool) -> io::Result<Option<(Opened, FileMetadata)>> {
    let path = path.to_path_buf();
    let opened = tokio::task::spawn_blocking(move || {
        if is_head {
            return Ok::<_, io::Error>((Opened::MetadataOnly, std::fs::metadata(&path)?));
        }
        let mut file = std::fs::File::open(&path)?;
        let metadata = file.metadata()?;
        if metadata.is_file() && metadata.len() <= CHUNK_SIZE as u64 {
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            io::Read::read_to_end(&mut io::Read::take(&mut file, metadata.len()), &mut bytes)?;
            if bytes.len() as u64 != metadata.len() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            return Ok((Opened::Memory(bytes.into()), metadata));
        }
        Ok((Opened::Stream(File::from_std(file)), metadata))
    })
    .await
    .map_err(io::Error::other)??;
    let (content, metadata) = opened;
    if !metadata.is_file() {
        return Ok(None);
    }
    let described = FileMetadata {
        len: metadata.len(),
        modified: file_modified(&metadata),
    };
    Ok(Some((content, described)))
}

/// Serve a resolved regular file: conditionals, single range, and streaming.
async fn serve_file(
    meta: &RequestMeta,
    req_headers: &HeaderMap,
    config: &Config,
    canonical: &Path,
    mime_name: &str,
) -> Response<ResBody> {
    let is_head = meta.method == Method::HEAD;
    let (content, FileMetadata { len, modified }) = match open_file(canonical, is_head).await {
        Ok(Some(opened)) => opened,
        Ok(None) => return error_for(StatusCode::NOT_FOUND, is_head),
        Err(err) => return error_for(status_for_io_error(&err), is_head),
    };
    let described = Described::new(len, modified, mime_name, config);
    let etag = described.etag.as_str();

    // 8. If-None-Match takes precedence over If-Modified-Since. Conditionals
    // are evaluated before ranges, so a matching validator wins with 304.
    let not_modified = if req_headers.contains_key(IF_NONE_MATCH) {
        // A present (even unparseable) If-None-Match suppresses If-Modified-Since.
        if_none_match_matches(req_headers, etag) == Some(true)
    } else {
        not_modified_since(req_headers, modified).unwrap_or(false)
    };
    if not_modified {
        let mut resp = Response::new(body_empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        *resp.headers_mut() = described.headers(StatusCode::NOT_MODIFIED);
        if config.compression.is_some() {
            let full = FullHeaders(described.headers(StatusCode::OK));
            resp.extensions_mut().insert(full);
        }
        return resp;
    }

    // 9. Ranges.
    let mut range: Option<(u64, u64)> = None;
    if let Some(value) = req_headers.get(RANGE).and_then(|value| value.to_str().ok()) {
        match parse_range(value, len) {
            RangeSpec::None => {}
            RangeSpec::Unsatisfiable => {
                return finish_for_head(range_not_satisfiable(len), is_head);
            }
            RangeSpec::Single(start, end) => {
                if if_range_allows(req_headers, etag, modified) {
                    range = Some((start, end));
                }
            }
        }
    }

    let (status, start, body_len) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        None => (StatusCode::OK, 0, len),
    };

    // 7. Representation headers.
    let mut resp = Response::new(body_empty());
    *resp.status_mut() = status;
    {
        *resp.headers_mut() = described.headers(status);
        let headers = resp.headers_mut();
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body_len));
        if let Some((start, end)) = range {
            insert_str(headers, CONTENT_RANGE, &content_range(start, end, len));
        }
    }

    // 10. HEAD returns the same headers and status without a body.
    let mut file = match content {
        Opened::MetadataOnly => return resp,
        Opened::Memory(bytes) => {
            let end = start + body_len;
            *resp.body_mut() = body_full(bytes.slice(start as usize..end as usize));
            return resp;
        }
        Opened::Stream(file) => file,
    };

    // 11. Stream the file, seeking to the range start when needed.
    if start > 0 {
        if let Err(err) = file.seek(SeekFrom::Start(start)).await {
            return error_for(status_for_io_error(&err), false);
        }
    }
    *resp.body_mut() = box_body(FileBody::new(file, body_len));
    resp
}

// ---------------------------------------------------------------------------
// Streaming body
// ---------------------------------------------------------------------------

/// A response body that streams at most `CHUNK_SIZE` bytes per frame from an
/// open file, reusing a single read buffer.
struct FileBody {
    file: File,
    buffer: Vec<u8>,
    remaining: u64,
}

impl FileBody {
    fn new(file: File, len: u64) -> Self {
        FileBody {
            file,
            buffer: vec![0u8; CHUNK_SIZE],
            remaining: len,
        }
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        let to_read = this.remaining.min(CHUNK_SIZE as u64) as usize;
        let mut read_buf = ReadBuf::new(&mut this.buffer[..to_read]);
        match Pin::new(&mut this.file).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled().len();
                if filled == 0 {
                    // The file shrank after its metadata was read.
                    this.remaining = 0;
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "static file ended before the expected length",
                    ))));
                }
                this.remaining -= filled as u64;
                let chunk = Bytes::copy_from_slice(&this.buffer[..filled]);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Err(err)) => {
                this.remaining = 0;
                Poll::Ready(Some(Err(err)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{Duration, SystemTime};

    use http::header::{IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE};
    use http_body_util::BodyExt;
    use tempfile::TempDir;

    use super::*;
    use crate::model::{
        AdminConfig, HeaderOps, HttpConfig, Limits, LogFormat, LogLevel, LoggingConfig,
        RuntimeConfig, Scheme, Timeouts, UnknownHost, WorkerThreads,
    };

    fn test_config() -> Config {
        Config {
            compression: None,
            runtime: RuntimeConfig {
                worker_threads: WorkerThreads::Auto,
                shutdown_timeout: Duration::from_secs(5),
            },
            http: HttpConfig {
                unknown_host: UnknownHost::Default,
                trusted_proxies: Vec::new(),
                server_header: true,
                mime_types: HashMap::new(),
            },
            limits: Limits {
                max_connections: 100,
                max_header_bytes: 8192,
                max_headers: 100,
                max_body_size: 1_048_576,
            },
            timeouts: Timeouts {
                header_read: Duration::from_secs(5),
                body_read: Duration::from_secs(5),
                write: Duration::from_secs(5),
                keep_alive_idle: Duration::from_secs(30),
                tls_handshake: Duration::from_secs(5),
            },
            logging: LoggingConfig {
                level: LogLevel::Info,
                format: LogFormat::Text,
                access_log: true,
            },
            admin: AdminConfig {
                enabled: false,
                listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            },
            upstreams: HashMap::new(),
            servers: Vec::new(),
        }
    }

    fn test_route(root: &Path) -> RouteConfig {
        RouteConfig {
            path_prefix: "/".to_string(),
            action: RouteAction::Static {
                root: root.to_path_buf(),
            },
            index: vec!["index.html".to_string()],
            fallback: None,
            allow_dotfiles: false,
            deny_paths: Vec::new(),
            allow_ips: Vec::new(),
            deny_ips: Vec::new(),
            max_body_size: 1_048_576,
            body_read_timeout: Duration::from_secs(5),
            rate_limit: None,
            response_timeout: None,
            headers: HeaderOps::default(),
        }
    }

    fn test_meta(method: Method, path: &str) -> RequestMeta {
        RequestMeta {
            method,
            path: path.to_string(),
            raw_path: path.to_string(),
            query: None,
            client_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            scheme: Scheme::Http,
            host: Some("localhost".to_string()),
            server_index: 0,
            request_id: 1,
        }
    }

    fn header(name: HeaderName, value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn root_of(dir: &TempDir) -> PathBuf {
        std::fs::canonicalize(dir.path()).unwrap()
    }

    fn write_file(root: &Path, relative: &str, content: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    async fn body_bytes(resp: Response<ResBody>) -> Bytes {
        resp.into_body().collect().await.unwrap().to_bytes()
    }

    #[tokio::test]
    async fn post_put_delete_patch_get_405_with_allow() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        let route = test_route(&root);
        let config = test_config();

        for method in [
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
            Method::OPTIONS,
        ] {
            let resp = handle_static(
                &test_meta(method.clone(), "/anything.txt"),
                &HeaderMap::new(),
                &route,
                &config,
            )
            .await;
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method}");
            assert_eq!(resp.headers().get(ALLOW).unwrap(), "GET, HEAD");
            let body = body_bytes(resp).await;
            assert!(!body.is_empty());
        }
    }

    #[tokio::test]
    async fn serves_file_with_content_type_etag_last_modified_length_and_body() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "hello.txt", b"hello world");
        let route = test_route(&root);
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "11");
        assert_eq!(resp.headers().get(ACCEPT_RANGES).unwrap(), "bytes");

        let etag = resp
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let metadata = std::fs::metadata(root.join("hello.txt")).unwrap();
        let modified = metadata.modified().unwrap();
        assert_eq!(etag, make_etag(modified, 11));
        assert!(etag.starts_with('"') && etag.ends_with('"'));
        let last_modified = httpdate::fmt_http_date(modified);
        assert_eq!(
            resp.headers().get(LAST_MODIFIED).unwrap(),
            last_modified.as_str()
        );

        let body = body_bytes(resp).await;
        assert_eq!(&body[..], b"hello world");
    }

    #[tokio::test]
    async fn head_returns_headers_but_empty_body() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "hello.txt", b"hello world");
        let route = test_route(&root);
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::HEAD, "/hello.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "11");
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert!(resp.headers().get(ETAG).is_some());
        assert!(resp.headers().get(LAST_MODIFIED).is_some());
        assert!(body_bytes(resp).await.is_empty());
    }

    #[tokio::test]
    async fn directory_redirect_index_and_missing_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "dir/index.html", b"<h1>dir</h1>");
        std::fs::create_dir_all(root.join("empty")).unwrap();
        let route = test_route(&root);
        let config = test_config();

        // /dir -> 301 /dir/
        let resp = handle_static(
            &test_meta(Method::GET, "/dir"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(resp.headers().get(LOCATION).unwrap(), "/dir/");
        assert!(body_bytes(resp).await.is_empty());

        // Redirect preserves the query string.
        let mut meta = test_meta(Method::GET, "/dir");
        meta.raw_path = "/dir".to_string();
        meta.query = Some("a=1&b=2".to_string());
        let resp = handle_static(&meta, &HeaderMap::new(), &route, &config).await;
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(resp.headers().get(LOCATION).unwrap(), "/dir/?a=1&b=2");

        // /dir/ serves the index with the index file's content type.
        let resp = handle_static(
            &test_meta(Method::GET, "/dir/"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(&body_bytes(resp).await[..], b"<h1>dir</h1>");

        // A directory without an index has no listing.
        let resp = handle_static(
            &test_meta(Method::GET, "/empty/"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_bytes(resp).await;
        assert!(!String::from_utf8_lossy(&body).contains("empty"));
    }

    #[tokio::test]
    async fn dotfiles_are_denied_unless_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, ".env", b"SECRET=1");
        write_file(&root, ".well-known/acme-challenge/token", b"ok");
        let config = test_config();
        let mut route = test_route(&root);

        let resp = handle_static(
            &test_meta(Method::GET, "/.env"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = body_bytes(resp).await;
        assert!(!String::from_utf8_lossy(&body).contains("SECRET"));

        let resp = handle_static(
            &test_meta(Method::HEAD, "/.env"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(body_bytes(resp).await.is_empty());

        // /.well-known/ is exempt from dotfile protection.
        let resp = handle_static(
            &test_meta(Method::GET, "/.well-known/acme-challenge/token"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"ok");

        route.allow_dotfiles = true;
        let resp = handle_static(
            &test_meta(Method::GET, "/.env"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"SECRET=1");
    }

    #[tokio::test]
    async fn deny_paths_block_matching_names_and_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "prod.env", b"SECRET=1");
        write_file(&root, "a/b/prod.env", b"SECRET=2");
        write_file(&root, "private/secret.txt", b"private");
        write_file(&root, "public.txt", b"public");
        let mut route = test_route(&root);
        route.deny_paths = vec!["*.env".to_string(), "/private/*".to_string()];
        let config = test_config();

        for path in [
            "/prod.env",
            "/a/b/prod.env",
            "/private/secret.txt",
            "/private/a/b",
        ] {
            let resp = handle_static(
                &test_meta(Method::GET, path),
                &HeaderMap::new(),
                &route,
                &config,
            )
            .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
        }

        let resp = handle_static(
            &test_meta(Method::GET, "/public.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"public");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_denied_but_internal_symlink_works() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_file = outside_dir.path().join("secret.txt");
        std::fs::write(&outside_file, b"outside").unwrap();

        write_file(&root, "real.txt", b"inside");
        symlink(&outside_file, root.join("escape.txt")).unwrap();
        symlink(root.join("real.txt"), root.join("alias.txt")).unwrap();
        symlink(outside_dir.path(), root.join("outdir")).unwrap();

        let route = test_route(&root);
        let config = test_config();

        for path in ["/escape.txt", "/outdir/secret.txt"] {
            let resp = handle_static(
                &test_meta(Method::GET, path),
                &HeaderMap::new(),
                &route,
                &config,
            )
            .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            let body = body_bytes(resp).await;
            assert!(!String::from_utf8_lossy(&body).contains("outside"));
        }

        let resp = handle_static(
            &test_meta(Method::GET, "/alias.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"inside");
    }

    #[tokio::test]
    async fn spa_fallback_only_for_html_and_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "index.html", b"<html>app</html>");
        write_file(&root, "app.js", b"console.log('app')");
        let config = test_config();
        let mut route = test_route(&root);
        route.fallback = Some("/index.html".to_string());

        let html = header(ACCEPT, "text/html");
        let resp = handle_static(
            &test_meta(Method::GET, "/dashboard"),
            &html,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(&body_bytes(resp).await[..], b"<html>app</html>");

        // Accept is matched case-insensitively and as part of a list.
        let upper = header(ACCEPT, "TEXT/HTML,application/xhtml+xml");
        let resp = handle_static(
            &test_meta(Method::GET, "/other-route"),
            &upper,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Non-HTML missing assets (scripts/images) stay 404.
        for (path, accept) in [("/missing.js", "*/*"), ("/missing.png", "image/*")] {
            let resp = handle_static(
                &test_meta(Method::GET, path),
                &header(ACCEPT, accept),
                &route,
                &config,
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }

        // A file that exists is served regardless of Accept.
        let resp = handle_static(&test_meta(Method::GET, "/app.js"), &html, &route, &config).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"console.log('app')");

        // HEAD fallback keeps headers and drops the body.
        let resp = handle_static(
            &test_meta(Method::HEAD, "/dashboard"),
            &html,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "16");
        assert!(body_bytes(resp).await.is_empty());

        // Without a configured fallback, HTML navigation is a 404.
        route.fallback = None;
        let resp = handle_static(
            &test_meta(Method::GET, "/dashboard"),
            &html,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // A missing fallback file is a 404.
        route.fallback = Some("/missing-index.html".to_string());
        let resp = handle_static(
            &test_meta(Method::GET, "/dashboard"),
            &html,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Denied paths never fall back, even for HTML requests.
        route.fallback = Some("/index.html".to_string());
        route.deny_paths = vec!["*.env".to_string()];
        let resp = handle_static(
            &test_meta(Method::GET, "/secret.env"),
            &html,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn conditional_requests_respect_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "hello.txt", b"hello world");
        let route = test_route(&root);
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        let etag = resp
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(&body_bytes(resp).await[..], b"hello world");

        // Matching If-None-Match -> 304, no body, no Content-Length.
        let inm = header(IF_NONE_MATCH, &etag);
        let resp =
            handle_static(&test_meta(Method::GET, "/hello.txt"), &inm, &route, &config).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp.headers().get(ETAG).unwrap().to_str().unwrap(),
            etag.as_str()
        );
        assert!(resp.headers().get(LAST_MODIFIED).is_some());
        assert!(resp.headers().get(CONTENT_LENGTH).is_none());
        assert!(body_bytes(resp).await.is_empty());

        // Wildcard If-None-Match.
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(IF_NONE_MATCH, "*"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

        // Future If-Modified-Since -> 304.
        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(3_600));
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(IF_MODIFIED_SINCE, &future),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

        // If-None-Match mismatch overrides a future If-Modified-Since -> 200.
        let mut both = HeaderMap::new();
        both.insert(IF_NONE_MATCH, HeaderValue::from_static("\"not-the-etag\""));
        both.insert(IF_MODIFIED_SINCE, HeaderValue::from_str(&future).unwrap());
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &both,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"hello world");

        // HEAD with matching If-None-Match -> 304, empty, no Content-Length.
        let resp = handle_static(
            &test_meta(Method::HEAD, "/hello.txt"),
            &inm,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert!(resp.headers().get(CONTENT_LENGTH).is_none());
        assert!(body_bytes(resp).await.is_empty());
    }

    #[tokio::test]
    async fn conditional_wins_over_range() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "hello.txt", b"hello world");
        let route = test_route(&root);
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        let etag = resp
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let _ = body_bytes(resp).await;

        let mut headers = header(IF_NONE_MATCH, &etag);
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-3"));
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &headers,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert!(body_bytes(resp).await.is_empty());
    }

    #[tokio::test]
    async fn ranges_serve_partial_content_and_reject_unsatisfiable() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "hello.txt", b"hello world");
        let route = test_route(&root);
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        let etag = resp
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let _ = body_bytes(resp).await;

        // bytes=0-3 -> 206 with the first four bytes.
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(RANGE, "bytes=0-3"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(CONTENT_RANGE).unwrap(), "bytes 0-3/11");
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "4");
        assert_eq!(resp.headers().get(ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(&body_bytes(resp).await[..], b"hell");

        // Suffix range: last four bytes.
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(RANGE, "bytes=-4"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(CONTENT_RANGE).unwrap(), "bytes 7-10/11");
        assert_eq!(&body_bytes(resp).await[..], b"orld");

        // Open-ended range.
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(RANGE, "bytes=6-"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(CONTENT_RANGE).unwrap(), "bytes 6-10/11");
        assert_eq!(&body_bytes(resp).await[..], b"world");

        // Beyond the end -> 416 with `bytes */len`.
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(RANGE, "bytes=999-"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers().get(CONTENT_RANGE).unwrap(), "bytes */11");
        assert!(!body_bytes(resp).await.is_empty());

        // Multiple ranges are served as the full file.
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &header(RANGE, "bytes=0-1,3-4"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "11");
        assert!(resp.headers().get(CONTENT_RANGE).is_none());
        assert_eq!(&body_bytes(resp).await[..], b"hello world");

        // If-Range mismatch -> full 200.
        let mut mismatch = header(RANGE, "bytes=0-3");
        mismatch.insert(IF_RANGE, HeaderValue::from_static("\"not-the-etag\""));
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &mismatch,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "11");
        assert_eq!(&body_bytes(resp).await[..], b"hello world");

        // If-Range matching the current ETag -> 206.
        let mut matching = header(RANGE, "bytes=0-3");
        matching.insert(IF_RANGE, HeaderValue::from_str(&etag).unwrap());
        let resp = handle_static(
            &test_meta(Method::GET, "/hello.txt"),
            &matching,
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(&body_bytes(resp).await[..], b"hell");

        // HEAD with a range keeps the 206 headers but sends no body.
        let resp = handle_static(
            &test_meta(Method::HEAD, "/hello.txt"),
            &header(RANGE, "bytes=0-3"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "4");
        assert_eq!(resp.headers().get(CONTENT_RANGE).unwrap(), "bytes 0-3/11");
        assert!(body_bytes(resp).await.is_empty());

        // HEAD with an unsatisfiable range -> 416, no body.
        let resp = handle_static(
            &test_meta(Method::HEAD, "/hello.txt"),
            &header(RANGE, "bytes=999-"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers().get(CONTENT_RANGE).unwrap(), "bytes */11");
        assert!(body_bytes(resp).await.is_empty());
    }

    #[tokio::test]
    async fn large_files_stream_in_bounded_chunks_and_ranges_seek() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        let content: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        write_file(&root, "big.bin", &content);
        let route = test_route(&root);
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::GET, "/big.bin"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "200000");
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );

        let mut body = resp.into_body();
        let mut collected = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.unwrap();
            if let Ok(data) = frame.into_data() {
                assert!(!data.is_empty());
                assert!(data.len() <= CHUNK_SIZE);
                collected.extend_from_slice(&data);
            }
        }
        assert_eq!(collected, content);

        // A range starting past the first chunk seeks to the right offset.
        let resp = handle_static(
            &test_meta(Method::GET, "/big.bin"),
            &header(RANGE, "bytes=100000-100003"),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(CONTENT_RANGE).unwrap(),
            "bytes 100000-100003/200000"
        );
        assert_eq!(&body_bytes(resp).await[..], &content[100000..100004]);
    }

    #[tokio::test]
    async fn route_prefix_is_stripped_before_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "hello.txt", b"hi");
        let mut route = test_route(&root);
        route.path_prefix = "/static".to_string();
        let config = test_config();

        let resp = handle_static(
            &test_meta(Method::GET, "/static/hello.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(&body_bytes(resp).await[..], b"hi");

        let resp = handle_static(
            &test_meta(Method::GET, "/static/missing.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn mime_type_overrides_are_applied() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write_file(&root, "data.txt", b"hello");
        let route = test_route(&root);
        let mut config = test_config();
        config
            .http
            .mime_types
            .insert("txt".to_string(), "text/x-custom".to_string());

        let resp = handle_static(
            &test_meta(Method::GET, "/data.txt"),
            &HeaderMap::new(),
            &route,
            &config,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "text/x-custom");
        assert_eq!(&body_bytes(resp).await[..], b"hello");
    }
}
