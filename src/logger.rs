//! Non-blocking application and access logging (PRD §5.11, Tech Design §5.7).
//!
//! The calling thread formats a record and appends it to a bounded in-memory
//! queue; a dedicated thread writes the queue to the sink. Request processing
//! therefore never waits on a slow or blocked sink. When the queue is full,
//! records are dropped and the drop count is recorded.
//!
//! Waking the writer costs more than formatting a record, so it collects
//! records for [`WRITE_DELAY`] and writes them together.

use std::cell::RefCell;
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::model::{LogFormat, LogLevel, LoggingConfig};

/// Most bytes waiting to be written. Fixed and bounded by design.
pub const LOG_QUEUE_BYTES: usize = 1024 * 1024;
/// Queue length at which the writer starts before [`WRITE_DELAY`] has passed.
const WRITE_EARLY_BYTES: usize = 64 * 1024;
/// How long the writer collects records after the first one.
const WRITE_DELAY: Duration = Duration::from_millis(10);

/// A value attached to a log record.
#[derive(Clone, Debug)]
pub enum FieldValue {
    Str(String),
    U64(u64),
    I64(i64),
    F64(f64),
    Bool(bool),
}

impl From<&str> for FieldValue {
    fn from(v: &str) -> Self {
        FieldValue::Str(v.to_string())
    }
}

impl From<String> for FieldValue {
    fn from(v: String) -> Self {
        FieldValue::Str(v)
    }
}

impl From<u64> for FieldValue {
    fn from(v: u64) -> Self {
        FieldValue::U64(v)
    }
}

impl From<usize> for FieldValue {
    fn from(v: usize) -> Self {
        FieldValue::U64(v as u64)
    }
}

impl From<i64> for FieldValue {
    fn from(v: i64) -> Self {
        FieldValue::I64(v)
    }
}

impl From<f64> for FieldValue {
    fn from(v: f64) -> Self {
        FieldValue::F64(v)
    }
}

impl From<bool> for FieldValue {
    fn from(v: bool) -> Self {
        FieldValue::Bool(v)
    }
}

/// One access-log entry.
pub struct AccessRecord<'a> {
    pub request_id: u64,
    pub client_ip: IpAddr,
    pub host: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub status: u16,
    pub bytes: u64,
    pub duration: Duration,
    /// `None` when no upstream was involved.
    pub upstream: Option<SocketAddr>,
}

/// Formatted lines on their way to the writer thread.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    changed: Condvar,
}

#[derive(Default)]
struct QueueState {
    lines: Vec<u8>,
    stopping: bool,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        // The state is valid after every statement, even if a holder panicked.
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Append one line; false when it was dropped. The lock is only ever held
    /// for a copy or a swap, never during I/O.
    fn push(&self, line: &[u8]) -> bool {
        let mut state = self.lock();
        let before = state.lines.len();
        let after = before + line.len();
        if state.stopping || after > LOG_QUEUE_BYTES {
            return false;
        }
        state.lines.extend_from_slice(line);
        drop(state);
        if before == 0 || (before < WRITE_EARLY_BYTES && after >= WRITE_EARLY_BYTES) {
            self.changed.notify_one();
        }
        true
    }

    /// Wait for lines and move them into the empty `batch`. False when the
    /// logger stopped and everything was taken.
    fn take(&self, batch: &mut Vec<u8>) -> bool {
        let wait = |result: Result<_, std::sync::PoisonError<_>>| match result {
            Ok(guard) => guard,
            Err(err) => err.into_inner(),
        };
        let mut state = self.lock();
        while state.lines.is_empty() && !state.stopping {
            state = wait(self.changed.wait(state));
        }
        let collected =
            |state: &mut QueueState| state.lines.len() >= WRITE_EARLY_BYTES || state.stopping;
        if !collected(&mut state) {
            let result = self
                .changed
                .wait_timeout_while(state, WRITE_DELAY, |state| !collected(state));
            state = match result {
                Ok((guard, _)) => guard,
                Err(err) => err.into_inner().0,
            };
        }
        std::mem::swap(&mut state.lines, batch);
        !batch.is_empty()
    }
}

fn write_queue(queue: &Queue, mut out: Box<dyn std::io::Write + Send>) {
    let mut batch = Vec::new();
    while queue.take(&mut batch) {
        // A broken stdout must never take the server down; keep draining.
        let _ = out.write_all(&batch);
        let _ = out.flush();
        batch.clear();
        // Give back the memory of a burst.
        batch.shrink_to(WRITE_EARLY_BYTES);
    }
}

/// Logging settings are one byte, so a reload can change them at any time.
const LEVELS: [LogLevel; 5] = [
    LogLevel::Error,
    LogLevel::Warn,
    LogLevel::Info,
    LogLevel::Debug,
    LogLevel::Trace,
];
const LEVEL_MASK: u8 = 0x07;
const TEXT_FORMAT: u8 = 0x10;
const ACCESS_LOG: u8 = 0x20;

fn pack_settings(cfg: &LoggingConfig) -> u8 {
    let level = LEVELS.iter().take_while(|level| **level < cfg.level);
    let format = match cfg.format {
        LogFormat::Json => 0,
        LogFormat::Text => TEXT_FORMAT,
    };
    level.count() as u8 | format | if cfg.access_log { ACCESS_LOG } else { 0 }
}

/// Handle to the bounded logging pipeline.
pub struct Logger {
    settings: AtomicU8,
    queue: Arc<Queue>,
    dropped: AtomicU64,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger")
            .field("level", &self.level())
            .field("format", &self.format())
            .field("access_log", &self.access_log_enabled())
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

impl Logger {
    /// Create a logger writing to stdout.
    pub fn new(cfg: &LoggingConfig) -> Arc<Self> {
        Self::with_writer(cfg, Box::new(std::io::stdout()))
    }

    /// Create a logger writing to an arbitrary sink (used by tests).
    pub fn with_writer(cfg: &LoggingConfig, writer: Box<dyn std::io::Write + Send>) -> Arc<Self> {
        let queue = Arc::<Queue>::default();
        let writer_queue = queue.clone();
        let handle = std::thread::Builder::new()
            .name("nero-log".to_string())
            .spawn(move || write_queue(&writer_queue, writer))
            .expect("failed to spawn log writer thread");
        Arc::new(Logger {
            settings: AtomicU8::new(pack_settings(cfg)),
            queue,
            dropped: AtomicU64::new(0),
            writer: Mutex::new(Some(handle)),
        })
    }

    /// Use other settings for the records that follow.
    pub fn configure(&self, cfg: &LoggingConfig) {
        self.settings.store(pack_settings(cfg), Ordering::Relaxed);
    }

    pub fn level(&self) -> LogLevel {
        let level = usize::from(self.settings.load(Ordering::Relaxed) & LEVEL_MASK);
        LEVELS.get(level).copied().unwrap_or(LogLevel::Trace)
    }

    pub fn format(&self) -> LogFormat {
        match self.settings.load(Ordering::Relaxed) & TEXT_FORMAT {
            0 => LogFormat::Json,
            _ => LogFormat::Text,
        }
    }

    pub fn access_log_enabled(&self) -> bool {
        self.settings.load(Ordering::Relaxed) & ACCESS_LOG != 0
    }

    /// Number of records dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn enabled(&self, level: LogLevel) -> bool {
        level <= self.level()
    }

    /// Enqueue a structured event if `level` is enabled. Never blocks.
    pub fn log(&self, level: LogLevel, event: &str, fields: Vec<(&'static str, FieldValue)>) {
        if !self.enabled(level) {
            return;
        }
        self.enqueue(|line| {
            line.start(level, event);
            for (key, value) in &fields {
                line.field(key, value);
            }
        });
    }

    /// Enqueue an access-log record. Controlled by `logging.access_log`.
    /// Access records are not filtered by `logging.level` so operators can
    /// keep access logs while reducing diagnostic noise. Never blocks.
    pub fn access(&self, record: &AccessRecord<'_>) {
        if !self.access_log_enabled() {
            return;
        }
        self.enqueue(|line| {
            line.start(LogLevel::Info, "access");
            line.number("request_id", record.request_id);
            line.address("client_ip", record.client_ip, None);
            line.text("host", record.host);
            line.text("method", record.method);
            line.text("path", record.path);
            line.number("status", u64::from(record.status));
            line.number("bytes", record.bytes);
            line.milliseconds("duration_ms", record.duration);
            match record.upstream {
                Some(target) => line.address("upstream", target.ip(), Some(target.port())),
                None => line.text("upstream", "-"),
            }
        });
    }

    fn enqueue(&self, write: impl FnOnce(&mut Line<'_>)) {
        thread_local! {
            static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        }
        let queued = SCRATCH.with_borrow_mut(|out| {
            out.clear();
            let mut line = Line {
                out,
                format: self.format(),
            };
            write(&mut line);
            line.finish();
            let queued = self.queue.push(out);
            // One huge request target must not stay allocated.
            out.clear();
            out.shrink_to(4096);
            queued
        });
        if !queued {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Flush queued records and stop the writer thread. Idempotent.
    pub fn shutdown(&self) {
        self.queue.lock().stopping = true;
        self.queue.changed.notify_one();
        if let Ok(mut guard) = self.writer.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// Writes one record in the configured format.
struct Line<'a> {
    out: &'a mut Vec<u8>,
    format: LogFormat,
}

impl Line<'_> {
    fn start(&mut self, level: LogLevel, event: &str) {
        match self.format {
            LogFormat::Json => {
                self.out.extend_from_slice(b"{\"timestamp\":\"");
                push_timestamp(self.out, SystemTime::now());
                self.out.extend_from_slice(b"\",\"level\":\"");
                self.out.extend_from_slice(level.as_str().as_bytes());
                self.out.extend_from_slice(b"\",\"event\":");
                push_json_string(self.out, event);
            }
            LogFormat::Text => {
                push_timestamp(self.out, SystemTime::now());
                self.out.push(b' ');
                let level = level.as_str().bytes().map(|b| b.to_ascii_uppercase());
                self.out.extend(level);
                self.out.push(b' ');
                self.out.extend_from_slice(event.as_bytes());
            }
        }
    }

    fn finish(&mut self) {
        if self.format == LogFormat::Json {
            self.out.push(b'}');
        }
        self.out.push(b'\n');
    }

    /// Keys are constants that never need escaping.
    fn key(&mut self, key: &str) {
        let (before, after): (&[u8], &[u8]) = match self.format {
            LogFormat::Json => (b",\"", b"\":"),
            LogFormat::Text => (b" ", b"="),
        };
        self.out.extend_from_slice(before);
        self.out.extend_from_slice(key.as_bytes());
        self.out.extend_from_slice(after);
    }

    fn text(&mut self, key: &str, value: &str) {
        self.key(key);
        match self.format {
            LogFormat::Json => push_json_string(self.out, value),
            LogFormat::Text => push_text_value(self.out, value),
        }
    }

    fn number(&mut self, key: &str, value: u64) {
        self.key(key);
        push_number(self.out, value, 1);
    }

    /// An IP address, with the port for a socket address.
    fn address(&mut self, key: &str, ip: IpAddr, port: Option<u16>) {
        self.key(key);
        let quoted = self.format == LogFormat::Json;
        if quoted {
            self.out.push(b'"');
        }
        match (ip, port) {
            (IpAddr::V4(ip), port) => {
                for (index, octet) in ip.octets().into_iter().enumerate() {
                    if index > 0 {
                        self.out.push(b'.');
                    }
                    push_number(self.out, u64::from(octet), 1);
                }
                if let Some(port) = port {
                    self.out.push(b':');
                    push_number(self.out, u64::from(port), 1);
                }
            }
            (ip, Some(port)) => {
                let _ = write!(self.out, "{}", SocketAddr::new(ip, port));
            }
            (ip, None) => {
                let _ = write!(self.out, "{ip}");
            }
        }
        if quoted {
            self.out.push(b'"');
        }
    }

    /// Milliseconds with microsecond precision.
    fn milliseconds(&mut self, key: &str, value: Duration) {
        self.key(key);
        let micros = u64::try_from(value.as_micros()).unwrap_or(u64::MAX);
        push_number(self.out, micros / 1000, 1);
        self.out.push(b'.');
        push_number(self.out, micros % 1000, 3);
    }

    fn field(&mut self, key: &str, value: &FieldValue) {
        match value {
            FieldValue::Str(value) => return self.text(key, value),
            FieldValue::U64(value) => return self.number(key, *value),
            _ => self.key(key),
        }
        let _ = match value {
            FieldValue::I64(value) => write!(self.out, "{value}"),
            FieldValue::Bool(value) => write!(self.out, "{value}"),
            // serde_json produces round-trippable finite numbers.
            FieldValue::F64(value) => match serde_json::Number::from_f64(*value) {
                Some(number) => write!(self.out, "{number}"),
                None => write!(self.out, "null"),
            },
            FieldValue::Str(_) | FieldValue::U64(_) => Ok(()),
        };
    }
}

/// Append a decimal number with at least `width` digits.
fn push_number(out: &mut Vec<u8>, mut value: u64, width: usize) {
    let mut digits = [b'0'; 20];
    let mut start = digits.len();
    while value > 0 || digits.len() - start < width {
        start -= 1;
        digits[start] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    out.extend_from_slice(&digits[start..]);
}

fn push_json_string(out: &mut Vec<u8>, value: &str) {
    if value.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        // Writing to a vector cannot fail.
        let _ = serde_json::to_writer(out, value);
        return;
    }
    out.push(b'"');
    out.extend_from_slice(value.as_bytes());
    out.push(b'"');
}

/// Append a text-log field value, quoted only when necessary (logfmt-ish).
fn push_text_value(out: &mut Vec<u8>, value: &str) {
    let needs_quote = value.is_empty()
        || value.chars().any(|c| {
            c.is_whitespace() || matches!(c, '"' | '=' | '\\' | '\u{7f}') || c.is_control()
        });
    if !needs_quote {
        out.extend_from_slice(value.as_bytes());
        return;
    }
    out.push(b'"');
    for c in value.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out.push(b'"');
}

/// Append [`format_timestamp`] of `time`; the part up to the second is reused.
fn push_timestamp(out: &mut Vec<u8>, time: SystemTime) {
    /// Length of `2026-12-28T07:10:00.`
    const TO_SECOND: usize = 20;
    thread_local! {
        static CACHED: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
    }
    let now = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    CACHED.with_borrow_mut(|(second, text)| {
        if *second != now.as_secs() || text.is_empty() {
            *second = now.as_secs();
            *text = format_timestamp(time);
        }
        out.extend_from_slice(&text.as_bytes()[..TO_SECOND]);
    });
    push_number(out, u64::from(now.subsec_millis()), 3);
    out.push(b'Z');
}

/// Format a timestamp as RFC 3339 UTC with millisecond precision, e.g.
/// `2026-12-28T07:10:00.123Z`.
pub fn format_timestamp(time: SystemTime) -> String {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Convert days since 1970-01-01 to a proleptic Gregorian (year, month, day).
/// Based on Howard Hinnant's public-domain `civil_from_days` algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_rfc3339() {
        assert_eq!(
            format_timestamp(UNIX_EPOCH + Duration::from_millis(0)),
            "1970-01-01T00:00:00.000Z"
        );
        // 2024-02-29T12:34:56.789Z (leap day)
        let t = UNIX_EPOCH + Duration::from_secs(1_709_210_096) + Duration::from_millis(789);
        assert_eq!(format_timestamp(t), "2024-02-29T12:34:56.789Z");
    }

    #[test]
    fn json_and_text_formatting() {
        let format = |format| {
            let mut out = Vec::new();
            let mut line = Line {
                out: &mut out,
                format,
            };
            line.start(LogLevel::Info, "access");
            line.field("request_id", &FieldValue::U64(7));
            line.field("path", &FieldValue::Str("/a b?x=1".to_string()));
            line.field("status", &FieldValue::U64(200));
            line.finish();
            String::from_utf8(out).unwrap()
        };
        let json = format(LogFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["path"], "/a b?x=1");
        assert_eq!(parsed["status"], 200);
        let text = format(LogFormat::Text);
        assert!(text.contains("INFO access request_id=7 path=\"/a b?x=1\" status=200"));
    }

    #[test]
    fn every_value_kind_survives_json() {
        let strings = ["", "plain", "a\"b\\c", "\u{0}\n\t\u{1f}\u{7f}", "é漢🦀"];
        let addresses = ["127.0.0.1:0", "255.10.0.9:65535", "[2001:db8::1]:80"];
        let durations = [0, 1, 999, 1000, 1_234_567];
        let mut out = Vec::new();
        for text in strings {
            for address in addresses {
                for micros in durations {
                    let address: SocketAddr = address.parse().unwrap();
                    out.clear();
                    let mut line = Line {
                        out: &mut out,
                        format: LogFormat::Json,
                    };
                    line.start(LogLevel::Warn, text);
                    line.text("text", text);
                    line.number("max", u64::MAX);
                    line.address("ip", address.ip(), None);
                    line.address("target", address.ip(), Some(address.port()));
                    line.milliseconds("ms", Duration::from_micros(micros));
                    line.field("i", &FieldValue::I64(-5));
                    line.field("f", &FieldValue::F64(0.5));
                    line.field("nan", &FieldValue::F64(f64::NAN));
                    line.field("b", &FieldValue::Bool(true));
                    line.finish();
                    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
                    assert_eq!(parsed["event"], text);
                    assert_eq!(parsed["text"], text);
                    assert_eq!(parsed["max"], u64::MAX);
                    assert_eq!(parsed["ip"], address.ip().to_string());
                    assert_eq!(parsed["target"], address.to_string());
                    assert_eq!(parsed["ms"].as_f64(), Some(micros as f64 / 1000.0));
                    assert_eq!(parsed["i"], -5);
                    assert_eq!(parsed["f"], 0.5);
                    assert!(parsed["nan"].is_null());
                    assert_eq!(parsed["b"], true);
                }
            }
        }
    }

    #[test]
    fn cached_timestamps_match_uncached_ones() {
        // Neighbouring and repeated seconds, forwards and backwards.
        for millis in [0, 1, 999, 1000, 1999, 1_709_210_096_789, 5, 86_400_000] {
            let time = UNIX_EPOCH + Duration::from_millis(millis);
            let mut out = Vec::new();
            push_timestamp(&mut out, time);
            assert_eq!(String::from_utf8(out).unwrap(), format_timestamp(time));
        }
    }

    #[test]
    fn a_blocked_sink_drops_records_instead_of_blocking() {
        struct Blocked(std::sync::mpsc::Receiver<()>, Arc<AtomicU64>);
        impl std::io::Write for Blocked {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                let lines = buf.iter().filter(|&&b| b == b'\n').count();
                self.1.fetch_add(lines as u64, Ordering::Relaxed);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (unblock, blocked) = std::sync::mpsc::channel();
        let written = Arc::new(AtomicU64::new(0));
        let config = LoggingConfig {
            level: LogLevel::Info,
            format: LogFormat::Json,
            access_log: true,
        };
        let logger = Logger::with_writer(&config, Box::new(Blocked(blocked, written.clone())));
        const RECORDS: u64 = 5000;
        let text = "x".repeat(1000);
        for _ in 0..RECORDS {
            logger.log(LogLevel::Info, "e", vec![("x", FieldValue::from(&*text))]);
        }
        let dropped = logger.dropped();
        assert!(dropped > 0 && dropped < RECORDS, "{dropped}");
        assert!(logger.queue.lock().lines.len() <= LOG_QUEUE_BYTES);
        drop(unblock);
        logger.shutdown();
        assert_eq!(written.load(Ordering::Relaxed) + dropped, RECORDS);
    }

    #[test]
    fn logger_filters_and_counts() {
        let shared = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let logger = Logger::with_writer(
            &LoggingConfig {
                level: LogLevel::Warn,
                format: LogFormat::Json,
                access_log: true,
            },
            Box::new(SharedWriter(shared.clone())),
        );
        logger.log(LogLevel::Info, "hidden", vec![]);
        logger.log(LogLevel::Warn, "shown", vec![("x", FieldValue::U64(1))]);
        logger.access(&AccessRecord {
            request_id: 1,
            client_ip: IpAddr::from([127, 0, 0, 1]),
            host: "h",
            method: "GET",
            path: "/",
            status: 200,
            bytes: 0,
            duration: Duration::ZERO,
            upstream: None,
        });
        logger.shutdown();
        let text = String::from_utf8(shared.lock().unwrap().clone()).unwrap();
        assert!(!text.contains("hidden"));
        assert!(text.contains("\"event\":\"shown\""));
        assert!(text.contains("\"event\":\"access\""));
    }
}
