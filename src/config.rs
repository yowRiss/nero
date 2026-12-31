//! Configuration parsing and validation.
//!
//! NERO reads one TOML file and turns it into an immutable [`Config`] snapshot
//! with every default applied. All semantic validation happens here (or in the
//! TLS module for certificate/key checks), so request processing never touches
//! the filesystem to read configuration.
//!
//! Errors always carry the location of the problem (a TOML line/column for
//! syntax and type errors, or a path such as `servers[0].routes[1].root` for
//! semantic errors), a description of what is wrong, and a suggested fix.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderName, HeaderValue};
use ipnet::IpNet;
use serde::Deserialize;

use crate::http_util::is_blocked_config_header;
use crate::limit::{RateLimit, RateLimiter};
use crate::model::{
    AdminConfig, Compression, Config, HeaderOps, HttpConfig, Limits, LogFormat, LogLevel,
    LoggingConfig, RouteAction, RouteConfig, RuntimeConfig, ServerConfig, Timeouts, TlsConfig,
    TlsMinVersion, UnknownHost, UpstreamConfig, WorkerThreads,
};

/// A configuration error or warning source, formatted for humans.
#[derive(Debug, Clone)]
pub struct ConfigError {
    pub location: Option<String>,
    pub problem: String,
    pub fix: String,
}

impl ConfigError {
    fn at(
        location: impl Into<String>,
        problem: impl Into<String>,
        fix: impl Into<String>,
    ) -> ConfigError {
        ConfigError {
            location: Some(location.into()),
            problem: problem.into(),
            fix: fix.into(),
        }
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.location {
            Some(loc) => writeln!(f, "error: {loc}: {}", self.problem)?,
            None => writeln!(f, "error: {}", self.problem)?,
        }
        write!(f, "  fix: {}", self.fix)
    }
}

impl std::error::Error for ConfigError {}

// ---------------------------------------------------------------------------
// Raw TOML shapes
//
// Every struct is internal and denies unknown fields, so a typo or an option
// from a later release that we do not know about is never silently ignored.
// Every field is optional and defaults are applied while building the runtime
// snapshot, which lets us report semantic errors with precise locations.
// P1 (0.2.0) options are kept as `toml::Value` so that *any* presence is
// reported as "not supported in 0.1.0" instead of a type error.
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    config_version: Option<i64>,
    runtime: Option<RawRuntime>,
    http: Option<RawHttp>,
    limits: Option<RawLimits>,
    timeouts: Option<RawTimeouts>,
    logging: Option<RawLogging>,
    admin: Option<RawAdmin>,
    upstreams: Option<Vec<RawUpstream>>,
    servers: Option<Vec<RawServer>>,
    compression: Option<RawCompression>,
    // P1 tables (0.2.0).
    http2: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuntime {
    worker_threads: Option<toml::Value>,
    shutdown_timeout: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHttp {
    unknown_host: Option<String>,
    trusted_proxies: Option<Vec<String>>,
    server_header: Option<bool>,
    mime_types: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCompression {
    enabled: Option<bool>,
    min_size: Option<String>,
    level: Option<i64>,
    types: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    max_connections: Option<i64>,
    max_header_bytes: Option<String>,
    max_headers: Option<i64>,
    max_body_size: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTimeouts {
    header_read: Option<String>,
    body_read: Option<String>,
    write: Option<String>,
    keep_alive_idle: Option<String>,
    tls_handshake: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLogging {
    level: Option<String>,
    format: Option<String>,
    access_log: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdmin {
    enabled: Option<bool>,
    listen: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUpstream {
    name: Option<String>,
    targets: Option<Vec<String>>,
    connect_timeout: Option<String>,
    response_timeout: Option<String>,
    idle_timeout: Option<String>,
    max_retries: Option<i64>,
    max_idle_connections: Option<i64>,
    // P1 options (0.2.0).
    strategy: Option<toml::Value>,
    max_connections_per_target: Option<toml::Value>,
    max_failures: Option<toml::Value>,
    fail_timeout: Option<toml::Value>,
    health_check: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    listen: Option<Vec<String>>,
    server_names: Option<Vec<String>>,
    redirect_to_https: Option<bool>,
    https_port: Option<i64>,
    tls: Option<RawTls>,
    headers: Option<RawHeaders>,
    routes: Option<Vec<RawRoute>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    cert: Option<String>,
    key: Option<String>,
    min_version: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHeaders {
    set: Option<BTreeMap<String, String>>,
    remove: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoute {
    path_prefix: Option<String>,
    root: Option<String>,
    proxy: Option<String>,
    index: Option<Vec<String>>,
    fallback: Option<String>,
    allow_dotfiles: Option<bool>,
    deny_paths: Option<Vec<String>>,
    allow_ips: Option<Vec<String>>,
    deny_ips: Option<Vec<String>>,
    max_body_size: Option<String>,
    body_read_timeout: Option<String>,
    response_timeout: Option<String>,
    headers: Option<RawHeaders>,
    rate_limit: Option<RawRateLimit>,
    // P1 options (0.2.0).
    redirect: Option<toml::Value>,
    strip_prefix: Option<toml::Value>,
    proxy_headers: Option<toml::Value>,
    precompressed: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRateLimit {
    requests_per_second: Option<i64>,
    burst: Option<i64>,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Read and validate a configuration file.
///
/// Relative `root`, `tls.cert`, and `tls.key` paths are resolved against the
/// directory containing `path`. TOML errors report the file name and column.
pub fn load_config(path: &Path) -> Result<(Arc<Config>, Vec<String>), ConfigError> {
    let text = fs::read_to_string(path).map_err(|err| ConfigError {
        location: Some(path.display().to_string()),
        problem: format!("cannot read configuration file: {err}"),
        fix: "check that the file exists and is readable, then run `nero check -c <path>`"
            .to_string(),
    })?;

    let base_dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let label = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .or_else(|| path.to_str().map(str::to_string));

    parse_inner(&text, base_dir, label.as_deref())
}

/// Parse and validate configuration text. Relative paths are resolved against
/// the current working directory.
pub fn parse_config_str(text: &str) -> Result<(Arc<Config>, Vec<String>), ConfigError> {
    parse_inner(text, Path::new("."), None)
}

/// Parse and validate configuration text, resolving relative paths against
/// `base_dir`.
pub fn parse_config_str_with_base(
    text: &str,
    base_dir: &Path,
) -> Result<(Arc<Config>, Vec<String>), ConfigError> {
    parse_inner(text, base_dir, None)
}

fn parse_inner(
    text: &str,
    base_dir: &Path,
    label: Option<&str>,
) -> Result<(Arc<Config>, Vec<String>), ConfigError> {
    let raw: RawConfig = toml::from_str(text).map_err(|err| toml_error(&err, text, label))?;

    match raw.config_version {
        None => {
            return Err(ConfigError::at(
                "config_version",
                "missing required option `config_version`",
                "add `config_version = 1` at the top of the configuration file",
            ));
        }
        Some(version) if version != 1 => {
            return Err(ConfigError::at(
                "config_version",
                format!(
                    "unsupported config_version {version}: this build of NERO supports config_version 1"
                ),
                "set `config_version = 1`, or use a NERO release that supports the newer format",
            ));
        }
        Some(_) => {}
    }

    reject_p1_options(&raw)?;

    build_config(raw, base_dir)
}

// ---------------------------------------------------------------------------
// TOML error reporting
// ---------------------------------------------------------------------------

fn toml_error(err: &toml::de::Error, text: &str, label: Option<&str>) -> ConfigError {
    // Parser messages can span several lines; keep the one-line error format.
    let message = err
        .message()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let lower = message.to_ascii_lowercase();

    let location = match err.span() {
        Some(span) => Some(span_location(text, span.start, label)),
        None => label.map(str::to_string),
    };

    let fix = if lower.contains("unknown field") {
        "remove this key or correct its spelling; only options listed in NERO_Config_Reference.md are accepted"
    } else if lower.contains("invalid type") {
        "use the type documented in NERO_Config_Reference.md (for example \"10s\" for a duration, \"1MiB\" for a size, and a quoted string for an address)"
    } else if lower.contains("missing field") {
        "add the missing key with the type documented in NERO_Config_Reference.md"
    } else if lower.contains("duplicate") {
        "remove the duplicate key or table"
    } else {
        "fix the TOML syntax or value at this location; see NERO_Config_Reference.md for the supported options"
    };

    ConfigError {
        location,
        problem: message,
        fix: fix.to_string(),
    }
}

/// Convert a byte offset into a 1-based (line, column) pair. Columns count
/// characters, not bytes.
fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map(|idx| idx + 1).unwrap_or(0);
    let column = text[line_start..offset].chars().count() + 1;
    (line, column)
}

fn span_location(text: &str, offset: usize, label: Option<&str>) -> String {
    let (line, column) = line_col(text, offset);
    match label {
        Some(label) => format!("{label}:{line}:{column}"),
        None => format!("line {line}, column {column}"),
    }
}

// ---------------------------------------------------------------------------
// P1 (0.2.0) option rejection
// ---------------------------------------------------------------------------

fn p1_error(location: &str, option: &str, feature: &str) -> ConfigError {
    ConfigError::at(
        location,
        format!("option `{option}` is not supported in 0.1.0 (planned for 0.2.0)"),
        format!("remove `{option}` from the configuration; {feature} is planned for NERO 0.2.0"),
    )
}

fn wildcard_error(location: String, name: &str) -> ConfigError {
    ConfigError::at(
        location,
        format!("wildcard server name \"{name}\" is not supported in 0.1.0 (planned for 0.2.0)"),
        "list explicit host names instead of a wildcard, e.g. server_names = [\"www.example.com\"]",
    )
}

/// Reject every P1 option before P0 validation, so a configuration that uses a
/// 0.2.0 feature always gets the "not supported yet" message rather than a
/// confusing secondary error.
fn reject_p1_options(raw: &RawConfig) -> Result<(), ConfigError> {
    if raw.http2.is_some() {
        return Err(p1_error("http2", "http2", "HTTP/2 support"));
    }

    for (index, upstream) in raw.upstreams.iter().flatten().enumerate() {
        let prefix = format!("upstreams[{index}]");
        let p1_fields = [
            ("strategy", &upstream.strategy),
            (
                "max_connections_per_target",
                &upstream.max_connections_per_target,
            ),
            ("max_failures", &upstream.max_failures),
            ("fail_timeout", &upstream.fail_timeout),
            ("health_check", &upstream.health_check),
        ];
        for (field, value) in p1_fields {
            if value.is_some() {
                return Err(p1_error(
                    &format!("{prefix}.{field}"),
                    field,
                    "load balancing and health checks",
                ));
            }
        }
        if let Some(targets) = &upstream.targets {
            if targets.len() > 1 {
                return Err(ConfigError::at(
                    format!("{prefix}.targets"),
                    "multiple upstream targets are not supported in 0.1.0 (planned for 0.2.0)",
                    "list exactly one upstream target, e.g. targets = [\"127.0.0.1:3000\"]",
                ));
            }
        }
    }

    for (server_index, server) in raw.servers.iter().flatten().enumerate() {
        if let Some(names) = &server.server_names {
            for (name_index, name) in names.iter().enumerate() {
                if name.contains('*') {
                    return Err(wildcard_error(
                        format!("servers[{server_index}].server_names[{name_index}]"),
                        name,
                    ));
                }
            }
        }
        for (route_index, route) in server.routes.iter().flatten().enumerate() {
            let prefix = format!("servers[{server_index}].routes[{route_index}]");
            let p1_fields = [
                ("redirect", &route.redirect, "the redirect route action"),
                (
                    "strip_prefix",
                    &route.strip_prefix,
                    "stripping the path prefix on proxy routes",
                ),
                (
                    "proxy_headers",
                    &route.proxy_headers,
                    "proxy request-header overrides",
                ),
                (
                    "precompressed",
                    &route.precompressed,
                    "precompressed static files",
                ),
            ];
            for (field, value, feature) in p1_fields {
                if value.is_some() {
                    return Err(p1_error(&format!("{prefix}.{field}"), field, feature));
                }
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Building the runtime snapshot
// ---------------------------------------------------------------------------

fn build_config(
    raw: RawConfig,
    base_dir: &Path,
) -> Result<(Arc<Config>, Vec<String>), ConfigError> {
    let RawConfig {
        runtime,
        http,
        compression,
        limits,
        timeouts,
        logging,
        admin,
        upstreams,
        servers,
        ..
    } = raw;

    let runtime = build_runtime(runtime.unwrap_or_default())?;
    let http = build_http(http.unwrap_or_default())?;
    let compression = build_compression(compression.unwrap_or_default())?;
    let limits = build_limits(limits.unwrap_or_default())?;
    let timeouts = build_timeouts(timeouts.unwrap_or_default())?;
    let logging = build_logging(logging.unwrap_or_default())?;
    let admin = build_admin(admin.unwrap_or_default())?;

    let mut warnings: Vec<String> = Vec::new();

    // Upstreams first: routes may refer to them.
    let mut upstream_map: HashMap<String, Arc<UpstreamConfig>> = HashMap::new();
    let mut upstream_first_index: HashMap<String, usize> = HashMap::new();
    for (index, raw_upstream) in upstreams.unwrap_or_default().into_iter().enumerate() {
        let location = format!("upstreams[{index}]");
        let RawUpstream {
            name,
            targets,
            connect_timeout,
            response_timeout,
            idle_timeout,
            max_retries,
            max_idle_connections,
            ..
        } = raw_upstream;

        let name = match name {
            Some(name) if !name.is_empty() && !name.chars().any(char::is_control) => name,
            Some(name) if name.is_empty() => {
                return Err(ConfigError::at(
                    format!("{location}.name"),
                    "upstream name must not be empty",
                    "set a name such as `name = \"api\"` and use the same name in a route's `proxy` option",
                ));
            }
            Some(_) => {
                return Err(ConfigError::at(
                    format!("{location}.name"),
                    "upstream name must not contain control characters",
                    "set a name such as `name = \"api\"`",
                ));
            }
            None => {
                return Err(ConfigError::at(
                    format!("{location}.name"),
                    "missing required option `name`",
                    "add `name = \"api\"` to this [[upstreams]] block",
                ));
            }
        };

        let targets = targets.unwrap_or_default();
        if targets.is_empty() {
            return Err(ConfigError::at(
                format!("{location}.targets"),
                format!("upstream \"{name}\" must list one target"),
                "add `targets = [\"127.0.0.1:3000\"]` using an IP address and port",
            ));
        }
        if targets.len() > 1 {
            // Defensive: reject_p1_options already handles this before build.
            return Err(ConfigError::at(
                format!("{location}.targets"),
                "multiple upstream targets are not supported in 0.1.0 (planned for 0.2.0)",
                "list exactly one upstream target, e.g. targets = [\"127.0.0.1:3000\"]",
            ));
        }
        let target = parse_socket_addr(
            &targets[0],
            &format!("{location}.targets[0]"),
            "upstream target",
        )?;
        if target.port() == 0 {
            return Err(ConfigError::at(
                format!("{location}.targets[0]"),
                format!("upstream target {target} uses port 0, which cannot be connected to"),
                "use the port the upstream listens on, e.g. \"127.0.0.1:3000\"",
            ));
        }

        let connect_timeout = duration_field(
            connect_timeout.as_deref(),
            "3s",
            &format!("{location}.connect_timeout"),
        )?;
        let response_timeout = duration_field(
            response_timeout.as_deref(),
            "30s",
            &format!("{location}.response_timeout"),
        )?;
        let idle_timeout = duration_field(
            idle_timeout.as_deref(),
            "60s",
            &format!("{location}.idle_timeout"),
        )?;
        let max_retries = int_in_range(max_retries, 1, 0, &format!("{location}.max_retries"), "1")?;
        let max_idle_connections = int_in_range(
            max_idle_connections,
            32,
            0,
            &format!("{location}.max_idle_connections"),
            "32",
        )?;

        if let Some(first) = upstream_first_index.get(&name) {
            return Err(ConfigError::at(
                format!("{location}.name"),
                format!(
                    "duplicate upstream name \"{name}\" (already defined at upstreams[{first}])"
                ),
                "give each upstream a unique name, or merge the duplicate [[upstreams]] blocks",
            ));
        }
        upstream_first_index.insert(name.clone(), index);

        let upstream = Arc::new(UpstreamConfig {
            name: name.clone(),
            target,
            connect_timeout,
            response_timeout,
            idle_timeout,
            max_retries,
            max_idle_connections,
        });
        upstream_map.insert(name, upstream);
    }

    let raw_servers = servers.unwrap_or_default();
    let mut server_configs: Vec<Arc<ServerConfig>> = Vec::with_capacity(raw_servers.len());

    for (server_index, raw_server) in raw_servers.into_iter().enumerate() {
        let server_location = format!("servers[{server_index}]");
        let RawServer {
            listen,
            server_names,
            redirect_to_https,
            https_port,
            tls,
            headers,
            routes,
        } = raw_server;

        // listen ------------------------------------------------------------
        let listen_raw = listen.ok_or_else(|| {
            ConfigError::at(
                format!("{server_location}.listen"),
                "missing required option `listen`",
                "add `listen = [\"0.0.0.0:8080\"]`",
            )
        })?;
        if listen_raw.is_empty() {
            return Err(ConfigError::at(
                format!("{server_location}.listen"),
                "listen must contain at least one address",
                "add an address such as `listen = [\"0.0.0.0:8080\"]`",
            ));
        }
        let mut listen_addrs = Vec::with_capacity(listen_raw.len());
        for (listen_index, address) in listen_raw.iter().enumerate() {
            listen_addrs.push(parse_socket_addr(
                address,
                &format!("{server_location}.listen[{listen_index}]"),
                "listen address",
            )?);
        }

        // server_names ------------------------------------------------------
        let names_raw = server_names.ok_or_else(|| {
            ConfigError::at(
                format!("{server_location}.server_names"),
                "missing required option `server_names`",
                "add `server_names = [\"example.com\"]`",
            )
        })?;
        if names_raw.is_empty() {
            return Err(ConfigError::at(
                format!("{server_location}.server_names"),
                "server_names must contain at least one host name",
                "add a host name such as `server_names = [\"example.com\"]`",
            ));
        }
        let mut server_names = Vec::with_capacity(names_raw.len());
        let mut first_name_index: HashMap<String, usize> = HashMap::new();
        for (name_index, raw_name) in names_raw.into_iter().enumerate() {
            let name_location = format!("{server_location}.server_names[{name_index}]");
            if raw_name.contains('*') {
                // Defensive: reject_p1_options handles this before build.
                return Err(wildcard_error(name_location, &raw_name));
            }
            let name = normalize_server_name(&raw_name, &name_location)?;
            if let Some(first) = first_name_index.get(&name) {
                return Err(ConfigError::at(
                    name_location,
                    format!(
                        "duplicate server name \"{name}\" in this server block (first listed at {server_location}.server_names[{first}])"
                    ),
                    "list each host name only once per server block",
                ));
            }
            first_name_index.insert(name.clone(), name_index);
            server_names.push(name);
        }

        let redirect = redirect_to_https.unwrap_or(false);
        if https_port.is_some() && !redirect {
            return Err(ConfigError::at(
                format!("{server_location}.https_port"),
                "https_port is set but redirect_to_https is not true",
                "add `redirect_to_https = true` to this block or remove `https_port`",
            ));
        }
        let raw_https_port = https_port.unwrap_or(443);
        let https_port = u16::try_from(raw_https_port)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| {
                ConfigError::at(
                    format!("{server_location}.https_port"),
                    format!("https_port must be between 1 and 65535 (got {raw_https_port})"),
                    "set https_port to the public HTTPS port, for example 8443",
                )
            })?;

        // TLS ---------------------------------------------------------------
        if redirect && tls.is_some() {
            return Err(ConfigError::at(
                format!("{server_location}.redirect_to_https"),
                "this server block has both [servers.tls] and redirect_to_https = true",
                "remove `redirect_to_https` from this block and add a separate HTTP server block that redirects to HTTPS",
            ));
        }
        let tls_config = match tls {
            Some(raw_tls) => {
                let (tls_config, key_warning) = build_tls(raw_tls, base_dir, &server_location)?;
                if let Some(warning) = key_warning {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
                Some(Arc::new(tls_config))
            }
            None => None,
        };

        // headers -----------------------------------------------------------
        let headers = build_headers(headers, &format!("{server_location}.headers"))?;

        // routes ------------------------------------------------------------
        let mut route_configs: Vec<Arc<RouteConfig>> = Vec::new();
        let mut first_prefix_index: HashMap<String, usize> = HashMap::new();
        for (route_index, raw_route) in routes.unwrap_or_default().into_iter().enumerate() {
            let route_location = format!("{server_location}.routes[{route_index}]");
            let route = build_route(
                raw_route,
                &route_location,
                base_dir,
                &upstream_map,
                &limits,
                &timeouts,
            )?;
            if let Some(first) = first_prefix_index.get(&route.path_prefix) {
                return Err(ConfigError::at(
                    format!("{route_location}.path_prefix"),
                    format!(
                        "duplicate path_prefix \"{}\" in {server_location} (first used at {server_location}.routes[{first}].path_prefix)",
                        route.path_prefix
                    ),
                    "use a unique path_prefix for each route in the same server block, e.g. \"/api\" and \"/api/v2\"",
                ));
            }
            first_prefix_index.insert(route.path_prefix.clone(), route_index);
            route_configs.push(Arc::new(route));
        }

        server_configs.push(Arc::new(ServerConfig {
            listen: listen_addrs,
            server_names,
            redirect_to_https: redirect,
            https_port,
            tls: tls_config,
            headers,
            routes: route_configs,
        }));
    }

    check_listener_consistency(&server_configs)?;

    if !admin.listen.ip().is_loopback() {
        warnings.push(format!(
            "admin.listen {} is not a loopback address; the admin endpoint can be reached from other hosts. Bind 127.0.0.1 or ::1 unless remote access is intended",
            admin.listen
        ));
    }

    let config = Config {
        runtime,
        http,
        compression,
        limits,
        timeouts,
        logging,
        admin,
        upstreams: upstream_map,
        servers: server_configs,
    };

    Ok((Arc::new(config), warnings))
}

// ---------------------------------------------------------------------------
// Global sections
// ---------------------------------------------------------------------------

fn build_runtime(raw: RawRuntime) -> Result<RuntimeConfig, ConfigError> {
    let worker_threads = match raw.worker_threads {
        None => WorkerThreads::Auto,
        Some(toml::Value::String(value)) if value == "auto" => WorkerThreads::Auto,
        Some(toml::Value::String(value)) => {
            return Err(ConfigError::at(
                "runtime.worker_threads",
                format!(
                    "invalid worker_threads value \"{value}\": expected \"auto\" or a positive integer without quotes"
                ),
                "set `worker_threads = \"auto\"` or an integer such as `worker_threads = 4`",
            ));
        }
        Some(toml::Value::Integer(value)) => {
            let count = int_in_range(Some(value), 1, 1, "runtime.worker_threads", "4")?;
            WorkerThreads::Fixed(count)
        }
        Some(other) => {
            return Err(ConfigError::at(
                "runtime.worker_threads",
                format!(
                    "invalid worker_threads value {other}: expected \"auto\" or a positive integer"
                ),
                "set `worker_threads = \"auto\"` or an integer such as `worker_threads = 4`",
            ));
        }
    };
    let shutdown_timeout = duration_field(
        raw.shutdown_timeout.as_deref(),
        "30s",
        "runtime.shutdown_timeout",
    )?;
    Ok(RuntimeConfig {
        worker_threads,
        shutdown_timeout,
    })
}

fn build_http(raw: RawHttp) -> Result<HttpConfig, ConfigError> {
    let unknown_host_raw = raw.unknown_host.as_deref().unwrap_or("default");
    let unknown_host = if unknown_host_raw.eq_ignore_ascii_case("default") {
        UnknownHost::Default
    } else if unknown_host_raw.eq_ignore_ascii_case("reject") {
        UnknownHost::Reject
    } else {
        return Err(ConfigError::at(
            "http.unknown_host",
            format!(
                "invalid http.unknown_host \"{unknown_host_raw}\": expected \"default\" or \"reject\""
            ),
            "set `unknown_host = \"default\"` or `unknown_host = \"reject\"`",
        ));
    };

    let mut trusted_proxies = Vec::new();
    for (index, raw_cidr) in raw
        .trusted_proxies
        .unwrap_or_default()
        .into_iter()
        .enumerate()
    {
        trusted_proxies.push(parse_cidr(
            &raw_cidr,
            &format!("http.trusted_proxies[{index}]"),
        )?);
    }

    let server_header = raw.server_header.unwrap_or(true);

    let mut mime_types: HashMap<String, String> = HashMap::new();
    for (raw_ext, raw_mime) in raw.mime_types.unwrap_or_default() {
        let location = format!("http.mime_types.{raw_ext}");
        let ext = raw_ext
            .strip_prefix('.')
            .unwrap_or(&raw_ext)
            .to_ascii_lowercase();
        let ext_ok = !ext.is_empty()
            && ext
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '_'));
        if !ext_ok {
            return Err(ConfigError::at(
                location,
                format!(
                    "invalid MIME type extension \"{raw_ext}\": use a bare extension made of letters, digits, '+', '-', or '_'"
                ),
                "use a key without a dot, e.g. `wasm = \"application/wasm\"`",
            ));
        }
        let mime = raw_mime.trim();
        if mime.is_empty() || mime.chars().any(char::is_control) {
            return Err(ConfigError::at(
                location,
                format!(
                    "invalid MIME type \"{raw_mime}\" for extension \"{raw_ext}\": it must be a non-empty type such as \"application/wasm\""
                ),
                "set the value to a MIME type such as \"application/wasm\"",
            ));
        }
        if mime_types.insert(ext.clone(), mime.to_string()).is_some() {
            return Err(ConfigError::at(
                location,
                format!("duplicate MIME type mapping for extension \"{ext}\""),
                "keep only one entry per extension (extension keys are case-insensitive)",
            ));
        }
    }

    Ok(HttpConfig {
        unknown_host,
        trusted_proxies,
        server_header,
        mime_types,
    })
}

/// Text formats, which compress well. Images, fonts, and archives do not.
const DEFAULT_COMPRESSED_TYPES: [&str; 14] = [
    "text/html",
    "text/css",
    "text/plain",
    "text/javascript",
    "text/markdown",
    "text/csv",
    "text/xml",
    "application/javascript",
    "application/json",
    "application/ld+json",
    "application/manifest+json",
    "application/problem+json",
    "application/xml",
    "image/svg+xml",
];

fn build_compression(raw: RawCompression) -> Result<Option<Compression>, ConfigError> {
    /// NERO's own error pages are smaller, so they are never compressed.
    const LEAST_MIN_SIZE: u64 = 256;
    let min_size = size_field(raw.min_size.as_deref(), "1KiB", "compression.min_size")?;
    if min_size < LEAST_MIN_SIZE {
        return Err(ConfigError::at(
            "compression.min_size",
            format!("`compression.min_size` must be at least {LEAST_MIN_SIZE}B"),
            "set a larger size, for example min_size = \"1KiB\"; compressing tiny responses only costs time",
        ));
    }
    let level = raw.level.unwrap_or(5);
    if !(1..=9).contains(&level) {
        return Err(ConfigError::at(
            "compression.level",
            format!("`compression.level` must be a whole number from 1 to 9 (got {level})"),
            "set level = 5, or a lower one to use less CPU",
        ));
    }
    let types = match raw.types {
        None => DEFAULT_COMPRESSED_TYPES.map(str::to_string).to_vec(),
        Some(types) => {
            for (index, name) in types.iter().enumerate() {
                let token = |part: &str| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
                };
                if !name
                    .split_once('/')
                    .is_some_and(|(a, b)| token(a) && token(b))
                {
                    return Err(ConfigError::at(
                        format!("compression.types[{index}]"),
                        format!("\"{name}\" is not a media type"),
                        "use a type and subtype without parameters or wildcards, e.g. \"text/html\"",
                    ));
                }
            }
            types
        }
    };
    Ok(raw.enabled.unwrap_or(false).then_some(Compression {
        min_size,
        level: level as u32,
        types,
    }))
}

fn build_limits(raw: RawLimits) -> Result<Limits, ConfigError> {
    let max_connections = int_in_range(
        raw.max_connections,
        10_000,
        1,
        "limits.max_connections",
        "10000",
    )?;
    let max_header_bytes = size_field_usize(
        raw.max_header_bytes.as_deref(),
        "16KiB",
        "limits.max_header_bytes",
    )?;
    let max_headers = int_in_range(raw.max_headers, 100, 1, "limits.max_headers", "100")?;
    let max_body_size = size_field(raw.max_body_size.as_deref(), "1MiB", "limits.max_body_size")?;
    Ok(Limits {
        max_connections,
        max_header_bytes,
        max_headers,
        max_body_size,
    })
}

fn build_timeouts(raw: RawTimeouts) -> Result<Timeouts, ConfigError> {
    Ok(Timeouts {
        header_read: duration_field(raw.header_read.as_deref(), "10s", "timeouts.header_read")?,
        body_read: duration_field(raw.body_read.as_deref(), "30s", "timeouts.body_read")?,
        write: duration_field(raw.write.as_deref(), "30s", "timeouts.write")?,
        keep_alive_idle: duration_field(
            raw.keep_alive_idle.as_deref(),
            "60s",
            "timeouts.keep_alive_idle",
        )?,
        tls_handshake: duration_field(
            raw.tls_handshake.as_deref(),
            "10s",
            "timeouts.tls_handshake",
        )?,
    })
}

fn build_logging(raw: RawLogging) -> Result<LoggingConfig, ConfigError> {
    let level_raw = raw.level.as_deref().unwrap_or("info");
    let level = match level_raw.to_ascii_lowercase().as_str() {
        "error" => LogLevel::Error,
        "warn" => LogLevel::Warn,
        "info" => LogLevel::Info,
        "debug" => LogLevel::Debug,
        "trace" => LogLevel::Trace,
        _ => {
            return Err(ConfigError::at(
                "logging.level",
                format!(
                    "invalid logging.level \"{level_raw}\": expected one of \"error\", \"warn\", \"info\", \"debug\", or \"trace\""
                ),
                "set `level` to one of \"error\", \"warn\", \"info\", \"debug\", or \"trace\"",
            ));
        }
    };

    let format_raw = raw.format.as_deref().unwrap_or("json");
    let format = match format_raw.to_ascii_lowercase().as_str() {
        "json" => LogFormat::Json,
        "text" => LogFormat::Text,
        _ => {
            return Err(ConfigError::at(
                "logging.format",
                format!("invalid logging.format \"{format_raw}\": expected \"json\" or \"text\""),
                "set `format = \"json\"` or `format = \"text\"`",
            ));
        }
    };

    Ok(LoggingConfig {
        level,
        format,
        access_log: raw.access_log.unwrap_or(true),
    })
}

fn build_admin(raw: RawAdmin) -> Result<AdminConfig, ConfigError> {
    let listen_raw = raw.listen.as_deref().unwrap_or("127.0.0.1:9090");
    let listen = parse_socket_addr(listen_raw, "admin.listen", "admin listen address")?;
    Ok(AdminConfig {
        enabled: raw.enabled.unwrap_or(true),
        listen,
    })
}

// ---------------------------------------------------------------------------
// Servers and routes
// ---------------------------------------------------------------------------

fn build_tls(
    raw: RawTls,
    base_dir: &Path,
    server_location: &str,
) -> Result<(TlsConfig, Option<String>), ConfigError> {
    let tls_location = format!("{server_location}.tls");

    let cert_raw = match raw.cert {
        Some(cert) if cert.is_empty() => {
            return Err(ConfigError::at(
                format!("{tls_location}.cert"),
                "tls.cert must not be empty",
                "set `cert` to the path of a PEM certificate file, e.g. \"/etc/nero/certs/example.com.pem\"",
            ));
        }
        Some(cert) => cert,
        None => {
            return Err(ConfigError::at(
                format!("{tls_location}.cert"),
                "[servers.tls] is present but `cert` is missing",
                "add `cert = \"/path/to/cert.pem\"` and `key = \"/path/to/key.pem\"` to the [servers.tls] table",
            ));
        }
    };
    let key_raw = match raw.key {
        Some(key) if key.is_empty() => {
            return Err(ConfigError::at(
                format!("{tls_location}.key"),
                "tls.key must not be empty",
                "set `key` to the path of a PEM private key file, e.g. \"/etc/nero/certs/example.com.key\"",
            ));
        }
        Some(key) => key,
        None => {
            return Err(ConfigError::at(
                format!("{tls_location}.key"),
                "[servers.tls] is present but `key` is missing",
                "add `key = \"/path/to/key.pem\"` to the [servers.tls] table",
            ));
        }
    };

    if cert_raw.contains('\0') || key_raw.contains('\0') {
        return Err(ConfigError::at(
            tls_location,
            "TLS certificate or key path contains a NUL byte",
            "use a normal file path without control characters",
        ));
    }

    let min_version = match raw.min_version.as_deref().unwrap_or("1.2") {
        "1.2" => TlsMinVersion::Tls12,
        "1.3" => TlsMinVersion::Tls13,
        other => {
            return Err(ConfigError::at(
                format!("{tls_location}.min_version"),
                format!("invalid tls.min_version \"{other}\": expected \"1.2\" or \"1.3\""),
                "set `min_version = \"1.2\"` or `min_version = \"1.3\"`",
            ));
        }
    };

    let tls = TlsConfig {
        cert: resolve_path(base_dir, Path::new(&cert_raw)),
        key: resolve_path(base_dir, Path::new(&key_raw)),
        min_version,
    };

    crate::tls::validate_tls(&tls)
        .map_err(|err| ConfigError::at(&tls_location, err.problem, err.fix))?;

    let warning = key_permission_warning(&tls.key);
    Ok((tls, warning))
}

fn build_route(
    raw: RawRoute,
    location: &str,
    base_dir: &Path,
    upstreams: &HashMap<String, Arc<UpstreamConfig>>,
    limits: &Limits,
    timeouts: &Timeouts,
) -> Result<RouteConfig, ConfigError> {
    let RawRoute {
        path_prefix,
        root,
        proxy,
        index,
        fallback,
        allow_dotfiles,
        deny_paths,
        allow_ips,
        deny_ips,
        max_body_size,
        body_read_timeout,
        response_timeout,
        headers,
        rate_limit,
        ..
    } = raw;

    let raw_prefix = path_prefix.ok_or_else(|| {
        ConfigError::at(
            format!("{location}.path_prefix"),
            "missing required option `path_prefix`",
            "add `path_prefix = \"/\"` (or another prefix starting with '/')",
        )
    })?;
    let path_prefix = normalize_path_prefix(&raw_prefix, &format!("{location}.path_prefix"))?;

    let action = match (root, proxy) {
        (Some(raw_root), None) => {
            let root = build_root(&raw_root, base_dir, &format!("{location}.root"))?;
            RouteAction::Static { root }
        }
        (None, Some(proxy_name)) => {
            let upstream = upstreams.get(&proxy_name).ok_or_else(|| {
                let mut fix = format!(
                    "define an [[upstreams]] block with name = \"{proxy_name}\", or change `proxy` to one of the configured upstreams"
                );
                if upstreams.is_empty() {
                    fix = format!(
                        "no upstreams are defined: add an [[upstreams]] block with name = \"{proxy_name}\", or change this route to a static route with `root`"
                    );
                }
                ConfigError::at(
                    format!("{location}.proxy"),
                    format!("route proxies to undefined upstream \"{proxy_name}\""),
                    fix,
                )
            })?;
            RouteAction::Proxy {
                upstream: Arc::clone(upstream),
            }
        }
        (Some(_), Some(_)) => {
            return Err(ConfigError::at(
                location,
                "route has both `root` and `proxy`; exactly one action is required",
                "remove either `root` (for a proxy route) or `proxy` (for a static route)",
            ));
        }
        (None, None) => {
            return Err(ConfigError::at(
                location,
                "route has no action; exactly one of `root` or `proxy` is required",
                "add `root = \"/path/to/files\"` for a static route or `proxy = \"upstream-name\"` for a proxy route",
            ));
        }
    };

    let index = build_index(index, &format!("{location}.index"))?;

    let fallback = match fallback {
        Some(raw_fallback) => Some(validate_fallback(
            &raw_fallback,
            &format!("{location}.fallback"),
        )?),
        None => None,
    };

    let allow_dotfiles = allow_dotfiles.unwrap_or(false);
    let deny_paths = build_deny_paths(deny_paths, &format!("{location}.deny_paths"))?;
    let allow_ips = build_ip_list(allow_ips, &format!("{location}.allow_ips"))?;
    let deny_ips = build_ip_list(deny_ips, &format!("{location}.deny_ips"))?;

    let max_body_size = match max_body_size.as_deref() {
        Some(raw_size) => size_field(Some(raw_size), "1MiB", &format!("{location}.max_body_size"))?,
        None => limits.max_body_size,
    };
    let body_read_timeout = match body_read_timeout.as_deref() {
        Some(raw_timeout) => duration_field(
            Some(raw_timeout),
            "30s",
            &format!("{location}.body_read_timeout"),
        )?,
        None => timeouts.body_read,
    };
    let response_timeout = match response_timeout.as_deref() {
        Some(raw_timeout) => Some(duration_field(
            Some(raw_timeout),
            "30s",
            &format!("{location}.response_timeout"),
        )?),
        None => None,
    };

    let headers = build_headers(headers, &format!("{location}.headers"))?;
    let rate_limit = match rate_limit {
        Some(raw) => {
            let limit = build_rate_limit(raw, &format!("{location}.rate_limit"))?;
            Some(Arc::new(RateLimiter::new(limit)))
        }
        None => None,
    };

    Ok(RouteConfig {
        path_prefix,
        action,
        index,
        fallback,
        allow_dotfiles,
        deny_paths,
        allow_ips,
        deny_ips,
        max_body_size,
        body_read_timeout,
        rate_limit,
        response_timeout,
        headers,
    })
}

fn build_rate_limit(raw: RawRateLimit, location: &str) -> Result<RateLimit, ConfigError> {
    const MAX: i64 = 1_000_000;
    let number = |value: Option<i64>, name: &str, example: &str| {
        let location = format!("{location}.{name}");
        let problem = match value {
            Some(value) if (1..=MAX).contains(&value) => return Ok(value as u32),
            Some(value) => format!("`{name}` must be a whole number from 1 to {MAX} (got {value})"),
            None => format!("missing required option `{name}`"),
        };
        let fix = "a rate limit looks like rate_limit = { requests_per_second = 5, burst = 10 }";
        Err(ConfigError::at(
            location,
            problem,
            format!("set `{name}`, for example {example}; {fix}"),
        ))
    };
    Ok(RateLimit {
        requests_per_second: number(raw.requests_per_second, "requests_per_second", "5")?,
        burst: number(raw.burst, "burst", "10")?,
    })
}

fn build_root(raw: &str, base_dir: &Path, location: &str) -> Result<PathBuf, ConfigError> {
    if raw.is_empty() {
        return Err(ConfigError::at(
            location,
            "root must not be empty",
            "set `root` to a directory path, e.g. \"/var/www/site\"",
        ));
    }
    if raw.contains('\0') {
        return Err(ConfigError::at(
            location,
            "root contains a NUL byte",
            "use a normal directory path without control characters",
        ));
    }

    let resolved = resolve_path(base_dir, Path::new(raw));
    let shown = resolved.display();

    let metadata = match fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigError::at(
                location,
                format!("root directory \"{shown}\" does not exist"),
                "create the directory or set `root` to an existing directory path",
            ));
        }
        Err(err) => {
            return Err(ConfigError::at(
                location,
                format!("root directory \"{shown}\" cannot be accessed: {err}"),
                "check the path and its permissions, then set `root` to a readable directory",
            ));
        }
    };
    if !metadata.is_dir() {
        return Err(ConfigError::at(
            location,
            format!("root \"{shown}\" is not a directory"),
            "set `root` to a directory path, not a file",
        ));
    }

    let canonical = fs::canonicalize(&resolved).map_err(|err| {
        ConfigError::at(
            location,
            format!("root directory \"{shown}\" cannot be resolved: {err}"),
            "check the path and its permissions, then set `root` to a readable directory",
        )
    })?;

    let readable = match fs::read_dir(&canonical) {
        Ok(mut entries) => match entries.next() {
            Some(Err(err)) => Err(err),
            _ => Ok(()),
        },
        Err(err) => Err(err),
    };
    if let Err(err) = readable {
        return Err(ConfigError::at(
            location,
            format!(
                "root directory \"{}\" is not readable: {err}",
                canonical.display()
            ),
            "make the directory readable by the NERO user, e.g. run `chmod 755 <path>`",
        ));
    }

    // Listing names is not enough: the NERO user must also be able to traverse
    // the directory to reach the files inside it.
    if let Err(err) = fs::metadata(canonical.join(".")) {
        return Err(ConfigError::at(
            location,
            format!(
                "root directory \"{}\" is not searchable: {err}",
                canonical.display()
            ),
            "make the directory readable and searchable by the NERO user, e.g. run `chmod 755 <path>`",
        ));
    }

    Ok(canonical)
}

fn build_headers(raw: Option<RawHeaders>, location: &str) -> Result<HeaderOps, ConfigError> {
    let raw = raw.unwrap_or_default();
    let mut ops = HeaderOps::default();

    if let Some(set) = raw.set {
        for (name, value) in set {
            let header_location = format!("{location}.set.{name}");
            check_config_header_name(&name, &header_location)?;
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                ConfigError::at(
                    header_location.clone(),
                    format!(
                        "invalid header name \"{name}\": header names must contain only valid HTTP token characters"
                    ),
                    "use a valid HTTP header name such as \"X-Frame-Options\"",
                )
            })?;
            let trimmed = value.trim_matches(|ch| ch == ' ' || ch == '\t');
            let header_value = HeaderValue::from_str(trimmed).map_err(|_| {
                ConfigError::at(
                    header_location,
                    format!(
                        "invalid value for header \"{name}\": header values must be visible ASCII characters without newlines or other control characters"
                    ),
                    "use a value that is valid in an HTTP header field, e.g. \"nosniff\"",
                )
            })?;
            ops.set.push((header_name, header_value));
        }
    }

    if let Some(remove) = raw.remove {
        for (index, name) in remove.into_iter().enumerate() {
            let header_location = format!("{location}.remove[{index}]");
            check_config_header_name(&name, &header_location)?;
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                ConfigError::at(
                    header_location,
                    format!(
                        "invalid header name \"{name}\": header names must contain only valid HTTP token characters"
                    ),
                    "use a valid HTTP header name such as \"X-Powered-By\"",
                )
            })?;
            ops.remove.push(header_name);
        }
    }

    Ok(ops)
}

fn check_config_header_name(name: &str, location: &str) -> Result<(), ConfigError> {
    if is_blocked_config_header(name) {
        return Err(ConfigError::at(
            location,
            format!(
                "header \"{name}\" cannot be changed by the configuration: it is a framing or hop-by-hop header"
            ),
            "remove this header from headers.set/headers.remove; NERO manages framing and hop-by-hop headers itself",
        ));
    }
    Ok(())
}

fn build_index(raw: Option<Vec<String>>, location: &str) -> Result<Vec<String>, ConfigError> {
    let entries = raw.unwrap_or_else(|| vec!["index.html".to_string()]);
    let mut index = Vec::with_capacity(entries.len());
    for (entry_index, entry) in entries.into_iter().enumerate() {
        let entry_location = format!("{location}[{entry_index}]");
        let invalid = entry.is_empty()
            || entry == "."
            || entry.contains('/')
            || entry.contains('\\')
            || entry.contains('\0')
            || entry.contains("..")
            || entry.chars().any(char::is_control);
        if invalid {
            return Err(ConfigError::at(
                entry_location,
                format!(
                    "invalid index file name \"{entry}\": it must be a plain file name inside the route root"
                ),
                "use a plain file name without slashes or \"..\", e.g. \"index.html\"",
            ));
        }
        index.push(entry);
    }
    Ok(index)
}

fn validate_fallback(raw: &str, location: &str) -> Result<String, ConfigError> {
    if !raw.starts_with('/') {
        return Err(ConfigError::at(
            location,
            format!("fallback \"{raw}\" must start with '/'"),
            "use a path inside the route root, e.g. fallback = \"/index.html\"",
        ));
    }
    let invalid = raw.contains("..")
        || raw.contains('\0')
        || raw.contains('?')
        || raw.contains('#')
        || raw.contains('\\');
    if invalid {
        return Err(ConfigError::at(
            location,
            format!(
                "fallback \"{raw}\" must be a plain path inside the route root: it must not contain \"..\", NUL, '?', '#', or '\\'"
            ),
            "use a path such as fallback = \"/index.html\"",
        ));
    }
    Ok(raw.to_string())
}

fn build_deny_paths(raw: Option<Vec<String>>, location: &str) -> Result<Vec<String>, ConfigError> {
    let mut patterns = Vec::new();
    for (index, pattern) in raw.unwrap_or_default().into_iter().enumerate() {
        if pattern.is_empty() || pattern.contains('\0') || pattern.chars().any(char::is_control) {
            return Err(ConfigError::at(
                format!("{location}[{index}]"),
                format!(
                    "invalid deny_paths pattern \"{pattern}\": patterns must be non-empty and must not contain NUL or control characters"
                ),
                "use a glob pattern such as \"*.bak\" or \"/private/*\"",
            ));
        }
        patterns.push(pattern);
    }
    Ok(patterns)
}

fn build_ip_list(raw: Option<Vec<String>>, location: &str) -> Result<Vec<IpNet>, ConfigError> {
    let mut networks = Vec::new();
    for (index, raw_cidr) in raw.unwrap_or_default().into_iter().enumerate() {
        networks.push(parse_cidr(&raw_cidr, &format!("{location}[{index}]"))?);
    }
    Ok(networks)
}

fn normalize_path_prefix(raw: &str, location: &str) -> Result<String, ConfigError> {
    if raw.is_empty() {
        return Err(ConfigError::at(
            location,
            "path_prefix must not be empty",
            "set `path_prefix` to a path starting with '/', e.g. \"/api\"",
        ));
    }
    if !raw.starts_with('/') {
        return Err(ConfigError::at(
            location,
            format!("path_prefix \"{raw}\" must start with '/'"),
            "start the prefix with '/', e.g. \"/api\" or \"/\"",
        ));
    }
    for (ch, description) in [
        ('?', "a query string ('?')"),
        ('#', "a fragment ('#')"),
        ('\0', "a NUL byte"),
    ] {
        if raw.contains(ch) {
            return Err(ConfigError::at(
                location,
                format!("path_prefix \"{raw}\" must not contain {description}"),
                "use only the URL path in `path_prefix`, e.g. \"/api\"",
            ));
        }
    }

    let mut prefix = raw.to_string();
    while prefix.len() > 1 && prefix.ends_with('/') {
        prefix.pop();
    }
    Ok(prefix)
}

fn normalize_server_name(raw: &str, location: &str) -> Result<String, ConfigError> {
    let name = raw.to_ascii_lowercase();
    let invalid = || {
        ConfigError::at(
            location,
            format!("invalid server name \"{raw}\": expected a host name such as \"example.com\""),
            "use a host name made of letters, digits, hyphens, and dots, e.g. \"www.example.com\"",
        )
    };

    if name.is_empty() || name.len() > 253 {
        return Err(invalid());
    }
    if name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return Err(invalid());
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(invalid());
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(invalid());
        }
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(invalid());
        }
    }
    Ok(name)
}

// ---------------------------------------------------------------------------
// Listener consistency across server blocks
// ---------------------------------------------------------------------------

fn check_listener_consistency(servers: &[Arc<ServerConfig>]) -> Result<(), ConfigError> {
    // Duplicate host names on a shared listen address. Names are already
    // lowercased and de-duplicated within each server block.
    let mut names_on_address: BTreeMap<SocketAddr, HashMap<String, usize>> = BTreeMap::new();
    for (server_index, server) in servers.iter().enumerate() {
        for address in &server.listen {
            let seen = names_on_address.entry(*address).or_default();
            for (name_index, name) in server.server_names.iter().enumerate() {
                if let Some(first) = seen.get(name) {
                    return Err(ConfigError::at(
                        format!("servers[{server_index}].server_names[{name_index}]"),
                        format!(
                            "server name \"{name}\" is already used by servers[{first}] on listener {address}"
                        ),
                        format!(
                            "use a different server name for servers[{server_index}], or remove the duplicate name from one of the blocks"
                        ),
                    ));
                }
            }
            for name in &server.server_names {
                seen.insert(name.clone(), server_index);
            }
        }
    }

    // All server blocks on one listen address must agree on TLS and on the
    // minimum TLS version.
    let mut servers_on_address: BTreeMap<SocketAddr, Vec<usize>> = BTreeMap::new();
    for (server_index, server) in servers.iter().enumerate() {
        for address in &server.listen {
            let entry = servers_on_address.entry(*address).or_default();
            if !entry.contains(&server_index) {
                entry.push(server_index);
            }
        }
    }

    for (address, indices) in &servers_on_address {
        if indices.len() < 2 {
            continue;
        }
        let first = indices[0];
        let first_has_tls = servers[first].tls.is_some();
        for &index in &indices[1..] {
            let has_tls = servers[index].tls.is_some();
            if has_tls != first_has_tls {
                if has_tls {
                    return Err(ConfigError::at(
                        format!("servers[{index}].tls"),
                        format!(
                            "listener {address} mixes TLS and non-TLS server blocks: servers[{first}] has no [servers.tls] table but servers[{index}] does"
                        ),
                        format!(
                            "add [servers.tls] to servers[{first}] or bind servers[{index}] to a different listen address; TLS and plain HTTP must use separate listeners"
                        ),
                    ));
                } else {
                    return Err(ConfigError::at(
                        format!("servers[{index}]"),
                        format!(
                            "listener {address} mixes TLS and non-TLS server blocks: servers[{first}] has TLS configured but servers[{index}] has no [servers.tls] table"
                        ),
                        format!(
                            "remove [servers.tls] from servers[{first}] or add [servers.tls] to servers[{index}]; TLS and plain HTTP must use separate listeners"
                        ),
                    ));
                }
            }
        }

        let mut first_tls_index: Option<usize> = None;
        for &index in indices {
            let Some(tls) = servers[index].tls.as_ref() else {
                continue;
            };
            match first_tls_index {
                None => first_tls_index = Some(index),
                Some(base_index) => {
                    let base_min = servers[base_index]
                        .tls
                        .as_ref()
                        .map(|base| base.min_version)
                        .unwrap_or(TlsMinVersion::Tls12);
                    if tls.min_version != base_min {
                        return Err(ConfigError::at(
                            format!("servers[{index}].tls.min_version"),
                            format!(
                                "listener {address} has conflicting TLS minimum versions: servers[{base_index}] uses \"{}\" but servers[{index}] uses \"{}\"",
                                min_version_str(base_min),
                                min_version_str(tls.min_version)
                            ),
                            "set the same `tls.min_version` on every TLS server block bound to the same listen address",
                        ));
                    }
                }
            }
        }
    }

    Ok(())
}

fn min_version_str(version: TlsMinVersion) -> &'static str {
    match version {
        TlsMinVersion::Tls12 => "1.2",
        TlsMinVersion::Tls13 => "1.3",
    }
}

// ---------------------------------------------------------------------------
// Field parsers and small helpers
// ---------------------------------------------------------------------------

fn parse_duration(raw: &str) -> Result<Duration, String> {
    let (number, unit_ms): (&str, u64) = if let Some(number) = raw.strip_suffix("ms") {
        (number, 1)
    } else if let Some(number) = raw.strip_suffix('s') {
        (number, 1_000)
    } else if let Some(number) = raw.strip_suffix('m') {
        (number, 60_000)
    } else if let Some(number) = raw.strip_suffix('h') {
        (number, 3_600_000)
    } else {
        return Err(format!(
            "invalid duration \"{raw}\": missing unit (use ms, s, m, or h)"
        ));
    };

    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid duration \"{raw}\": expected a whole number followed by ms, s, m, or h"
        ));
    }
    let amount: u64 = number
        .parse()
        .map_err(|_| format!("invalid duration \"{raw}\": the number is too large"))?;
    let millis = amount
        .checked_mul(unit_ms)
        .ok_or_else(|| format!("duration \"{raw}\" is too large"))?;
    if millis == 0 {
        return Err(format!("duration \"{raw}\" must be greater than zero"));
    }
    Ok(Duration::from_millis(millis))
}

fn parse_size(raw: &str) -> Result<u64, String> {
    let (number, unit_bytes): (&str, u64) = if let Some(number) = raw.strip_suffix("KiB") {
        (number, 1024)
    } else if let Some(number) = raw.strip_suffix("MiB") {
        (number, 1024 * 1024)
    } else if let Some(number) = raw.strip_suffix("GiB") {
        (number, 1024 * 1024 * 1024)
    } else if let Some(number) = raw.strip_suffix('B') {
        (number, 1)
    } else {
        return Err(format!(
            "invalid size \"{raw}\": missing unit (use B, KiB, MiB, or GiB)"
        ));
    };

    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid size \"{raw}\": expected a whole number followed by B, KiB, MiB, or GiB"
        ));
    }
    let amount: u64 = number
        .parse()
        .map_err(|_| format!("invalid size \"{raw}\": the number is too large"))?;
    let bytes = amount
        .checked_mul(unit_bytes)
        .ok_or_else(|| format!("size \"{raw}\" is too large"))?;
    if bytes == 0 {
        return Err(format!("size \"{raw}\" must be greater than zero"));
    }
    Ok(bytes)
}

fn duration_field(
    value: Option<&str>,
    default: &str,
    location: &str,
) -> Result<Duration, ConfigError> {
    let raw = value.unwrap_or(default);
    parse_duration(raw).map_err(|problem| {
        ConfigError::at(
            location,
            problem,
            "write a positive duration with a unit, e.g. \"10s\", \"500ms\", \"2m\", or \"1h\"",
        )
    })
}

fn size_field(value: Option<&str>, default: &str, location: &str) -> Result<u64, ConfigError> {
    let raw = value.unwrap_or(default);
    parse_size(raw).map_err(|problem| {
        ConfigError::at(
            location,
            problem,
            "write a positive size with a unit, e.g. \"512B\", \"16KiB\", \"1MiB\", or \"1GiB\"",
        )
    })
}

fn size_field_usize(
    value: Option<&str>,
    default: &str,
    location: &str,
) -> Result<usize, ConfigError> {
    let bytes = size_field(value, default, location)?;
    usize::try_from(bytes).map_err(|_| {
        ConfigError::at(
            location,
            format!("size {bytes} bytes is too large for this platform"),
            "use a smaller size such as \"16KiB\" or \"1MiB\"",
        )
    })
}

fn int_in_range(
    value: Option<i64>,
    default: usize,
    min: usize,
    location: &str,
    example: &str,
) -> Result<usize, ConfigError> {
    let raw = value.unwrap_or(default as i64);
    let parsed = usize::try_from(raw).ok().filter(|count| *count >= min);
    match parsed {
        Some(count) => Ok(count),
        None => Err(ConfigError::at(
            location,
            format!("`{location}` must be a whole number of at least {min} (got {raw})"),
            format!("set `{location}` to a whole number of at least {min}, for example {example}"),
        )),
    }
}

fn parse_cidr(raw: &str, location: &str) -> Result<IpNet, ConfigError> {
    raw.parse::<IpNet>().map_err(|_| {
        ConfigError::at(
            location,
            format!(
                "invalid CIDR \"{raw}\": expected an IP address with a prefix length, e.g. \"192.168.1.0/24\""
            ),
            "use CIDR notation such as \"192.168.1.0/24\" or \"2001:db8::/32\"",
        )
    })
}

fn parse_socket_addr(raw: &str, location: &str, what: &str) -> Result<SocketAddr, ConfigError> {
    raw.parse::<SocketAddr>().map_err(|_| {
        ConfigError::at(
            location,
            format!(
                "invalid {what} \"{raw}\": expected an IPv4 or IPv6 address followed by a port"
            ),
            "use an IP address and port, for example \"127.0.0.1:8080\" or \"[::1]:8080\" (host names are not resolved)",
        )
    })
}

/// Resolve a path against the configuration file's directory. The result is
/// absolute whenever the current directory is available and `base_dir` is
/// relative; callers that need a canonical path (route roots) canonicalize it.
fn resolve_path(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let base = if base_dir.is_absolute() {
        base_dir.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(current) => current.join(base_dir),
            Err(_) => base_dir.to_path_buf(),
        }
    };
    base.join(path)
}

#[cfg(unix)]
fn key_permission_warning(key: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::metadata(key).ok()?;
    let mode = metadata.permissions().mode();
    if mode & 0o044 != 0 {
        Some(format!(
            "private key {} is readable by group or others (mode {:o}); restrict it with `chmod 600 {}`",
            key.display(),
            mode & 0o777,
            key.display()
        ))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn key_permission_warning(_key: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("tls")
            .join(name)
    }

    /// Quote a string as a TOML basic string.
    fn tq(value: &str) -> String {
        format!("{:?}", value)
    }

    fn path_tq(path: &Path) -> String {
        tq(path.to_str().expect("test paths are valid UTF-8"))
    }

    /// A temp directory containing an empty `site/` directory.
    fn site_dir() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("site")).unwrap();
        dir
    }

    /// The minimal configuration from the reference, with an absolute root.
    fn minimal_config(root: &Path) -> String {
        format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"0.0.0.0:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(root)
        )
    }

    /// A valid config with extra text placed before `[[servers]]`.
    fn config_with_before(root: &Path, before: &str) -> String {
        format!(
            "config_version = 1\n{}\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            before,
            path_tq(root)
        )
    }

    /// A valid config with extra text placed inside the `[[servers]]` block.
    fn config_with_server_extra(root: &Path, extra: &str) -> String {
        format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n{}\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            extra,
            path_tq(root)
        )
    }

    /// A valid config with extra text placed inside its single route.
    fn config_with_route_extra(root: &Path, extra: &str) -> String {
        format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n{}\n",
            path_tq(root),
            extra
        )
    }

    /// A config with one TLS server block; `tls_block` is the body of
    /// `[servers.tls]`.
    fn config_with_tls(root: &Path, tls_block: &str) -> String {
        format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8443\"]\nserver_names = [\"localhost\"]\n\n[servers.tls]\n{}\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            tls_block,
            path_tq(root)
        )
    }

    fn expect_error(text: &str, base: &Path) -> ConfigError {
        match parse_config_str_with_base(text, base) {
            Ok(_) => panic!("expected a configuration error, but parsing succeeded"),
            Err(err) => err,
        }
    }

    fn parse_ok(text: &str, base: &Path) -> (Arc<Config>, Vec<String>) {
        match parse_config_str_with_base(text, base) {
            Ok(parsed) => parsed,
            Err(err) => panic!("expected a valid configuration, got:\n{err}"),
        }
    }

    fn location(err: &ConfigError) -> &str {
        err.location.as_deref().unwrap_or("")
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(not(unix))]
    fn set_mode(path: &Path, mode: u32) {
        let _ = (path, mode);
    }

    /// Copy a certificate and key from the TLS fixtures into `dir`, with the
    /// key restricted to the owner (0600) so no permission warning fires.
    fn copy_tls_fixture(dir: &Path, cert_name: &str, key_name: &str) -> (PathBuf, PathBuf) {
        fs::create_dir_all(dir).unwrap();
        let cert = dir.join(cert_name);
        let key = dir.join(key_name);
        fs::copy(fixture_path(cert_name), &cert).unwrap();
        fs::copy(fixture_path(key_name), &key).unwrap();
        set_mode(&cert, 0o644);
        set_mode(&key, 0o600);
        (cert, key)
    }

    fn header_set_value<'a>(ops: &'a HeaderOps, name: &str) -> Option<&'a str> {
        ops.set
            .iter()
            .find(|(header, _)| header.as_str() == name)
            .and_then(|(_, value)| value.to_str().ok())
    }

    // -----------------------------------------------------------------------
    // Defaults and the reference example
    // -----------------------------------------------------------------------

    #[test]
    fn minimal_config_applies_all_defaults() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (config, warnings) = parse_ok(&minimal_config(&root), dir.path());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        assert_eq!(config.runtime.worker_threads, WorkerThreads::Auto);
        assert_eq!(config.runtime.shutdown_timeout, Duration::from_secs(30));

        assert_eq!(config.http.unknown_host, UnknownHost::Default);
        assert!(config.http.trusted_proxies.is_empty());
        assert!(config.http.server_header);
        assert!(config.http.mime_types.is_empty());

        assert_eq!(
            config.limits,
            Limits {
                max_connections: 10_000,
                max_header_bytes: 16 * 1024,
                max_headers: 100,
                max_body_size: 1024 * 1024,
            }
        );
        assert_eq!(
            config.timeouts,
            Timeouts {
                header_read: Duration::from_secs(10),
                body_read: Duration::from_secs(30),
                write: Duration::from_secs(30),
                keep_alive_idle: Duration::from_secs(60),
                tls_handshake: Duration::from_secs(10),
            }
        );
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.format, LogFormat::Json);
        assert!(config.logging.access_log);
        assert!(config.admin.enabled);
        assert_eq!(
            config.admin.listen,
            "127.0.0.1:9090".parse::<SocketAddr>().unwrap()
        );
        assert!(config.upstreams.is_empty());

        assert_eq!(config.servers.len(), 1);
        let server = &config.servers[0];
        assert_eq!(
            server.listen,
            vec!["0.0.0.0:8080".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(server.server_names, vec!["localhost".to_string()]);
        assert!(!server.redirect_to_https);
        assert!(server.tls.is_none());
        assert!(server.headers.is_empty());
        assert_eq!(server.routes.len(), 1);

        let route = &server.routes[0];
        assert_eq!(route.path_prefix, "/");
        match &route.action {
            RouteAction::Static { root: actual } => {
                assert_eq!(actual, &fs::canonicalize(&root).unwrap());
                assert!(actual.is_absolute());
            }
            other => panic!("expected static action, got {other:?}"),
        }
        assert_eq!(route.index, vec!["index.html".to_string()]);
        assert_eq!(route.fallback, None);
        assert!(!route.allow_dotfiles);
        assert!(route.deny_paths.is_empty());
        assert!(route.allow_ips.is_empty());
        assert!(route.deny_ips.is_empty());
        assert_eq!(route.max_body_size, 1024 * 1024);
        assert_eq!(route.body_read_timeout, Duration::from_secs(30));
        assert_eq!(route.response_timeout, None);
        assert!(route.headers.is_empty());
    }

    #[test]
    fn full_reference_example_parses() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("www/site");
        let admin = dir.path().join("www/admin");
        let assets = dir.path().join("www/example/assets");
        fs::create_dir_all(&site).unwrap();
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(&assets).unwrap();
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");

        let text = format!(
            r#"
config_version = 1

[runtime]
worker_threads = "auto"
shutdown_timeout = "30s"

[http]
unknown_host = "reject"
trusted_proxies = ["10.0.0.0/8"]
server_header = false

[http.mime_types]
wasm = "application/wasm"

[limits]
max_connections = 10000
max_header_bytes = "16KiB"
max_headers = 100
max_body_size = "1MiB"

[timeouts]
header_read = "10s"
body_read = "30s"
write = "30s"
keep_alive_idle = "60s"
tls_handshake = "10s"

[logging]
level = "info"
format = "json"
access_log = true

[admin]
enabled = true
listen = "127.0.0.1:9090"

[[upstreams]]
name = "api"
targets = ["127.0.0.1:3000"]
connect_timeout = "3s"
response_timeout = "30s"
idle_timeout = "60s"
max_retries = 1
max_idle_connections = 32

[[servers]]
listen = ["0.0.0.0:80", "[::]:80"]
server_names = ["example.com"]
redirect_to_https = true

[[servers]]
listen = ["0.0.0.0:443", "[::]:443"]
server_names = ["example.com"]

[servers.tls]
cert = {cert}
key = {key}
min_version = "1.2"

[servers.headers]
set = {{ "Strict-Transport-Security" = "max-age=31536000", "X-Content-Type-Options" = "nosniff" }}

[[servers.routes]]
path_prefix = "/api"
proxy = "api"

[[servers.routes]]
path_prefix = "/api/upload"
proxy = "api"
max_body_size = "50MiB"
body_read_timeout = "120s"
response_timeout = "120s"

[[servers.routes]]
path_prefix = "/admin"
root = {admin_root}
allow_ips = ["192.168.1.0/24"]

[[servers.routes]]
path_prefix = "/assets"
root = {assets_root}
headers = {{ set = {{ "Cache-Control" = "public, max-age=31536000, immutable" }} }}

[[servers.routes]]
path_prefix = "/"
root = {site_root}
index = ["index.html"]
fallback = "/index.html"
deny_paths = ["*.bak", "*.env"]
"#,
            cert = path_tq(&cert),
            key = path_tq(&key),
            admin_root = path_tq(&admin),
            assets_root = path_tq(&assets),
            site_root = path_tq(&site),
        );

        let (config, warnings) = parse_ok(&text, dir.path());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        assert_eq!(config.runtime.worker_threads, WorkerThreads::Auto);
        assert_eq!(config.runtime.shutdown_timeout, Duration::from_secs(30));
        assert_eq!(config.http.unknown_host, UnknownHost::Reject);
        assert_eq!(
            config.http.trusted_proxies,
            vec!["10.0.0.0/8".parse::<IpNet>().unwrap()]
        );
        assert!(!config.http.server_header);
        assert_eq!(
            config.http.mime_types.get("wasm").map(String::as_str),
            Some("application/wasm")
        );
        assert_eq!(config.limits.max_connections, 10_000);
        assert_eq!(config.limits.max_header_bytes, 16 * 1024);
        assert_eq!(config.limits.max_headers, 100);
        assert_eq!(config.limits.max_body_size, 1024 * 1024);
        assert_eq!(config.timeouts.header_read, Duration::from_secs(10));
        assert_eq!(config.timeouts.body_read, Duration::from_secs(30));
        assert_eq!(config.timeouts.write, Duration::from_secs(30));
        assert_eq!(config.timeouts.keep_alive_idle, Duration::from_secs(60));
        assert_eq!(config.timeouts.tls_handshake, Duration::from_secs(10));
        assert_eq!(config.logging.level, LogLevel::Info);
        assert_eq!(config.logging.format, LogFormat::Json);
        assert!(config.logging.access_log);
        assert!(config.admin.enabled);
        assert_eq!(
            config.admin.listen,
            "127.0.0.1:9090".parse::<SocketAddr>().unwrap()
        );

        assert_eq!(config.upstreams.len(), 1);
        let upstream = config.upstream("api").expect("api upstream");
        assert_eq!(
            upstream.target,
            "127.0.0.1:3000".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(upstream.connect_timeout, Duration::from_secs(3));
        assert_eq!(upstream.response_timeout, Duration::from_secs(30));
        assert_eq!(upstream.idle_timeout, Duration::from_secs(60));
        assert_eq!(upstream.max_retries, 1);
        assert_eq!(upstream.max_idle_connections, 32);

        assert_eq!(config.servers.len(), 2);

        let redirect_server = &config.servers[0];
        assert_eq!(
            redirect_server.listen,
            vec![
                "0.0.0.0:80".parse::<SocketAddr>().unwrap(),
                "[::]:80".parse::<SocketAddr>().unwrap()
            ]
        );
        assert_eq!(
            redirect_server.server_names,
            vec!["example.com".to_string()]
        );
        assert!(redirect_server.redirect_to_https);
        assert!(redirect_server.tls.is_none());
        assert!(redirect_server.headers.is_empty());
        assert!(redirect_server.routes.is_empty());

        let tls_server = &config.servers[1];
        assert_eq!(
            tls_server.listen,
            vec![
                "0.0.0.0:443".parse::<SocketAddr>().unwrap(),
                "[::]:443".parse::<SocketAddr>().unwrap()
            ]
        );
        assert!(!tls_server.redirect_to_https);
        let tls = tls_server.tls.as_ref().expect("TLS config");
        assert_eq!(tls.cert, cert);
        assert_eq!(tls.key, key);
        assert_eq!(tls.min_version, TlsMinVersion::Tls12);
        assert_eq!(
            header_set_value(&tls_server.headers, "strict-transport-security"),
            Some("max-age=31536000")
        );
        assert_eq!(
            header_set_value(&tls_server.headers, "x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(tls_server.headers.set.len(), 2);
        assert!(tls_server.headers.remove.is_empty());
        assert_eq!(tls_server.routes.len(), 5);

        let api_route = &tls_server.routes[0];
        assert_eq!(api_route.path_prefix, "/api");
        match &api_route.action {
            RouteAction::Proxy {
                upstream: route_upstream,
            } => {
                assert!(Arc::ptr_eq(route_upstream, config.upstream("api").unwrap()));
                assert_eq!(route_upstream.name, "api");
            }
            other => panic!("expected proxy action, got {other:?}"),
        }
        assert_eq!(api_route.index, vec!["index.html".to_string()]);
        assert_eq!(api_route.fallback, None);
        assert_eq!(api_route.max_body_size, 1024 * 1024);
        assert_eq!(api_route.body_read_timeout, Duration::from_secs(30));
        assert_eq!(api_route.response_timeout, None);
        assert!(api_route.headers.is_empty());

        let upload_route = &tls_server.routes[1];
        assert_eq!(upload_route.path_prefix, "/api/upload");
        assert_eq!(upload_route.max_body_size, 50 * 1024 * 1024);
        assert_eq!(upload_route.body_read_timeout, Duration::from_secs(120));
        assert_eq!(
            upload_route.response_timeout,
            Some(Duration::from_secs(120))
        );
        match &upload_route.action {
            RouteAction::Proxy { upstream } => assert_eq!(upstream.name, "api"),
            other => panic!("expected proxy action, got {other:?}"),
        }

        let admin_route = &tls_server.routes[2];
        assert_eq!(admin_route.path_prefix, "/admin");
        match &admin_route.action {
            RouteAction::Static { root } => {
                assert_eq!(root, &fs::canonicalize(&admin).unwrap())
            }
            other => panic!("expected static action, got {other:?}"),
        }
        assert_eq!(
            admin_route.allow_ips,
            vec!["192.168.1.0/24".parse::<IpNet>().unwrap()]
        );
        assert!(admin_route.deny_ips.is_empty());

        let assets_route = &tls_server.routes[3];
        assert_eq!(assets_route.path_prefix, "/assets");
        match &assets_route.action {
            RouteAction::Static { root } => {
                assert_eq!(root, &fs::canonicalize(&assets).unwrap())
            }
            other => panic!("expected static action, got {other:?}"),
        }
        assert_eq!(
            header_set_value(&assets_route.headers, "cache-control"),
            Some("public, max-age=31536000, immutable")
        );

        let root_route = &tls_server.routes[4];
        assert_eq!(root_route.path_prefix, "/");
        match &root_route.action {
            RouteAction::Static { root } => {
                assert_eq!(root, &fs::canonicalize(&site).unwrap())
            }
            other => panic!("expected static action, got {other:?}"),
        }
        assert_eq!(root_route.index, vec!["index.html".to_string()]);
        assert_eq!(root_route.fallback, Some("/index.html".to_string()));
        assert_eq!(
            root_route.deny_paths,
            vec!["*.bak".to_string(), "*.env".to_string()]
        );
        assert!(!root_route.allow_dotfiles);
    }

    // -----------------------------------------------------------------------
    // TOML errors: unknown keys, syntax, types
    // -----------------------------------------------------------------------

    #[test]
    fn unknown_keys_are_rejected_with_line_and_column() {
        let dir = site_dir();
        let root = dir.path().join("site");

        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\nbogus = 1\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        let loc = location(&err);
        assert!(loc.contains("line 10"), "location was {loc:?}");
        assert!(loc.contains("column"), "location was {loc:?}");
        assert!(
            err.problem.to_lowercase().contains("unknown field"),
            "problem was {:?}",
            err.problem
        );
        assert!(!err.fix.is_empty());

        // A misspelled section key.
        let text = format!(
            "config_version = 1\n[limits]\nmax_connections = 100\nbogus = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        let loc = location(&err);
        assert!(loc.contains("line 4"), "location was {loc:?}");
        assert!(loc.contains("column"), "location was {loc:?}");
        assert!(err.problem.to_lowercase().contains("unknown field"));

        // A top-level unknown key.
        let err = expect_error("config_version = 1\nbogus = true\n", dir.path());
        let loc = location(&err);
        assert!(loc.contains("line 2"), "location was {loc:?}");
        assert!(err.problem.to_lowercase().contains("unknown field"));
    }

    #[test]
    fn load_config_reports_the_file_name_and_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nero.toml");
        fs::write(&path, "config_version = 1\nbogus = true\n").unwrap();
        let err = load_config(&path).unwrap_err();
        let loc = location(&err);
        assert!(loc.starts_with("nero.toml:"), "location was {loc:?}");
        assert!(loc.contains(":2:"), "location was {loc:?}");
        assert!(err.problem.to_lowercase().contains("unknown field"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn toml_syntax_and_type_errors_report_line_and_column() {
        let err = expect_error(
            "config_version = 1\n[limits\nmax_connections = 1\n",
            Path::new("."),
        );
        let loc = location(&err);
        assert!(loc.contains("line "), "location was {loc:?}");
        assert!(loc.contains("column"), "location was {loc:?}");
        assert!(!err.fix.is_empty());

        let err = expect_error(
            "config_version = 1\n[limits]\nmax_connections = \"many\"\n",
            Path::new("."),
        );
        let loc = location(&err);
        assert!(loc.contains("line 3"), "location was {loc:?}");
        assert!(loc.contains("column"), "location was {loc:?}");
        assert!(
            err.problem.to_lowercase().contains("invalid type"),
            "problem was {:?}",
            err.problem
        );
        assert!(err.fix.to_lowercase().contains("type"));

        let err = expect_error("config_version = \"one\"\n", Path::new("."));
        let loc = location(&err);
        assert!(loc.contains("line 1"), "location was {loc:?}");
        assert!(err.problem.to_lowercase().contains("invalid type"));
    }

    #[test]
    fn config_version_is_required_and_must_be_one() {
        let err = expect_error("servers = []\n", Path::new("."));
        assert_eq!(location(&err), "config_version");
        assert!(err
            .problem
            .contains("missing required option `config_version`"));
        assert!(err.fix.contains("config_version = 1"));

        for version in [0, 2, 99] {
            let text = format!("config_version = {version}\nservers = []\n");
            let err = expect_error(&text, Path::new("."));
            assert_eq!(location(&err), "config_version");
            assert!(
                err.problem.contains("unsupported config_version"),
                "problem was {:?}",
                err.problem
            );
            assert!(err.problem.contains(&version.to_string()));
            assert!(!err.fix.is_empty());
        }
    }

    #[test]
    fn errors_display_location_problem_and_fix() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let err = expect_error(&config_with_route_extra(&root, "not_a_key = 1"), dir.path());
        let rendered = err.to_string();
        assert!(rendered.starts_with("error: "), "rendered: {rendered}");
        if let Some(loc) = &err.location {
            assert!(
                rendered.contains(&format!("error: {loc}: ")),
                "rendered: {rendered}"
            );
        }
        assert!(
            rendered.contains(&format!("\n  fix: {}", err.fix)),
            "rendered: {rendered}"
        );
    }

    // -----------------------------------------------------------------------
    // Durations and sizes
    // -----------------------------------------------------------------------

    #[test]
    fn duration_and_size_units_convert_correctly() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let before = "[runtime]\nshutdown_timeout = \"500ms\"\n\n[timeouts]\nheader_read = \"1h\"\nbody_read = \"2m\"\nwrite = \"1500ms\"\nkeep_alive_idle = \"90s\"\ntls_handshake = \"250ms\"\n\n[limits]\nmax_header_bytes = \"512B\"\nmax_body_size = \"2MiB\"\n";
        let (config, _) = parse_ok(&config_with_before(&root, before.trim_end()), dir.path());
        assert_eq!(config.runtime.shutdown_timeout, Duration::from_millis(500));
        assert_eq!(config.timeouts.header_read, Duration::from_secs(3600));
        assert_eq!(config.timeouts.body_read, Duration::from_secs(120));
        assert_eq!(config.timeouts.write, Duration::from_millis(1500));
        assert_eq!(config.timeouts.keep_alive_idle, Duration::from_secs(90));
        assert_eq!(config.timeouts.tls_handshake, Duration::from_millis(250));
        assert_eq!(config.limits.max_header_bytes, 512);
        assert_eq!(config.limits.max_body_size, 2 * 1024 * 1024);
    }

    #[test]
    fn invalid_global_durations_are_rejected_with_field_locations() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let cases = [
            ("[timeouts]\nheader_read = \"10\"", "timeouts.header_read"),
            ("[timeouts]\nbody_read = \"10x\"", "timeouts.body_read"),
            ("[timeouts]\nwrite = \"0s\"", "timeouts.write"),
            (
                "[timeouts]\nkeep_alive_idle = \"-5s\"",
                "timeouts.keep_alive_idle",
            ),
            (
                "[timeouts]\ntls_handshake = \"1.5s\"",
                "timeouts.tls_handshake",
            ),
            (
                "[runtime]\nshutdown_timeout = \"5\"",
                "runtime.shutdown_timeout",
            ),
        ];
        for (before, expected) in cases {
            let text = config_with_before(&root, before);
            let err = expect_error(&text, dir.path());
            assert_eq!(location(&err), expected, "problem was {:?}", err.problem);
            assert!(!err.problem.is_empty());
            assert!(
                err.fix.to_lowercase().contains("duration"),
                "fix was {:?}",
                err.fix
            );
        }
        // Zero durations get a specific message.
        let err = expect_error(
            &config_with_before(&root, "[timeouts]\nwrite = \"0s\""),
            dir.path(),
        );
        assert_eq!(err.problem, "duration \"0s\" must be greater than zero");
    }

    #[test]
    fn invalid_upstream_and_route_durations_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");

        for (field, value) in [
            ("connect_timeout", "1x"),
            ("response_timeout", "0s"),
            ("idle_timeout", "60"),
        ] {
            let before = format!(
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\n{field} = \"{value}\""
            );
            let text = config_with_before(&root, &before);
            let err = expect_error(&text, dir.path());
            assert_eq!(
                location(&err),
                format!("upstreams[0].{field}"),
                "problem was {:?}",
                err.problem
            );
            assert!(err.fix.to_lowercase().contains("duration"));
        }

        for (field, value) in [("body_read_timeout", "0s"), ("response_timeout", "bad")] {
            let extra = format!("{field} = \"{value}\"");
            let text = config_with_route_extra(&root, &extra);
            let err = expect_error(&text, dir.path());
            assert_eq!(
                location(&err),
                format!("servers[0].routes[0].{field}"),
                "problem was {:?}",
                err.problem
            );
            assert!(err.fix.to_lowercase().contains("duration"));
        }
    }

    #[test]
    fn invalid_sizes_are_rejected_with_field_locations() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let cases = [
            (
                "[limits]\nmax_header_bytes = \"16KB\"",
                "limits.max_header_bytes",
            ),
            (
                "[limits]\nmax_header_bytes = \"0B\"",
                "limits.max_header_bytes",
            ),
            ("[limits]\nmax_body_size = \"1TiB\"", "limits.max_body_size"),
            (
                "[limits]\nmax_body_size = \"1.5MiB\"",
                "limits.max_body_size",
            ),
            (
                "[limits]\nmax_body_size = \"99999999999999999999GiB\"",
                "limits.max_body_size",
            ),
        ];
        for (before, expected) in cases {
            let text = config_with_before(&root, before);
            let err = expect_error(&text, dir.path());
            assert_eq!(location(&err), expected, "problem was {:?}", err.problem);
            assert!(!err.problem.is_empty());
            assert!(
                err.fix.to_lowercase().contains("size"),
                "fix was {:?}",
                err.fix
            );
        }

        let err = expect_error(
            &config_with_route_extra(&root, "max_body_size = \"0B\""),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].routes[0].max_body_size");
        assert_eq!(err.problem, "size \"0B\" must be greater than zero");
    }

    #[test]
    fn compression_is_parsed_and_checked() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let parse = |options: &str| {
            let text = config_with_before(&root, &format!("[compression]\n{options}"));
            parse_config_str_with_base(&text, dir.path())
        };
        let compression = |options: &str| parse(options).unwrap().0.compression.clone();
        assert_eq!(compression(""), None);
        assert_eq!(compression("enabled = false\nlevel = 1"), None);
        let defaults = compression("enabled = true").unwrap();
        assert_eq!((defaults.min_size, defaults.level), (1024, 5));
        assert!(defaults.types.iter().any(|name| name == "application/json"));
        let custom = "enabled = true\nmin_size = \"2KiB\"\nlevel = 9\ntypes = [\"text/x-y\"]";
        assert_eq!(
            compression(custom),
            Some(Compression {
                min_size: 2048,
                level: 9,
                types: vec!["text/x-y".to_string()],
            })
        );
        for (options, expected) in [
            ("level = 0", "compression.level"),
            ("level = 10", "compression.level"),
            ("min_size = \"255B\"", "compression.min_size"),
            ("min_size = \"many\"", "compression.min_size"),
            ("types = [\"text/html\", \"text\"]", "compression.types[1]"),
            ("types = [\"text/*\"]", "compression.types[0]"),
            (
                "types = [\"text/html; charset=utf-8\"]",
                "compression.types[0]",
            ),
        ] {
            let err = parse(options).unwrap_err();
            assert_eq!(location(&err), expected, "{options}");
            assert!(!err.fix.is_empty());
        }
    }

    #[test]
    fn rate_limits_are_parsed_and_checked() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let parse = |extra: &str| {
            parse_config_str_with_base(&config_with_route_extra(&root, extra), dir.path())
        };
        let limit = |extra: &str| {
            let (config, _) = parse(extra).unwrap();
            let route = &config.servers[0].routes[0];
            route.rate_limit.as_ref().map(|limiter| limiter.limit())
        };
        assert_eq!(limit(""), None);
        assert_eq!(
            limit("rate_limit = { requests_per_second = 5, burst = 10 }"),
            Some(RateLimit {
                requests_per_second: 5,
                burst: 10
            })
        );
        let cases = [
            ("{ burst = 10 }", "requests_per_second"),
            ("{ requests_per_second = 5 }", "burst"),
            (
                "{ requests_per_second = 0, burst = 1 }",
                "requests_per_second",
            ),
            ("{ requests_per_second = 1, burst = 0 }", "burst"),
            ("{ requests_per_second = 1, burst = 1000001 }", "burst"),
        ];
        for (value, field) in cases {
            let err = parse(&format!("rate_limit = {value}")).unwrap_err();
            let expected = format!("servers[0].routes[0].rate_limit.{field}");
            assert_eq!(location(&err), expected, "{value}");
            assert!(err.fix.contains(field), "{:?}", err.fix);
        }
        let unknown = "rate_limit = { requests_per_second = 1, burst = 1, per = \"minute\" }";
        assert!(parse(unknown)
            .unwrap_err()
            .problem
            .contains("unknown field"));
        assert!(parse("rate_limit = 5").is_err());
    }

    #[test]
    fn integer_limits_are_range_checked() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let cases = [
            ("[limits]\nmax_connections = 0", "limits.max_connections"),
            ("[limits]\nmax_connections = -5", "limits.max_connections"),
            ("[limits]\nmax_headers = 0", "limits.max_headers"),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nmax_retries = -1",
                "upstreams[0].max_retries",
            ),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nmax_idle_connections = -1",
                "upstreams[0].max_idle_connections",
            ),
        ];
        for (before, expected) in cases {
            let text = config_with_before(&root, before);
            let err = expect_error(&text, dir.path());
            assert_eq!(location(&err), expected, "problem was {:?}", err.problem);
            assert!(
                err.problem.contains("whole number of at least"),
                "problem was {:?}",
                err.problem
            );
            assert!(!err.fix.is_empty());
        }

        // Zero is valid for these two.
        let before = "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nmax_retries = 0\nmax_idle_connections = 0";
        let (config, _) = parse_ok(&config_with_before(&root, before), dir.path());
        let upstream = config.upstream("api").unwrap();
        assert_eq!(upstream.max_retries, 0);
        assert_eq!(upstream.max_idle_connections, 0);
    }

    // -----------------------------------------------------------------------
    // P1 options from 0.2.0
    // -----------------------------------------------------------------------

    #[test]
    fn p1_global_and_upstream_options_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let cases = [
            ("[http2]\nenabled = true", "http2", "http2"),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nstrategy = \"round_robin\"",
                "upstreams[0].strategy",
                "strategy",
            ),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nmax_connections_per_target = 512",
                "upstreams[0].max_connections_per_target",
                "max_connections_per_target",
            ),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nmax_failures = 3",
                "upstreams[0].max_failures",
                "max_failures",
            ),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\nfail_timeout = \"10s\"",
                "upstreams[0].fail_timeout",
                "fail_timeout",
            ),
            (
                "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\n[upstreams.health_check]\npath = \"/health\"",
                "upstreams[0].health_check",
                "health_check",
            ),
        ];
        for (before, expected_location, option) in cases {
            let text = config_with_before(&root, before);
            let err = expect_error(&text, dir.path());
            assert_eq!(
                location(&err),
                expected_location,
                "problem was {:?}",
                err.problem
            );
            assert!(
                err.problem.contains("not supported in 0.1.0"),
                "problem was {:?}",
                err.problem
            );
            assert!(
                err.problem.contains("(planned for 0.2.0)"),
                "problem was {:?}",
                err.problem
            );
            assert!(
                err.problem.contains(&format!("`{option}`")),
                "problem was {:?}",
                err.problem
            );
            assert!(err.fix.contains("0.2.0"), "fix was {:?}", err.fix);
        }
    }

    #[test]
    fn p1_route_options_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let cases = [
            (
                "strip_prefix = true",
                "servers[0].routes[0].strip_prefix",
                "strip_prefix",
            ),
            (
                "proxy_headers = { \"X-Forwarded-Host\" = \"$host\" }",
                "servers[0].routes[0].proxy_headers",
                "proxy_headers",
            ),
            (
                "precompressed = true",
                "servers[0].routes[0].precompressed",
                "precompressed",
            ),
            (
                "redirect = { to = \"https://example.com\", status = 308, preserve_path = true }",
                "servers[0].routes[0].redirect",
                "redirect",
            ),
        ];
        for (extra, expected_location, option) in cases {
            let text = config_with_route_extra(&root, extra);
            let err = expect_error(&text, dir.path());
            assert_eq!(
                location(&err),
                expected_location,
                "problem was {:?}",
                err.problem
            );
            assert!(
                err.problem.contains("not supported in 0.1.0"),
                "problem was {:?}",
                err.problem
            );
            assert!(
                err.problem.contains("(planned for 0.2.0)"),
                "problem was {:?}",
                err.problem
            );
            assert!(
                err.problem.contains(&format!("`{option}`")),
                "problem was {:?}",
                err.problem
            );
            assert!(err.fix.contains("0.2.0"), "fix was {:?}", err.fix);
        }
    }

    #[test]
    fn multiple_upstream_targets_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let before =
            "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\", \"127.0.0.1:3001\"]";
        let err = expect_error(&config_with_before(&root, before), dir.path());
        assert_eq!(location(&err), "upstreams[0].targets");
        assert!(err.problem.contains("multiple upstream targets"));
        assert!(err.problem.contains("not supported in 0.1.0"));
        assert!(err.problem.contains("(planned for 0.2.0)"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn wildcard_server_names_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"example.com\", \"*.example.com\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].server_names[1]");
        assert!(err.problem.contains("wildcard server name"));
        assert!(err.problem.contains("not supported in 0.1.0"));
        assert!(err.problem.contains("(planned for 0.2.0)"));
        assert!(!err.fix.is_empty());
    }

    // -----------------------------------------------------------------------
    // Upstreams and route actions
    // -----------------------------------------------------------------------

    #[test]
    fn routes_require_exactly_one_action() {
        let dir = site_dir();
        let root = dir.path().join("site");

        let text = "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0]");
        assert!(err.problem.contains("no action"));
        assert!(err.fix.contains("root"));
        assert!(err.fix.contains("proxy"));

        let text = format!(
            "config_version = 1\n\n[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\nproxy = \"api\"\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0]");
        assert!(err.problem.contains("both `root` and `proxy`"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn undefined_upstream_is_rejected() {
        let dir = site_dir();

        let text = "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/api\"\nproxy = \"missing\"\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].proxy");
        assert!(err.problem.contains("undefined upstream \"missing\""));
        assert!(err.fix.contains("upstreams"));
        assert!(err.fix.contains("missing"));

        // Another upstream exists, but not the referenced one.
        let text = "config_version = 1\n\n[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/api\"\nproxy = \"missing\"\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].proxy");
        assert!(err.problem.contains("undefined upstream \"missing\""));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn upstream_targets_and_names_are_validated() {
        let dir = site_dir();

        // Host names are not resolved.
        let text =
            "config_version = 1\n\n[[upstreams]]\nname = \"api\"\ntargets = [\"localhost:3000\"]\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "upstreams[0].targets[0]");
        assert!(err.problem.contains("invalid upstream target"));
        assert!(err.problem.contains("localhost:3000"));
        assert!(err.fix.contains("use an IP address and port"));

        // Port 0 is not a connectable target.
        let text =
            "config_version = 1\n\n[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:0\"]\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "upstreams[0].targets[0]");
        assert!(err.problem.contains("port 0"));
        assert!(!err.fix.is_empty());

        // Empty target list.
        let text = "config_version = 1\n\n[[upstreams]]\nname = \"api\"\ntargets = []\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "upstreams[0].targets");
        assert!(err.problem.contains("must list one target"));
        assert!(!err.fix.is_empty());

        // Missing name.
        let text = "config_version = 1\n\n[[upstreams]]\ntargets = [\"127.0.0.1:3000\"]\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "upstreams[0].name");
        assert!(err.problem.contains("missing required option `name`"));
        assert!(!err.fix.is_empty());

        // Empty name.
        let text =
            "config_version = 1\n\n[[upstreams]]\nname = \"\"\ntargets = [\"127.0.0.1:3000\"]\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "upstreams[0].name");
        assert!(err.problem.contains("must not be empty"));
    }

    #[test]
    fn upstream_defaults_and_ipv6_target() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let before = "[[upstreams]]\nname = \"api\"\ntargets = [\"[::1]:3000\"]";
        let (config, _) = parse_ok(&config_with_before(&root, before), dir.path());
        let upstream = config.upstream("api").unwrap();
        assert_eq!(upstream.target, "[::1]:3000".parse::<SocketAddr>().unwrap());
        assert_eq!(upstream.connect_timeout, Duration::from_secs(3));
        assert_eq!(upstream.response_timeout, Duration::from_secs(30));
        assert_eq!(upstream.idle_timeout, Duration::from_secs(60));
        assert_eq!(upstream.max_retries, 1);
        assert_eq!(upstream.max_idle_connections, 32);
    }

    #[test]
    fn duplicate_upstream_names_are_rejected() {
        let dir = site_dir();
        let before = "[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\n\n[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3001\"]";
        let err = expect_error(&format!("config_version = 1\n{}\n", before), dir.path());
        assert_eq!(location(&err), "upstreams[1].name");
        assert!(err.problem.contains("duplicate upstream name \"api\""));
        assert!(err.problem.contains("upstreams[0]"));
        assert!(!err.fix.is_empty());
    }

    // -----------------------------------------------------------------------
    // Servers, listeners, and routes
    // -----------------------------------------------------------------------

    #[test]
    fn duplicate_server_names_within_a_server_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"example.com\", \"Example.COM\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].server_names[1]");
        assert!(err
            .problem
            .contains("duplicate server name \"example.com\""));
        assert!(err.problem.contains("servers[0].server_names[0]"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn duplicate_server_names_on_a_shared_listener_are_rejected() {
        let dir = site_dir();
        let text = r#"config_version = 1

[[servers]]
listen = ["127.0.0.1:8080", "127.0.0.1:8081"]
server_names = ["example.com"]

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["example.com"]
"#;
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[1].server_names[0]");
        assert!(err.problem.contains("already used by servers[0]"));
        assert!(err.problem.contains("127.0.0.1:8080"));
        assert!(!err.fix.is_empty());

        // The same name on disjoint listeners is fine.
        let text = r#"config_version = 1

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["example.com"]

[[servers]]
listen = ["127.0.0.1:8081"]
server_names = ["example.com"]
"#;
        let (config, warnings) = parse_ok(text, dir.path());
        assert!(warnings.is_empty());
        assert_eq!(config.servers.len(), 2);
    }

    #[test]
    fn listen_and_server_names_are_validated() {
        let dir = site_dir();
        let root = dir.path().join("site");

        // Host names cannot be listen addresses.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"localhost:8080\"]\nserver_names = [\"example.com\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].listen[0]");
        assert!(err.problem.contains("invalid listen address"));
        assert!(err.fix.contains("IP address and port"));

        // Empty listen list.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = []\nserver_names = [\"example.com\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].listen");
        assert!(err.problem.contains("at least one address"));

        // Missing listen list.
        let text = "config_version = 1\n\n[[servers]]\nserver_names = [\"example.com\"]\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].listen");
        assert!(err.problem.contains("missing required option `listen`"));

        // Invalid host names.
        for bad in [
            "bad name",
            "exa_mple.com",
            "-bad.com",
            "bad-.com",
            "example..com",
            "example.com.",
            "exa*mple.com",
        ] {
            let text = format!(
                "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [{}]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
                tq(bad),
                path_tq(&root)
            );
            let err = expect_error(&text, dir.path());
            // A wildcard gets the dedicated P1 message; other names are invalid.
            assert_eq!(location(&err), "servers[0].server_names[0]", "for {bad:?}");
            assert!(!err.problem.is_empty(), "for {bad:?}");
            assert!(!err.fix.is_empty(), "for {bad:?}");
        }

        // Empty server_names list.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = []\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].server_names");
        assert!(err.problem.contains("at least one host name"));

        // Missing server_names.
        let text = "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].server_names");
        assert!(err
            .problem
            .contains("missing required option `server_names`"));

        // Uppercase names are lowercased.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"Example.COM\", \"www.Example.com\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        let (config, _) = parse_ok(&text, dir.path());
        assert_eq!(
            config.servers[0].server_names,
            vec!["example.com".to_string(), "www.example.com".to_string()]
        );
    }

    #[test]
    fn path_prefixes_are_normalized_and_checked() {
        let dir = site_dir();
        let root = dir.path().join("site");

        // Trailing slashes are stripped; the root prefix stays "/".
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/api/\"\nroot = {}\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root),
            path_tq(&root)
        );
        let (config, _) = parse_ok(&text, dir.path());
        assert_eq!(config.servers[0].routes[0].path_prefix, "/api");
        assert_eq!(config.servers[0].routes[1].path_prefix, "/");

        // Duplicates after normalization.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/api\"\nroot = {}\n\n[[servers.routes]]\npath_prefix = \"/api/\"\nroot = {}\n",
            path_tq(&root),
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[1].path_prefix");
        assert!(err.problem.contains("duplicate path_prefix \"/api\""));
        assert!(err.problem.contains("servers[0].routes[0]"));
        assert!(!err.fix.is_empty());

        // Missing leading slash.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"api\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].path_prefix");
        assert!(err.problem.contains("must start with '/'"));
        assert!(!err.fix.is_empty());

        // Query and fragment characters are not allowed.
        for (raw_prefix, needle) in [("/api?x=1", "query"), ("/api#frag", "fragment")] {
            let text = format!(
                "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = {}\nroot = {}\n",
                tq(raw_prefix),
                path_tq(&root)
            );
            let err = expect_error(&text, dir.path());
            assert_eq!(location(&err), "servers[0].routes[0].path_prefix");
            assert!(
                err.problem.contains(needle),
                "for {raw_prefix:?}: {}",
                err.problem
            );
            assert!(!err.fix.is_empty());
        }

        // NUL bytes are not allowed (written as a TOML escape).
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/a\\u0000b\"\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].path_prefix");
        assert!(err.problem.contains("NUL"), "problem was {:?}", err.problem);

        // Missing path_prefix.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\nroot = {}\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].path_prefix");
        assert!(err
            .problem
            .contains("missing required option `path_prefix`"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn relative_root_resolves_against_base_dir() {
        let dir = site_dir();
        let text = "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = \"site\"\n";
        let (config, _) = parse_ok(text, dir.path());
        match &config.servers[0].routes[0].action {
            RouteAction::Static { root } => {
                assert!(root.is_absolute());
                assert_eq!(root, &fs::canonicalize(dir.path().join("site")).unwrap());
            }
            other => panic!("expected static action, got {other:?}"),
        }
    }

    #[test]
    fn parse_config_str_resolves_relative_paths_against_current_dir() {
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new()
            .prefix("nero-config-cwd-")
            .tempdir_in(&cwd)
            .unwrap();
        fs::create_dir_all(dir.path().join("site")).unwrap();
        let dir_name = dir
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let relative_root = format!("{dir_name}/site");
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            tq(&relative_root)
        );
        let (config, _) = parse_config_str(&text).expect("config should parse");
        match &config.servers[0].routes[0].action {
            RouteAction::Static { root } => {
                assert_eq!(root, &fs::canonicalize(dir.path().join("site")).unwrap())
            }
            other => panic!("expected static action, got {other:?}"),
        }
    }

    #[test]
    fn missing_and_unreadable_roots_are_rejected() {
        let dir = site_dir();

        // Nonexistent relative root.
        let text = "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = \"does-not-exist\"\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].root");
        assert!(
            err.problem.contains("does not exist"),
            "problem was {:?}",
            err.problem
        );
        assert!(
            err.problem.contains("does-not-exist"),
            "problem should include the resolved path: {:?}",
            err.problem
        );
        assert!(!err.fix.is_empty());

        // A root that is a file.
        let file = dir.path().join("not-a-dir.txt");
        fs::write(&file, "x").unwrap();
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&file)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].root");
        assert!(
            err.problem.contains("is not a directory"),
            "problem was {:?}",
            err.problem
        );
        assert!(!err.fix.is_empty());

        // Empty root.
        let text = "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = \"\"\n";
        let err = expect_error(text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].root");
        assert!(err.problem.contains("must not be empty"));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_root_is_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&root)
        );
        // 000 cannot be listed; 400 can be listed but cannot be traversed.
        for mode in [0o000, 0o400] {
            set_mode(&root, mode);
            // If permissions are not enforced for this user (for example root),
            // there is nothing to test.
            let enforced = fs::read_dir(&root).is_err() || fs::metadata(root.join(".")).is_err();
            let result = parse_config_str_with_base(&text, dir.path());
            set_mode(&root, 0o755);
            if !enforced {
                continue;
            }
            let err = result.expect_err("an unusable root must be rejected");
            assert_eq!(location(&err), "servers[0].routes[0].root");
            assert!(
                err.problem.contains("not readable") || err.problem.contains("not searchable"),
                "mode {mode:o}: problem was {:?}",
                err.problem
            );
            assert!(!err.fix.is_empty());
        }
    }

    #[test]
    fn global_and_upstream_settings_do_not_require_server_blocks() {
        let dir = site_dir();
        let (config, warnings) = parse_ok("config_version = 1\n", dir.path());
        assert!(warnings.is_empty());
        assert!(config.servers.is_empty());

        let text = "config_version = 1\n\n[limits]\nmax_connections = 5\n\n[[upstreams]]\nname = \"api\"\ntargets = [\"127.0.0.1:3000\"]\n";
        let (config, _) = parse_ok(text, dir.path());
        assert_eq!(config.limits.max_connections, 5);
        assert!(config.servers.is_empty());
        assert_eq!(config.upstreams.len(), 1);
    }

    #[test]
    fn index_and_fallback_entries_are_validated() {
        let dir = site_dir();
        let root = dir.path().join("site");

        for bad in ["a/b", "a\\b", "..", "a..b", "", "."] {
            let extra = format!("index = [{}]", tq(bad));
            let text = config_with_route_extra(&root, &extra);
            let err = expect_error(&text, dir.path());
            assert_eq!(
                location(&err),
                "servers[0].routes[0].index[0]",
                "for index {bad:?}: {}",
                err.problem
            );
            assert!(
                err.problem.contains("invalid index file name"),
                "for {bad:?}: {}",
                err.problem
            );
            assert!(!err.fix.is_empty());
        }

        // The location points at the offending entry.
        let extra = format!("index = [\"index.html\", {}]", tq("a/b"));
        let err = expect_error(&config_with_route_extra(&root, &extra), dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].index[1]");

        let (config, _) = parse_ok(
            &config_with_route_extra(&root, "index = [\"home.html\", \"index.htm\"]"),
            dir.path(),
        );
        assert_eq!(
            config.servers[0].routes[0].index,
            vec!["home.html".to_string(), "index.htm".to_string()]
        );

        for bad in ["index.html", "/../etc/passwd", "/a?b", "/a#b", "/a\\b"] {
            let extra = format!("fallback = {}", tq(bad));
            let err = expect_error(&config_with_route_extra(&root, &extra), dir.path());
            assert_eq!(
                location(&err),
                "servers[0].routes[0].fallback",
                "for fallback {bad:?}: {}",
                err.problem
            );
            assert!(
                err.problem.contains("fallback"),
                "problem was {:?}",
                err.problem
            );
            assert!(!err.fix.is_empty());
        }

        // NUL byte in the fallback.
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\nfallback = \"/a\\u0000b\"\n",
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].routes[0].fallback");
        assert!(err.problem.contains("NUL"), "problem was {:?}", err.problem);

        let (config, _) = parse_ok(
            &config_with_route_extra(&root, "fallback = \"/index.html\""),
            dir.path(),
        );
        assert_eq!(
            config.servers[0].routes[0].fallback,
            Some("/index.html".to_string())
        );
    }

    #[test]
    fn empty_deny_paths_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let err = expect_error(
            &config_with_route_extra(&root, "deny_paths = [\"*.bak\", \"\"]"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].routes[0].deny_paths[1]");
        assert!(err.problem.contains("invalid deny_paths pattern"));
        assert!(!err.fix.is_empty());

        let (config, _) = parse_ok(
            &config_with_route_extra(&root, "deny_paths = [\"*.bak\", \"/private/*\"]"),
            dir.path(),
        );
        assert_eq!(
            config.servers[0].routes[0].deny_paths,
            vec!["*.bak".to_string(), "/private/*".to_string()]
        );
    }

    #[test]
    fn route_limits_inherit_global_values_and_can_override_them() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let before = "[limits]\nmax_body_size = \"4MiB\"\n\n[timeouts]\nbody_read = \"45s\"";
        let text = format!(
            r#"config_version = 1

{}

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["localhost"]

[[servers.routes]]
path_prefix = "/inherit"
root = {}

[[servers.routes]]
path_prefix = "/override"
root = {}
max_body_size = "1GiB"
body_read_timeout = "5s"
response_timeout = "7s"
"#,
            before,
            path_tq(&root),
            path_tq(&root)
        );
        let (config, _) = parse_ok(&text, dir.path());
        let routes = &config.servers[0].routes;
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].max_body_size, 4 * 1024 * 1024);
        assert_eq!(routes[0].body_read_timeout, Duration::from_secs(45));
        assert_eq!(routes[0].response_timeout, None);
        assert_eq!(routes[1].max_body_size, 1024 * 1024 * 1024);
        assert_eq!(routes[1].body_read_timeout, Duration::from_secs(5));
        assert_eq!(routes[1].response_timeout, Some(Duration::from_secs(7)));
    }

    // -----------------------------------------------------------------------
    // CIDRs and headers
    // -----------------------------------------------------------------------

    #[test]
    fn invalid_cidrs_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");

        let text = config_with_before(
            &root,
            "[http]\ntrusted_proxies = [\"10.0.0.0/8\", \"10.0.0.0/33\"]",
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "http.trusted_proxies[1]");
        assert!(err.problem.contains("invalid CIDR"));
        assert!(err.fix.contains("CIDR"));
        assert!(!err.fix.is_empty());

        // A bare IP address is not CIDR notation.
        let err = expect_error(
            &config_with_before(&root, "[http]\ntrusted_proxies = [\"192.168.1.1\"]"),
            dir.path(),
        );
        assert_eq!(location(&err), "http.trusted_proxies[0]");
        assert!(err.problem.contains("invalid CIDR"));

        let err = expect_error(
            &config_with_route_extra(&root, "allow_ips = [\"not-a-cidr\"]"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].routes[0].allow_ips[0]");
        assert!(err.problem.contains("invalid CIDR"));

        let err = expect_error(
            &config_with_route_extra(&root, "deny_ips = [\"10.0.0.0/8\", \"10.0.0.0/33\"]"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].routes[0].deny_ips[1]");
        assert!(err.problem.contains("invalid CIDR"));
    }

    #[test]
    fn headers_are_validated_and_parsed() {
        let dir = site_dir();
        let root = dir.path().join("site");

        // Valid server-level set/remove.
        let extra = "[servers.headers]\nset = { \"X-Frame-Options\" = \"DENY\", \"X-Content-Type-Options\" = \"nosniff\" }\nremove = [\"X-Powered-By\"]";
        let (config, _) = parse_ok(&config_with_server_extra(&root, extra), dir.path());
        let headers = &config.servers[0].headers;
        assert_eq!(header_set_value(headers, "x-frame-options"), Some("DENY"));
        assert_eq!(
            header_set_value(headers, "x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(headers.set.len(), 2);
        assert_eq!(headers.remove.len(), 1);
        assert_eq!(headers.remove[0].as_str(), "x-powered-by");

        // Valid route-level set/remove.
        let extra =
            "headers = { set = { \"Cache-Control\" = \"no-store\" }, remove = [\"X-Debug\"] }";
        let (config, _) = parse_ok(&config_with_route_extra(&root, extra), dir.path());
        let route_headers = &config.servers[0].routes[0].headers;
        assert_eq!(
            header_set_value(route_headers, "cache-control"),
            Some("no-store")
        );
        assert_eq!(route_headers.remove.len(), 1);
        assert_eq!(route_headers.remove[0].as_str(), "x-debug");

        // Blocked headers can be neither set nor removed, at server or route level.
        let blocked_set = "[servers.headers]\nset = { \"Transfer-Encoding\" = \"chunked\" }";
        let err = expect_error(&config_with_server_extra(&root, blocked_set), dir.path());
        assert_eq!(location(&err), "servers[0].headers.set.Transfer-Encoding");
        assert!(err.problem.contains("cannot be changed"));
        assert!(err.fix.contains("hop-by-hop"));

        let blocked_remove = "[servers.headers]\nremove = [\"Host\"]";
        let err = expect_error(&config_with_server_extra(&root, blocked_remove), dir.path());
        assert_eq!(location(&err), "servers[0].headers.remove[0]");
        assert!(err.problem.contains("cannot be changed"));

        let err = expect_error(
            &config_with_server_extra(&root, "headers = { set = { \"Content-Length\" = \"12\" } }"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].headers.set.Content-Length");

        let err = expect_error(
            &config_with_route_extra(&root, "headers = { set = { \"Connection\" = \"close\" } }"),
            dir.path(),
        );
        assert_eq!(
            location(&err),
            "servers[0].routes[0].headers.set.Connection"
        );

        let err = expect_error(
            &config_with_route_extra(&root, "headers = { remove = [\"Keep-Alive\"] }"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].routes[0].headers.remove[0]");

        // Invalid header names and values.
        let err = expect_error(
            &config_with_server_extra(&root, "headers = { set = { \"Bad Header\" = \"value\" } }"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].headers.set.Bad Header");
        assert!(err.problem.contains("invalid header name"));
        assert!(!err.fix.is_empty());

        let err = expect_error(
            &config_with_server_extra(&root, "headers = { set = { \"X-Bad\" = \"bad\\nvalue\" } }"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].headers.set.X-Bad");
        assert!(err.problem.contains("invalid value"));
        assert!(!err.fix.is_empty());

        let err = expect_error(
            &config_with_server_extra(&root, "headers = { remove = [\"Bad Name\"] }"),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].headers.remove[0]");
        assert!(err.problem.contains("invalid header name"));
    }

    // -----------------------------------------------------------------------
    // TLS and listener consistency
    // -----------------------------------------------------------------------

    #[test]
    fn tls_validates_and_resolves_relative_paths() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");

        let text = config_with_tls(
            &root,
            "cert = \"certs/localhost.pem\"\nkey = \"certs/localhost.key\"",
        );
        let (config, warnings) = parse_ok(&text, dir.path());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let tls = config.servers[0].tls.as_ref().expect("TLS config");
        assert_eq!(tls.cert, cert);
        assert_eq!(tls.key, key);
        assert!(tls.cert.is_absolute());
        assert!(tls.key.is_absolute());
        assert_eq!(tls.min_version, TlsMinVersion::Tls12);

        // An explicit minimum version is honoured.
        let text = config_with_tls(
            &root,
            &format!(
                "cert = {}\nkey = {}\nmin_version = \"1.3\"",
                path_tq(&cert),
                path_tq(&key)
            ),
        );
        let (config, _) = parse_ok(&text, dir.path());
        assert_eq!(
            config.servers[0].tls.as_ref().unwrap().min_version,
            TlsMinVersion::Tls13
        );
    }

    #[test]
    fn tls_min_version_is_validated() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");
        let text = config_with_tls(
            &root,
            &format!(
                "cert = {}\nkey = {}\nmin_version = \"1.1\"",
                path_tq(&cert),
                path_tq(&key)
            ),
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].tls.min_version");
        assert!(err.problem.contains("invalid tls.min_version"));
        assert!(err.problem.contains("1.2"));
        assert!(err.problem.contains("1.3"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn tls_requires_cert_and_key() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");

        // An empty [servers.tls] table.
        let err = expect_error(&config_with_tls(&root, ""), dir.path());
        assert_eq!(location(&err), "servers[0].tls.cert");
        assert!(err.problem.contains("`cert` is missing"));
        assert!(!err.fix.is_empty());

        // cert without key.
        let err = expect_error(
            &config_with_tls(&root, &format!("cert = {}", path_tq(&cert))),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].tls.key");
        assert!(err.problem.contains("`key` is missing"));
        assert!(!err.fix.is_empty());

        // key without cert.
        let err = expect_error(
            &config_with_tls(&root, &format!("key = {}", path_tq(&key))),
            dir.path(),
        );
        assert_eq!(location(&err), "servers[0].tls.cert");
        assert!(err.problem.contains("`cert` is missing"));
    }

    #[test]
    fn mismatched_certificate_and_key_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let tls_dir = dir.path().join("certs");
        fs::create_dir_all(&tls_dir).unwrap();
        let cert = tls_dir.join("localhost.pem");
        let key = tls_dir.join("mismatched.key");
        fs::copy(fixture_path("localhost.pem"), &cert).unwrap();
        fs::copy(fixture_path("mismatched.key"), &key).unwrap();
        set_mode(&cert, 0o644);
        set_mode(&key, 0o600);

        let text = config_with_tls(
            &root,
            &format!("cert = {}\nkey = {}", path_tq(&cert), path_tq(&key)),
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].tls");
        assert!(!err.problem.is_empty());
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn missing_tls_files_are_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let tls_dir = dir.path().join("certs");
        let (cert, _key) = copy_tls_fixture(&tls_dir, "localhost.pem", "localhost.key");
        let missing_key = tls_dir.join("missing.key");
        let text = config_with_tls(
            &root,
            &format!("cert = {}\nkey = {}", path_tq(&cert), path_tq(&missing_key)),
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].tls");
        assert!(!err.problem.is_empty());
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn https_port_defaults_to_443_and_is_validated() {
        let dir = tempfile::tempdir().unwrap();
        let parse = |extra: &str| {
            let path = dir.path().join("nero.toml");
            std::fs::write(
                &path,
                format!("config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n{extra}\n"),
            )
            .unwrap();
            load_config(&path)
        };
        let port = |extra: &str| parse(extra).unwrap().0.servers[0].https_port;
        assert_eq!(port("redirect_to_https = true"), 443);
        assert_eq!(port("redirect_to_https = true\nhttps_port = 8443"), 8443);
        for bad in [
            "https_port = 8443",
            "redirect_to_https = true\nhttps_port = 0",
            "redirect_to_https = true\nhttps_port = 65536",
        ] {
            assert_eq!(location(&parse(bad).unwrap_err()), "servers[0].https_port");
        }
    }

    #[test]
    fn tls_with_redirect_to_https_is_rejected() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");
        let text = format!(
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8443\"]\nserver_names = [\"localhost\"]\nredirect_to_https = true\n\n[servers.tls]\ncert = {}\nkey = {}\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = {}\n",
            path_tq(&cert),
            path_tq(&key),
            path_tq(&root)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[0].redirect_to_https");
        assert!(err
            .problem
            .contains("both [servers.tls] and redirect_to_https = true"));
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn listeners_must_agree_on_tls() {
        let dir = site_dir();
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");

        // First server plain, second server TLS, same listen address.
        let text = format!(
            r#"config_version = 1

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["plain.example.com"]

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["tls.example.com"]

[servers.tls]
cert = {}
key = {}
"#,
            path_tq(&cert),
            path_tq(&key)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[1].tls");
        assert!(err.problem.contains("mixes TLS and non-TLS"));
        assert!(err.problem.contains("127.0.0.1:8080"));
        assert!(!err.fix.is_empty());

        // First server TLS, second server plain.
        let text = format!(
            r#"config_version = 1

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["tls.example.com"]

[servers.tls]
cert = {}
key = {}

[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["plain.example.com"]
"#,
            path_tq(&cert),
            path_tq(&key)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[1]");
        assert!(err.problem.contains("mixes TLS and non-TLS"));
        assert!(err.fix.contains("servers[1]"));
    }

    #[test]
    fn tls_listeners_must_agree_on_min_version() {
        let dir = site_dir();
        let (cert_a, key_a) = copy_tls_fixture(
            &dir.path().join("certs-a"),
            "localhost.pem",
            "localhost.key",
        );
        let (cert_b, key_b) = copy_tls_fixture(
            &dir.path().join("certs-b"),
            "other.test.pem",
            "other.test.key",
        );

        let text = format!(
            r#"config_version = 1

[[servers]]
listen = ["127.0.0.1:8443"]
server_names = ["first.example.com"]

[servers.tls]
cert = {}
key = {}
min_version = "1.2"

[[servers]]
listen = ["127.0.0.1:8443"]
server_names = ["second.example.com"]

[servers.tls]
cert = {}
key = {}
min_version = "1.3"
"#,
            path_tq(&cert_a),
            path_tq(&key_a),
            path_tq(&cert_b),
            path_tq(&key_b)
        );
        let err = expect_error(&text, dir.path());
        assert_eq!(location(&err), "servers[1].tls.min_version");
        assert!(err.problem.contains("conflicting TLS minimum versions"));
        assert!(err.problem.contains("1.2"));
        assert!(err.problem.contains("1.3"));
        assert!(!err.fix.is_empty());

        // Matching minimum versions on a shared listener are fine.
        let text = format!(
            r#"config_version = 1

[[servers]]
listen = ["127.0.0.1:8443"]
server_names = ["first.example.com"]

[servers.tls]
cert = {}
key = {}
min_version = "1.2"

[[servers]]
listen = ["127.0.0.1:8443"]
server_names = ["second.example.com"]

[servers.tls]
cert = {}
key = {}
min_version = "1.2"
"#,
            path_tq(&cert_a),
            path_tq(&key_a),
            path_tq(&cert_b),
            path_tq(&key_b)
        );
        let (config, warnings) = parse_ok(&text, dir.path());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(config.servers.len(), 2);
        assert!(config.servers[0].tls.is_some());
        assert!(config.servers[1].tls.is_some());
    }

    // -----------------------------------------------------------------------
    // Warnings
    // -----------------------------------------------------------------------

    #[test]
    fn secure_private_key_permissions_do_not_warn() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");
        let text = config_with_tls(
            &root,
            &format!("cert = {}\nkey = {}", path_tq(&cert), path_tq(&key)),
        );
        let (_, warnings) = parse_ok(&text, dir.path());
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn weak_private_key_permissions_produce_a_warning() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let (cert, key) =
            copy_tls_fixture(&dir.path().join("certs"), "localhost.pem", "localhost.key");
        set_mode(&key, 0o644);
        let text = config_with_tls(
            &root,
            &format!("cert = {}\nkey = {}", path_tq(&cert), path_tq(&key)),
        );
        let (_, warnings) = parse_ok(&text, dir.path());
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        let warning = &warnings[0];
        assert!(warning.contains("chmod 600"), "warning was {warning:?}");
        assert!(
            warning.contains(&key.display().to_string()),
            "warning was {warning:?}"
        );
        assert!(warning.to_lowercase().contains("readable"));
        assert!(
            !warning.starts_with("warning:"),
            "warnings must not carry a prefix: {warning:?}"
        );
    }

    #[test]
    fn non_loopback_admin_address_warns() {
        let dir = site_dir();
        let root = dir.path().join("site");
        let before = "[admin]\nlisten = \"0.0.0.0:9090\"";
        let (config, warnings) = parse_ok(&config_with_before(&root, before), dir.path());
        assert_eq!(
            config.admin.listen,
            "0.0.0.0:9090".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("loopback"));
        assert!(warnings[0].contains("0.0.0.0:9090"));
        assert!(!warnings[0].starts_with("warning:"));

        // The default loopback address does not warn.
        let (_, warnings) = parse_ok(
            &config_with_before(&root, "[admin]\nlisten = \"127.0.0.1:9090\""),
            dir.path(),
        );
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    // -----------------------------------------------------------------------
    // Admin, logging, runtime, HTTP, and MIME options
    // -----------------------------------------------------------------------

    #[test]
    fn admin_and_logging_values_are_validated() {
        let dir = site_dir();
        let root = dir.path().join("site");

        let err = expect_error(
            &config_with_before(&root, "[admin]\nlisten = \"localhost:9090\""),
            dir.path(),
        );
        assert_eq!(location(&err), "admin.listen");
        assert!(err.problem.contains("invalid admin listen address"));
        assert!(err.fix.contains("IP address and port"));

        let err = expect_error(
            &config_with_before(&root, "[logging]\nlevel = \"verbose\""),
            dir.path(),
        );
        assert_eq!(location(&err), "logging.level");
        assert!(err.problem.contains("invalid logging.level"));
        assert!(!err.fix.is_empty());

        let err = expect_error(
            &config_with_before(&root, "[logging]\nformat = \"xml\""),
            dir.path(),
        );
        assert_eq!(location(&err), "logging.format");
        assert!(err.problem.contains("invalid logging.format"));
        assert!(!err.fix.is_empty());

        let err = expect_error(
            &config_with_before(&root, "[http]\nunknown_host = \"drop\""),
            dir.path(),
        );
        assert_eq!(location(&err), "http.unknown_host");
        assert!(err.problem.contains("invalid http.unknown_host"));
        assert!(!err.fix.is_empty());

        // Valid non-default values are honoured.
        let before = "[logging]\nlevel = \"debug\"\nformat = \"text\"\naccess_log = false\n\n[http]\nunknown_host = \"reject\"\nserver_header = false\n\n[admin]\nenabled = false";
        let (config, warnings) = parse_ok(&config_with_before(&root, before), dir.path());
        assert!(warnings.is_empty());
        assert_eq!(config.logging.level, LogLevel::Debug);
        assert_eq!(config.logging.format, LogFormat::Text);
        assert!(!config.logging.access_log);
        assert_eq!(config.http.unknown_host, UnknownHost::Reject);
        assert!(!config.http.server_header);
        assert!(!config.admin.enabled);
    }

    #[test]
    fn worker_threads_accepts_auto_or_positive_integers() {
        let dir = site_dir();
        let root = dir.path().join("site");
        for (literal, expected) in [
            ("\"auto\"", WorkerThreads::Auto),
            ("4", WorkerThreads::Fixed(4)),
            ("1", WorkerThreads::Fixed(1)),
        ] {
            let before = format!("[runtime]\nworker_threads = {literal}");
            let (config, _) = parse_ok(&config_with_before(&root, &before), dir.path());
            assert_eq!(config.runtime.worker_threads, expected, "for {literal}");
        }
        for literal in ["0", "-1", "\"4\"", "true", "1.5"] {
            let before = format!("[runtime]\nworker_threads = {literal}");
            let err = expect_error(&config_with_before(&root, &before), dir.path());
            assert_eq!(location(&err), "runtime.worker_threads", "for {literal}");
            assert!(!err.problem.is_empty(), "for {literal}");
            assert!(!err.fix.is_empty(), "for {literal}");
        }
    }

    #[test]
    fn mime_types_are_normalized_and_validated() {
        let dir = site_dir();
        let root = dir.path().join("site");

        let before = "[http.mime_types]\n\".WASM\" = \"application/wasm\"\nfoo = \"text/x-foo\"";
        let (config, _) = parse_ok(&config_with_before(&root, before), dir.path());
        assert_eq!(
            config.http.mime_types.get("wasm").map(String::as_str),
            Some("application/wasm")
        );
        assert_eq!(
            config.http.mime_types.get("foo").map(String::as_str),
            Some("text/x-foo")
        );
        assert!(!config.http.mime_types.contains_key(".WASM"));

        let before = "[http.mime_types]\n\"bad/key\" = \"text/plain\"";
        let err = expect_error(&config_with_before(&root, before), dir.path());
        assert_eq!(location(&err), "http.mime_types.bad/key");
        assert!(err.problem.contains("invalid MIME type extension"));
        assert!(!err.fix.is_empty());

        let before = "[http.mime_types]\nfoo = \"\"";
        let err = expect_error(&config_with_before(&root, before), dir.path());
        assert_eq!(location(&err), "http.mime_types.foo");
        assert!(err.problem.contains("invalid MIME type"));
    }

    // -----------------------------------------------------------------------
    // File loading
    // -----------------------------------------------------------------------

    #[test]
    fn load_config_reads_file_and_resolves_relative_root_against_parent() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("conf");
        fs::create_dir_all(config_dir.join("www")).unwrap();
        let config_path = config_dir.join("nero.toml");
        fs::write(
            &config_path,
            "config_version = 1\n\n[[servers]]\nlisten = [\"127.0.0.1:8080\"]\nserver_names = [\"localhost\"]\n\n[[servers.routes]]\npath_prefix = \"/\"\nroot = \"www\"\n",
        )
        .unwrap();
        let (config, warnings) =
            load_config(&config_path).unwrap_or_else(|err| panic!("config should load: {err}"));
        assert!(warnings.is_empty());
        match &config.servers[0].routes[0].action {
            RouteAction::Static { root } => {
                assert!(root.is_absolute());
                assert_eq!(root, &fs::canonicalize(config_dir.join("www")).unwrap());
            }
            other => panic!("expected static action, got {other:?}"),
        }
    }

    #[test]
    fn load_config_reports_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.toml");
        let err = load_config(&path).unwrap_err();
        assert_eq!(location(&err), path.display().to_string());
        assert!(err.problem.contains("cannot read configuration file"));
        assert!(!err.fix.is_empty());
    }
}
