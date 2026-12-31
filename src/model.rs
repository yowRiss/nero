//! Immutable runtime configuration snapshot shared by every NERO component.
//!
//! The parser/validator in [`crate::config`] produces a [`Config`] once at
//! startup. Request processing only ever reads this snapshot, never the TOML
//! file. All timeouts and limits are already parsed and validated here.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};
use ipnet::IpNet;

use crate::limit::RateLimiter;

/// Crate version reported by `nero version` and monitoring endpoints.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many worker threads the runtime uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerThreads {
    /// One worker thread per available core.
    Auto,
    /// An explicit worker thread count (>= 1).
    Fixed(usize),
}

impl WorkerThreads {
    /// Resolve to a concrete thread count.
    pub fn resolve(self) -> usize {
        match self {
            WorkerThreads::Auto => std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            WorkerThreads::Fixed(n) => n,
        }
    }
}

/// `[runtime]` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub worker_threads: WorkerThreads,
    pub shutdown_timeout: Duration,
}

/// What to do when a request's `Host` does not match any server block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownHost {
    /// Use the first server block on the listener.
    Default,
    /// Reject with `421 Misdirected Request`.
    Reject,
}

/// `[http]` options.
#[derive(Clone, Debug)]
pub struct HttpConfig {
    pub unknown_host: UnknownHost,
    /// CIDR ranges whose `X-Forwarded-For` is trusted.
    pub trusted_proxies: Vec<IpNet>,
    /// Whether to send the `Server` response header.
    pub server_header: bool,
    /// Extra extension -> MIME type mappings (keys are lowercase, no dot).
    pub mime_types: HashMap<String, String>,
}

/// `[compression]` options, when it is enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compression {
    /// Smaller responses are sent as they are.
    pub min_size: u64,
    /// 1 (fastest) to 9 (smallest).
    pub level: u32,
    /// Media types without parameters.
    pub types: Vec<String>,
}

/// `[limits]` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: usize,
    pub max_header_bytes: usize,
    pub max_headers: usize,
    pub max_body_size: u64,
}

/// `[timeouts]` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub header_read: Duration,
    pub body_read: Duration,
    pub write: Duration,
    pub keep_alive_idle: Duration,
    pub tls_handshake: Duration,
}

/// Log verbosity. Ordered from least to most verbose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Text,
}

/// `[logging]` options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoggingConfig {
    pub level: LogLevel,
    pub format: LogFormat,
    pub access_log: bool,
}

/// `[admin]` options.
#[derive(Clone, Debug)]
pub struct AdminConfig {
    pub enabled: bool,
    pub listen: SocketAddr,
}

/// One `[[upstreams]]` entry. In 0.1.0 every upstream has exactly one target.
#[derive(Clone, Debug)]
pub struct UpstreamConfig {
    pub name: String,
    pub target: SocketAddr,
    pub connect_timeout: Duration,
    pub response_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_retries: usize,
    pub max_idle_connections: usize,
}

/// Minimum TLS protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMinVersion {
    Tls12,
    Tls13,
}

/// `[servers.tls]` options.
#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub min_version: TlsMinVersion,
}

/// Headers to remove and set on responses, in that order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderOps {
    pub set: Vec<(HeaderName, HeaderValue)>,
    pub remove: Vec<HeaderName>,
}

impl HeaderOps {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.remove.is_empty()
    }

    /// Apply removals first, then set values. Later calls win over earlier ones.
    pub fn apply(&self, headers: &mut HeaderMap) {
        for name in &self.remove {
            headers.remove(name);
        }
        for (name, value) in &self.set {
            headers.insert(name.clone(), value.clone());
        }
    }
}

/// The action a route performs. Exactly one is present per route.
#[derive(Clone, Debug)]
pub enum RouteAction {
    /// Serve files beneath `root` (canonicalized absolute directory path).
    Static { root: PathBuf },
    /// Forward requests to an upstream.
    Proxy { upstream: Arc<UpstreamConfig> },
}

/// One `[[servers.routes]]` entry, with all defaults already applied.
#[derive(Clone, Debug)]
pub struct RouteConfig {
    /// Starts with `/`, never ends with `/` unless it is exactly `/`.
    pub path_prefix: String,
    pub action: RouteAction,
    pub index: Vec<String>,
    /// Fallback file path relative to the route root (e.g. `/index.html`).
    pub fallback: Option<String>,
    pub allow_dotfiles: bool,
    /// Glob patterns; patterns without `/` match file names.
    pub deny_paths: Vec<String>,
    /// If non-empty, the client IP must match one of these.
    pub allow_ips: Vec<IpNet>,
    /// Checked before `allow_ips`.
    pub deny_ips: Vec<IpNet>,
    /// Effective body limit for this route (route override or global default).
    pub max_body_size: u64,
    /// Effective body-read timeout for this route.
    pub body_read_timeout: Duration,
    /// Token buckets of this route's clients, when it has a rate limit.
    pub rate_limit: Option<Arc<RateLimiter>>,
    /// Explicit route response timeout override (for proxy routes).
    pub response_timeout: Option<Duration>,
    /// Route-level header overrides (applied after the server headers).
    pub headers: HeaderOps,
}

impl RouteConfig {
    /// True when `path` (already normalized) matches this route's path prefix
    /// on a segment boundary. `/api` matches `/api` and `/api/users` but not
    /// `/apix`.
    pub fn matches_path(&self, path: &str) -> bool {
        matches_prefix(&self.path_prefix, path)
    }

    /// Path relative to this route after removing the prefix. The returned
    /// path starts with `/` (or is `/` itself).
    pub fn relative_path<'a>(&self, path: &'a str) -> &'a str {
        let prefix = self.path_prefix.as_str();
        if prefix == "/" {
            path
        } else if path == prefix {
            "/"
        } else {
            &path[prefix.len()..]
        }
    }
}

/// True when `path` equals `prefix` or continues it at a `/` boundary.
pub fn matches_prefix(prefix: &str, path: &str) -> bool {
    if prefix == "/" {
        return path.starts_with('/');
    }
    if !path.starts_with(prefix) {
        return false;
    }
    matches!(path.as_bytes().get(prefix.len()), None | Some(b'/'))
}

/// One `[[servers]]` entry, with all defaults already applied.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub listen: Vec<SocketAddr>,
    /// Lowercased host names served by this block.
    pub server_names: Vec<String>,
    pub redirect_to_https: bool,
    /// Port used in the `Location` of HTTP-to-HTTPS redirects.
    pub https_port: u16,
    pub tls: Option<Arc<TlsConfig>>,
    /// Server-level header operations, applied to every response including errors.
    pub headers: HeaderOps,
    /// Longest path prefix first is not required; lookup is by longest match.
    pub routes: Vec<Arc<RouteConfig>>,
}

impl ServerConfig {
    /// Select the route with the longest matching path prefix.
    pub fn select_route(&self, path: &str) -> Option<&Arc<RouteConfig>> {
        self.routes
            .iter()
            .filter(|r| r.matches_path(path))
            .max_by_key(|r| r.path_prefix.len())
    }
}

/// The complete immutable runtime configuration snapshot.
#[derive(Clone, Debug)]
pub struct Config {
    pub runtime: RuntimeConfig,
    pub http: HttpConfig,
    /// `None` when responses are not compressed.
    pub compression: Option<Compression>,
    pub limits: Limits,
    pub timeouts: Timeouts,
    pub logging: LoggingConfig,
    pub admin: AdminConfig,
    pub upstreams: HashMap<String, Arc<UpstreamConfig>>,
    pub servers: Vec<Arc<ServerConfig>>,
}

impl Config {
    /// Return the upstream with the given name, if defined.
    pub fn upstream(&self, name: &str) -> Option<&Arc<UpstreamConfig>> {
        self.upstreams.get(name)
    }
}

/// Whether the request arrived over plain HTTP or TLS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }
}

/// Per-request facts resolved once by the server core and shared with handlers.
#[derive(Clone, Debug)]
pub struct RequestMeta {
    pub method: http::Method,
    /// Normalized, percent-decoded path used for routing, access rules, and
    /// file lookup. Always starts with `/` and never contains `.`/`..`
    /// segments or NUL bytes.
    pub path: String,
    /// Original request-target path (still percent-encoded), used for redirects.
    pub raw_path: String,
    /// Raw query string, without the leading `?`.
    pub query: Option<String>,
    /// Real client IP after trusted-proxy resolution.
    pub client_ip: IpAddr,
    /// TCP peer address.
    pub peer_ip: IpAddr,
    pub scheme: Scheme,
    /// Original `Host` header value, if any.
    pub host: Option<String>,
    /// Index into [`Config::servers`] of the selected server block.
    pub server_index: usize,
    /// Monotonic request identifier for logs.
    pub request_id: u64,
}

impl RequestMeta {
    /// The original path including the query string, as received.
    pub fn raw_target(&self) -> String {
        match &self.query {
            Some(q) if !q.is_empty() => format!("{}?{}", self.raw_path, q),
            _ => self.raw_path.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_matching_respects_segment_boundaries() {
        assert!(matches_prefix("/api", "/api"));
        assert!(matches_prefix("/api", "/api/users"));
        assert!(matches_prefix("/api", "/api/"));
        assert!(!matches_prefix("/api", "/apix"));
        assert!(!matches_prefix("/api", "/ap"));
        assert!(matches_prefix("/", "/anything"));
    }

    #[test]
    fn header_ops_apply_in_order() {
        let mut map = HeaderMap::new();
        map.insert("x-a", HeaderValue::from_static("old"));
        let ops = HeaderOps {
            remove: vec![HeaderName::from_static("x-a")],
            set: vec![(
                HeaderName::from_static("x-a"),
                HeaderValue::from_static("new"),
            )],
        };
        ops.apply(&mut map);
        assert_eq!(map.get("x-a").unwrap(), "new");
    }
}
