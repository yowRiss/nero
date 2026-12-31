//! `nero-bench` — a small keep-alive HTTP/1.1 load generator.
//!
//! This is an extra binary target (`src/bin/nero-bench.rs`); it is a benchmark
//! tool, not part of the `nero` server. Each worker opens one TCP connection,
//! sends `GET <path> HTTP/1.1` requests back to back on that connection, and
//! measures the time from sending a request to the last byte of the response.
//!
//! `--post-percent` mixes in `POST` requests with JSON bodies, and `--rate`
//! sends at a fixed total rate instead of back to back. With `--rate`, a request
//! that is late because the previous one was still running counts its waiting
//! time as latency. `--serve` runs a small JSON upstream for proxy benchmarks.
//!
//! It speaks plain HTTP/1.1 only (no TLS, no HTTP/2, no pipelining). That is
//! enough to benchmark the HTTP request path and the static/proxy handlers of
//! NERO. For constant-rate latency tests against other servers use `wrk2` or
//! `oha`, as described in `bench/README.md`.
//!
//! Latency samples are stored per worker in a bounded reservoir: the total
//! number of retained samples is at most [`SAMPLE_BUDGET`], so memory stays
//! bounded even for very long or very fast runs. `samples_stored` in the
//! output tells you how many samples the percentiles are based on.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use clap::{ArgAction, Parser};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Upper bound on retained latency samples across all connections.
const SAMPLE_BUDGET: usize = 1_000_000;
/// Largest response header block the client accepts before giving up.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Largest single chunk-size or trailer line accepted.
const MAX_LINE_BYTES: usize = 8 * 1024;
/// Size of the scratch buffer used to discard body bytes.
const SCRATCH_BYTES: usize = 64 * 1024;
/// Pause after a connection-level failure before reconnecting.
const RETRY_DELAY: Duration = Duration::from_millis(25);

#[derive(Parser, Debug)]
#[command(
    name = "nero-bench",
    version,
    about = "Keep-alive HTTP/1.1 load generator for NERO"
)]
struct Args {
    /// Base URL, e.g. http://127.0.0.1:18080 (`--host` is accepted as an alias)
    #[arg(
        long = "url",
        alias = "host",
        value_name = "URL",
        required_unless_present = "serve",
        default_value = ""
    )]
    url: String,

    /// Run a JSON upstream on this address instead of generating load
    #[arg(long, value_name = "ADDR", conflicts_with = "url")]
    serve: Option<String>,

    /// With --serve: milliseconds to wait before every response
    #[arg(long, default_value_t = 0, requires = "serve")]
    serve_delay: u64,

    /// Request path appended to the URL's path prefix
    #[arg(long, default_value = "/")]
    path: String,

    /// Number of concurrent keep-alive connections
    #[arg(long, default_value_t = 64)]
    connections: usize,

    /// Measured duration in seconds
    #[arg(long, default_value_t = 5)]
    duration: u64,

    /// Warm-up duration in seconds (traffic during warm-up is not recorded)
    #[arg(long, default_value_t = 1)]
    warmup: u64,

    /// Share of requests sent as POST with a JSON body, 0-100
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=100))]
    post_percent: u8,

    /// Smallest POST body in bytes
    #[arg(long, default_value_t = 200)]
    body_min: usize,

    /// Largest POST body in bytes
    #[arg(long, default_value_t = 1000)]
    body_max: usize,

    /// Total requests per second over all connections (0: back to back)
    #[arg(long, default_value_t = 0)]
    rate: u64,

    /// Extra request header, repeatable (e.g. --header "Accept: */*")
    #[arg(long = "header", value_name = "NAME: VALUE", action = ArgAction::Append)]
    header: Vec<String>,

    /// Per-request timeout in seconds (connect + write + full response)
    #[arg(long, default_value_t = 10)]
    timeout: u64,

    /// Print a single JSON object instead of a human-readable summary
    #[arg(long)]
    json: bool,
}

/// Parsed `--url`: what to connect to and what to send in `Host`.
struct Target {
    /// `host[:port]` used for the `Host` header.
    authority: String,
    /// `host:port` used for the TCP connection (port 80 added when missing).
    connect_addr: String,
    /// Path prefix taken from the URL (empty or `/...`, never ends in `/`).
    prefix: String,
}

fn parse_target(raw: &str) -> Result<Target, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    let rest = match trimmed.strip_prefix("http://") {
        Some(rest) => rest,
        None if trimmed.starts_with("https://") => {
            return Err(
                "https URLs are not supported: nero-bench speaks plain HTTP/1.1 only".to_string(),
            )
        }
        None if trimmed.contains("://") => {
            return Err(format!(
                "unsupported URL scheme in \"{trimmed}\": use http://host:port"
            ))
        }
        None => trimmed,
    };
    if rest.contains('@') {
        return Err("URL must not contain user info (user@host)".to_string());
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("URL must not contain a query string or fragment; use --path".to_string());
    }
    let (authority, raw_path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("invalid host in URL \"{trimmed}\""));
    }
    let connect_addr = if has_port(authority) {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let prefix = if raw_path == "/" {
        String::new()
    } else {
        raw_path.trim_end_matches('/').to_string()
    };
    Ok(Target {
        authority: authority.to_string(),
        connect_addr,
        prefix,
    })
}

/// True when an authority already contains a port (`host:port` or `[v6]:port`).
fn has_port(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        return match rest.find(']') {
            Some(end) => rest[end + 1..].starts_with(':'),
            None => false,
        };
    }
    authority.matches(':').count() == 1
}

/// Validate the request path. Control characters and spaces are rejected so a
/// typo cannot break the request framing.
fn validate_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!("--path must start with '/': got \"{path}\""));
    }
    if path
        .chars()
        .any(|c| c.is_control() || c == ' ' || c == '\u{7f}')
    {
        return Err(format!(
            "--path must not contain spaces or control characters: got \"{path}\""
        ));
    }
    Ok(())
}

/// Validate and normalize one `--header` value into a single `Name: value` line.
fn parse_header(raw: &str) -> Result<String, String> {
    let Some((name, value)) = raw.split_once(':') else {
        return Err(format!(
            "--header expects \"Name: value\" (missing ':'): got \"{raw}\""
        ));
    };
    let name = name.trim();
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_control() || c == ' ' || c == '\t' || c == ':')
    {
        return Err(format!("invalid header name in --header \"{raw}\""));
    }
    let value = value.trim();
    if value.chars().any(|c| c.is_control()) {
        return Err(format!(
            "header \"{name}\" contains a control character; refusing to send it"
        ));
    }
    Ok(format!("{name}: {value}"))
}

/// HTTP status line plus the two framing facts the client needs.
struct ResponseInfo {
    status: u16,
    body_bytes: u64,
    /// The server will close the connection after this response.
    close: bool,
}

/// A buffered client connection.
struct Conn {
    reader: BufReader<TcpStream>,
    line: Vec<u8>,
    scratch: Vec<u8>,
}

impl Conn {
    async fn connect(addr: &str) -> io::Result<Conn> {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        Ok(Conn {
            reader: BufReader::with_capacity(16 * 1024, stream),
            line: Vec::with_capacity(512),
            scratch: vec![0u8; SCRATCH_BYTES],
        })
    }

    /// Send one request and consume its complete response.
    async fn round_trip(&mut self, request: &[u8]) -> io::Result<ResponseInfo> {
        self.reader.get_mut().write_all(request).await?;
        self.read_response().await
    }

    async fn read_response(&mut self) -> io::Result<ResponseInfo> {
        let mut header_bytes = 0usize;
        loop {
            // Status line.
            let status_line = self.read_line().await?;
            header_bytes += status_line;
            if header_bytes > MAX_HEADER_BYTES {
                return Err(protocol_error("response headers are too large"));
            }
            let (status, mut close) = parse_status_line(&self.line)?;

            let mut content_length: Option<u64> = None;
            let mut chunked = false;
            loop {
                let n = self.read_line().await?;
                header_bytes += n;
                if header_bytes > MAX_HEADER_BYTES {
                    return Err(protocol_error("response headers are too large"));
                }
                let line = trim_line_end(&self.line)?;
                if line.is_empty() {
                    break;
                }
                let Some((name, value)) = line.split_once(':') else {
                    return Err(protocol_error("malformed response header line"));
                };
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    let parsed = value
                        .parse::<u64>()
                        .map_err(|_| protocol_error("invalid Content-Length"))?;
                    match content_length {
                        Some(previous) if previous != parsed => {
                            return Err(protocol_error(
                                "conflicting Content-Length response headers",
                            ));
                        }
                        _ => content_length = Some(parsed),
                    }
                } else if name.eq_ignore_ascii_case("transfer-encoding") {
                    if value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
                    {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("connection") {
                    for token in value.split(',') {
                        let token = token.trim();
                        if token.eq_ignore_ascii_case("close") {
                            close = true;
                        } else if token.eq_ignore_ascii_case("keep-alive") {
                            close = false;
                        }
                    }
                }
            }

            // Informational responses (1xx) have no body; read the real one.
            if (100..200).contains(&status) {
                continue;
            }

            let body_bytes = if status == 204 || status == 304 {
                0
            } else if chunked {
                self.read_chunked_body().await?
            } else if let Some(length) = content_length {
                self.read_exact_discard(length).await?
            } else {
                // No framing information: the body ends at connection close.
                close = true;
                self.read_to_eof().await?
            };

            return Ok(ResponseInfo {
                status,
                body_bytes,
                close,
            });
        }
    }

    /// Read one `\n`-terminated line into `self.line` and return its length.
    async fn read_line(&mut self) -> io::Result<usize> {
        self.line.clear();
        let n = self.reader.read_until(b'\n', &mut self.line).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before the response was complete",
            ));
        }
        if n > MAX_HEADER_BYTES {
            return Err(protocol_error("response line is too large"));
        }
        Ok(n)
    }

    /// Read and discard exactly `length` bytes, returning how many were read.
    async fn read_exact_discard(&mut self, mut length: u64) -> io::Result<u64> {
        let mut total = 0u64;
        while length > 0 {
            let want = usize::try_from(length.min(self.scratch.len() as u64)).unwrap_or(0);
            let n = self.reader.read(&mut self.scratch[..want]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in the middle of a response body",
                ));
            }
            length -= n as u64;
            total += n as u64;
        }
        Ok(total)
    }

    async fn read_to_eof(&mut self) -> io::Result<u64> {
        let mut total = 0u64;
        loop {
            let n = self.reader.read(&mut self.scratch).await?;
            if n == 0 {
                return Ok(total);
            }
            total += n as u64;
        }
    }

    async fn read_chunked_body(&mut self) -> io::Result<u64> {
        let mut total = 0u64;
        loop {
            let line_len = self.read_line().await?;
            if line_len > MAX_LINE_BYTES {
                return Err(protocol_error("chunk-size line is too large"));
            }
            let line = trim_line_end(&self.line)?;
            let size_part = line.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size_part, 16)
                .map_err(|_| protocol_error("invalid chunk size"))?;
            if size == 0 {
                // Trailer section ends with an empty line.
                for _ in 0..64 {
                    let n = self.read_line().await?;
                    if n > MAX_LINE_BYTES {
                        return Err(protocol_error("trailer line is too large"));
                    }
                    if trim_line_end(&self.line)?.is_empty() {
                        return Ok(total);
                    }
                }
                return Err(protocol_error("too many response trailer lines"));
            }
            total += self.read_exact_discard(size).await?;
            // Every chunk is followed by CRLF.
            let mut crlf = [0u8; 2];
            self.reader.read_exact(&mut crlf).await?;
            if &crlf != b"\r\n" {
                return Err(protocol_error("chunk is not terminated by CRLF"));
            }
        }
    }
}

fn trim_line_end(line: &[u8]) -> io::Result<&str> {
    let text = std::str::from_utf8(line)
        .map_err(|_| protocol_error("response line is not valid UTF-8"))?;
    Ok(text.trim_end_matches(['\r', '\n']))
}

fn parse_status_line(line: &[u8]) -> io::Result<(u16, bool)> {
    let text =
        std::str::from_utf8(line).map_err(|_| protocol_error("status line is not valid UTF-8"))?;
    let text = text.trim_end_matches(['\r', '\n']);
    let mut parts = text.split_ascii_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| protocol_error("empty status line"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(protocol_error("unsupported HTTP version in status line"));
    }
    let code = parts
        .next()
        .ok_or_else(|| protocol_error("status line has no status code"))?;
    let status = code
        .parse::<u16>()
        .map_err(|_| protocol_error("invalid status code"))?;
    if !(100..600).contains(&status) {
        return Err(protocol_error("status code out of range"));
    }
    // HTTP/1.0 connections close unless the server says keep-alive.
    let close = version == "HTTP/1.0";
    Ok((status, close))
}

fn protocol_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// Per-connection counters and a bounded reservoir of latency samples (µs).
struct WorkerStats {
    requests: u64,
    /// Completed requests including the warm-up.
    all_requests: u64,
    body_bytes: u64,
    errors: u64,
    non_2xx: u64,
    latency_sum_us: u128,
    samples: Vec<u64>,
    sample_cap: usize,
    sample_rng: u64,
}

impl WorkerStats {
    fn new(sample_cap: usize, seed: u64) -> WorkerStats {
        WorkerStats {
            requests: 0,
            all_requests: 0,
            body_bytes: 0,
            errors: 0,
            non_2xx: 0,
            latency_sum_us: 0,
            samples: Vec::with_capacity(sample_cap.min(4096)),
            sample_cap: sample_cap.max(1),
            // xorshift64 must never start at zero.
            sample_rng: seed | 1,
        }
    }

    fn next_random(&mut self) -> u64 {
        let mut x = self.sample_rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.sample_rng = x;
        x
    }

    /// Record a completed request. `seen` is the number of completed requests
    /// so far (including this one), used by reservoir sampling.
    fn record(&mut self, latency_us: u64, body_bytes: u64, status: u16) {
        self.requests += 1;
        self.body_bytes = self.body_bytes.saturating_add(body_bytes);
        self.latency_sum_us += latency_us as u128;
        if !(200..300).contains(&status) {
            self.non_2xx += 1;
        }
        if self.samples.len() < self.sample_cap {
            self.samples.push(latency_us);
        } else {
            // Reservoir sampling: keep each request with probability cap/seen.
            let slot = self.next_random() % self.requests;
            if (slot as usize) < self.sample_cap {
                self.samples[slot as usize] = latency_us;
            }
        }
    }
}

fn worker_cap(connections: usize) -> usize {
    (SAMPLE_BUDGET / connections.max(1)).max(1)
}

/// Requests per cycle of a mixed workload; the mix is exact over one cycle.
const MIX: usize = 100;

/// A JSON object of exactly `len` bytes (at least 13).
fn json_body(len: usize) -> String {
    let filler = "The quick brown fox jumps over the lazy dog. ";
    let text: String = filler.chars().cycle().take(len.max(13) - 13).collect();
    format!("{{\"answer\":\"{text}\"}}")
}

/// Build the request cycle: `post_percent` POSTs with body sizes spread evenly
/// from `body_min` to `body_max`, in a fixed pseudo-random order.
fn build_requests(
    path: &str,
    headers: &str,
    post_percent: usize,
    body_min: usize,
    body_max: usize,
) -> Vec<Vec<u8>> {
    let get = format!("GET {path} HTTP/1.1\r\n{headers}\r\n").into_bytes();
    if post_percent == 0 {
        return vec![get];
    }
    let mut requests = vec![get; MIX - post_percent];
    for index in 0..post_percent {
        let step = (body_max - body_min) * index / (post_percent - 1).max(1);
        let body = json_body(body_min + step);
        requests.push(
            format!(
                "POST {path} HTTP/1.1\r\n{headers}Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        );
    }
    let mut random = WorkerStats::new(1, 0x2545_f491_4f6c_dd1d);
    for index in (1..requests.len()).rev() {
        let other = random.next_random() % (index as u64 + 1);
        requests.swap(index, other as usize);
    }
    requests
}

/// Everything the workers have in common.
struct Plan {
    target_addr: String,
    requests: Vec<Vec<u8>>,
    /// Time between two requests on one connection; `None` is back to back.
    interval: Option<Duration>,
    measure_start: Instant,
    measure_end: Instant,
    request_timeout: Duration,
}

async fn worker(
    plan: Arc<Plan>,
    index: usize,
    first_send: Instant,
    sample_cap: usize,
    seed: u64,
) -> WorkerStats {
    let mut stats = WorkerStats::new(sample_cap, seed);
    let mut conn: Option<Conn> = None;
    let mut failures_since_connect = 0u32;
    // Every connection starts elsewhere in the cycle.
    let mut position = index;
    let mut scheduled = first_send;
    let Plan {
        target_addr,
        requests,
        interval,
        measure_start,
        measure_end,
        request_timeout,
    } = &*plan;
    let (measure_start, measure_end) = (*measure_start, *measure_end);
    let (interval, request_timeout) = (*interval, *request_timeout);

    loop {
        let now = Instant::now();
        if now >= measure_end || (interval.is_some() && scheduled >= measure_end) {
            break;
        }
        let measuring = now >= measure_start;

        if conn.is_none() {
            match tokio::time::timeout(request_timeout, Conn::connect(target_addr)).await {
                Ok(Ok(new_conn)) => {
                    conn = Some(new_conn);
                    failures_since_connect = 0;
                }
                _ => {
                    if measuring {
                        stats.errors += 1;
                    }
                    let pause =
                        RETRY_DELAY.min(measure_end.saturating_duration_since(Instant::now()));
                    if pause.is_zero() {
                        break;
                    }
                    tokio::time::sleep(pause).await;
                    continue;
                }
            }
        }

        let mut request_start = Instant::now();
        if let Some(interval) = interval {
            if request_start < scheduled {
                // The timer may fire late; that delay is not the server's.
                tokio::time::sleep_until(scheduled).await;
                request_start = Instant::now();
            } else {
                request_start = scheduled;
            }
            scheduled += interval;
        }
        let measuring_request = request_start >= measure_start;
        let Some(active) = conn.as_mut() else {
            continue;
        };
        let request = &requests[position % requests.len()];
        position += 1;
        let result = tokio::time::timeout(request_timeout, active.round_trip(request)).await;

        match result {
            Ok(Ok(info)) => {
                let latency_us =
                    u64::try_from(request_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                stats.all_requests += 1;
                if measuring_request {
                    stats.record(latency_us, info.body_bytes, info.status);
                }
                failures_since_connect = 0;
                if info.close {
                    conn = None;
                }
            }
            Ok(Err(_)) | Err(_) => {
                // Timeout, connection reset, malformed response, ...: count it
                // and reconnect rather than trying to reuse a broken stream.
                if measuring_request {
                    stats.errors += 1;
                }
                conn = None;
                failures_since_connect = failures_since_connect.saturating_add(1);
                let backoff = RETRY_DELAY.saturating_mul(failures_since_connect.min(8));
                let pause = backoff.min(measure_end.saturating_duration_since(Instant::now()));
                if !pause.is_zero() {
                    tokio::time::sleep(pause).await;
                }
            }
        }
    }

    stats
}

struct Totals {
    requests: u64,
    all_requests: u64,
    errors: u64,
    non_2xx: u64,
    body_bytes: u64,
    latency_sum_us: u128,
    samples: Vec<u64>,
}

impl Totals {
    fn new(cap_hint: usize) -> Totals {
        Totals {
            requests: 0,
            all_requests: 0,
            errors: 0,
            non_2xx: 0,
            body_bytes: 0,
            latency_sum_us: 0,
            samples: Vec::with_capacity(cap_hint.min(SAMPLE_BUDGET)),
        }
    }

    fn merge(&mut self, stats: WorkerStats) {
        self.requests += stats.requests;
        self.all_requests += stats.all_requests;
        self.errors += stats.errors;
        self.non_2xx += stats.non_2xx;
        self.body_bytes = self.body_bytes.saturating_add(stats.body_bytes);
        self.latency_sum_us += stats.latency_sum_us;
        self.samples.extend_from_slice(&stats.samples);
    }
}

fn percentile_ms(sorted_us: &[u64], fraction: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let rank = (fraction * sorted_us.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted_us.len() - 1);
    sorted_us[index] as f64 / 1000.0
}

/// Answer every request with a small JSON document until killed. `POST`
/// answers are short; others are about 1 KiB. Unexpected framing gets a `400`,
/// so a proxy that corrupts the message boundaries shows up as an error.
async fn serve(addr: &str, delay: Duration) -> Result<bool, String> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|err| format!("cannot listen on {addr}: {err}"))?;
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(async move {
                    // The peer closing its connection is the normal end.
                    let _ = serve_connection(stream, delay).await;
                });
            }
            Err(_) => tokio::time::sleep(RETRY_DELAY).await,
        }
    }
}

async fn serve_connection(stream: TcpStream, delay: Duration) -> io::Result<()> {
    let respond = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             date: Thu, 01 Jan 2026 00:00:00 GMT\r\n\r\n{body}",
            body.len()
        )
    };
    let saved = respond("{\"saved\":true}");
    let document = respond(&json_body(1024));
    stream.set_nodelay(true)?;
    let mut conn = Conn {
        reader: BufReader::with_capacity(16 * 1024, stream),
        line: Vec::with_capacity(512),
        scratch: vec![0u8; 16 * 1024],
    };
    loop {
        conn.read_line().await?;
        let line = trim_line_end(&conn.line)?;
        let is_post = line.starts_with("POST ");
        let mut valid = line.ends_with(" HTTP/1.1");
        let mut length = 0;
        loop {
            conn.read_line().await?;
            let line = trim_line_end(&conn.line)?;
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                valid = false;
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                valid = false;
            }
        }
        if !valid || (is_post && length == 0) {
            let refusal =
                "HTTP/1.1 400 Bad Request\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
            return conn.reader.get_mut().write_all(refusal.as_bytes()).await;
        }
        conn.read_exact_discard(length).await?;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let response = if is_post { &saved } else { &document };
        conn.reader.get_mut().write_all(response.as_bytes()).await?;
    }
}

async fn run(args: Args) -> Result<bool, String> {
    if let Some(addr) = &args.serve {
        return serve(addr, Duration::from_millis(args.serve_delay)).await;
    }
    let target = parse_target(&args.url)?;
    validate_path(&args.path)?;
    if args.connections == 0 {
        return Err("--connections must be at least 1".to_string());
    }
    if args.duration == 0 {
        return Err("--duration must be at least 1 second".to_string());
    }
    if args.timeout == 0 {
        return Err("--timeout must be at least 1 second".to_string());
    }

    if args.body_min < 13 || args.body_max < args.body_min {
        return Err("--body-min must be at least 13 and at most --body-max".to_string());
    }

    let mut headers = Vec::with_capacity(args.header.len());
    let mut custom_host = false;
    for raw in &args.header {
        let parsed = parse_header(raw)?;
        let name = parsed.split_once(':').map(|(name, _)| name).unwrap_or("");
        if name.eq_ignore_ascii_case("host") {
            custom_host = true;
        }
        headers.push(parsed);
    }

    let request_path = format!("{}{}", target.prefix, args.path);
    let mut header_lines = String::new();
    if !custom_host {
        header_lines.push_str(&format!("Host: {}\r\n", target.authority));
    }
    for header in &headers {
        header_lines.push_str(header);
        header_lines.push_str("\r\n");
    }
    let requests = build_requests(
        &request_path,
        &header_lines,
        usize::from(args.post_percent),
        args.body_min,
        args.body_max,
    );
    let interval = (args.rate > 0)
        .then(|| Duration::from_secs_f64(args.connections as f64 / args.rate as f64));
    let duration = Duration::from_secs(args.duration);
    let warmup = Duration::from_secs(args.warmup);
    let request_timeout = Duration::from_secs(args.timeout);
    let now = Instant::now();
    let measure_start = now + warmup;
    let measure_end = measure_start + duration;

    let plan = Arc::new(Plan {
        target_addr: target.connect_addr.clone(),
        requests,
        interval,
        measure_start,
        measure_end,
        request_timeout,
    });
    let sample_cap = worker_cap(args.connections);
    let mut tasks = JoinSet::new();
    for index in 0..args.connections {
        tasks.spawn(worker(
            plan.clone(),
            index,
            // Spread the connections evenly over one interval.
            now + interval
                .unwrap_or_default()
                .mul_f64(index as f64 / args.connections as f64),
            sample_cap,
            // Distinct, non-zero seeds.
            (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x2545_f491_4f6c_dd1d,
        ));
    }

    let mut totals = Totals::new(sample_cap.saturating_mul(args.connections));
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(stats) => totals.merge(stats),
            Err(err) => eprintln!("nero-bench: worker failed: {err}"),
        }
    }

    totals.samples.sort_unstable();
    let duration_secs = duration.as_secs_f64();
    let rps = totals.requests as f64 / duration_secs;
    let bytes_per_sec = totals.body_bytes as f64 / duration_secs;
    let avg_ms = if totals.requests == 0 {
        0.0
    } else {
        (totals.latency_sum_us as f64 / totals.requests as f64) / 1000.0
    };
    let p50 = percentile_ms(&totals.samples, 0.50);
    let p95 = percentile_ms(&totals.samples, 0.95);
    let p99 = percentile_ms(&totals.samples, 0.99);

    if args.json {
        let output = json!({
            "url": args.url,
            "request_path": request_path,
            "connections": args.connections,
            "duration_seconds": args.duration,
            "warmup_seconds": args.warmup,
            "rps": rps,
            "requests": totals.requests,
            "requests_with_warmup": totals.all_requests,
            "post_percent": args.post_percent,
            "target_rate": args.rate,
            "bytes": totals.body_bytes,
            "body_bytes_per_second": bytes_per_sec,
            "errors": totals.errors,
            "non_2xx": totals.non_2xx,
            "latency_ms": {
                "avg": avg_ms,
                "p50": p50,
                "p95": p95,
                "p99": p99,
            },
            "latency_samples_stored": totals.samples.len(),
        });
        println!("{output}");
    } else {
        println!(
            "nero-bench: GET {request_path} on {} ({} connections, {}s measured, {}s warm-up)",
            target.authority, args.connections, args.duration, args.warmup
        );
        println!(
            "  requests: {}  RPS: {:.1}  body bytes: {}  body throughput: {:.1} MiB/s",
            totals.requests,
            rps,
            totals.body_bytes,
            bytes_per_sec / (1024.0 * 1024.0)
        );
        println!(
            "  latency (ms): avg {:.3}  p50 {:.3}  p95 {:.3}  p99 {:.3}",
            avg_ms, p50, p95, p99
        );
        println!(
            "  errors: {}  non-2xx: {}  latency samples stored: {}",
            totals.errors,
            totals.non_2xx,
            totals.samples.len()
        );
    }

    Ok(totals.requests > 0)
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    match run(args).await {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("nero-bench: no requests completed; is the server reachable?");
            std::process::exit(1);
        }
        Err(message) => {
            eprintln!("nero-bench: error: {message}");
            std::process::exit(2);
        }
    }
}
