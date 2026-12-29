//! Non-blocking application and access logging (PRD §5.11, Tech Design §5.7).
//!
//! Records are handed to a bounded in-memory queue with `try_send`; a
//! dedicated writer thread performs all formatting and stdout I/O. Request
//! processing therefore never waits on a slow or blocked log sink. When the
//! queue is full, records are dropped and the drop count is recorded.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::{LogFormat, LogLevel, LoggingConfig};

/// Capacity of the logging queue. Fixed and bounded by design.
pub const LOG_QUEUE_CAPACITY: usize = 4096;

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

struct LogRecord {
    timestamp: String,
    level: LogLevel,
    event: String,
    fields: Vec<(&'static str, FieldValue)>,
}

enum Outgoing {
    Record(LogRecord),
    Shutdown,
}

/// Handle to the bounded logging pipeline.
pub struct Logger {
    level: LogLevel,
    format: LogFormat,
    access_log: bool,
    tx: SyncSender<Outgoing>,
    dropped: AtomicU64,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Logger")
            .field("level", &self.level)
            .field("format", &self.format)
            .field("access_log", &self.access_log)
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
        let (tx, rx) = sync_channel::<Outgoing>(LOG_QUEUE_CAPACITY);
        let format = cfg.format;
        let handle = std::thread::Builder::new()
            .name("nero-log".to_string())
            .spawn(move || {
                let mut out = std::io::BufWriter::new(writer);
                loop {
                    // Flush only when no record is waiting, so a burst is
                    // written with few system calls and nothing is delayed.
                    let msg = match rx.try_recv() {
                        Ok(msg) => msg,
                        Err(_) => {
                            let _ = out.flush();
                            match rx.recv() {
                                Ok(msg) => msg,
                                Err(_) => break,
                            }
                        }
                    };
                    match msg {
                        Outgoing::Shutdown => break,
                        Outgoing::Record(rec) => {
                            let line = match format {
                                LogFormat::Json => format_json(&rec),
                                LogFormat::Text => format_text(&rec),
                            };
                            // A broken stdout must never take the server
                            // down; keep draining so senders never block.
                            let _ = out.write_all(line.as_bytes());
                            let _ = out.write_all(b"\n");
                        }
                    }
                }
                let _ = out.flush();
            })
            .expect("failed to spawn log writer thread");
        Arc::new(Logger {
            level: cfg.level,
            format: cfg.format,
            access_log: cfg.access_log,
            tx,
            dropped: AtomicU64::new(0),
            writer: Mutex::new(Some(handle)),
        })
    }

    pub fn level(&self) -> LogLevel {
        self.level
    }

    pub fn format(&self) -> LogFormat {
        self.format
    }

    pub fn access_log_enabled(&self) -> bool {
        self.access_log
    }

    /// Number of records dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn enabled(&self, level: LogLevel) -> bool {
        level <= self.level
    }

    /// Enqueue a structured event if `level` is enabled. Never blocks.
    pub fn log(&self, level: LogLevel, event: &str, fields: Vec<(&'static str, FieldValue)>) {
        if !self.enabled(level) {
            return;
        }
        self.enqueue(LogRecord {
            timestamp: format_timestamp(SystemTime::now()),
            level,
            event: event.to_string(),
            fields,
        });
    }

    /// Enqueue an access-log record. Controlled by `logging.access_log`.
    /// Access records are not filtered by `logging.level` so operators can
    /// keep access logs while reducing diagnostic noise. Never blocks.
    pub fn access(&self, fields: Vec<(&'static str, FieldValue)>) {
        if !self.access_log {
            return;
        }
        self.enqueue(LogRecord {
            timestamp: format_timestamp(SystemTime::now()),
            level: LogLevel::Info,
            event: "access".to_string(),
            fields,
        });
    }

    fn enqueue(&self, record: LogRecord) {
        match self.tx.try_send(Outgoing::Record(record)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Flush queued records and stop the writer thread. Idempotent.
    pub fn shutdown(&self) {
        // A blocking send is fine here: this is only called on shutdown, never
        // on the request path.
        let _ = self.tx.send(Outgoing::Shutdown);
        if let Ok(mut guard) = self.writer.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        let _ = self.tx.send(Outgoing::Shutdown);
        if let Ok(mut guard) = self.writer.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

fn format_json(rec: &LogRecord) -> String {
    let mut s = String::with_capacity(160);
    s.push('{');
    s.push_str("\"timestamp\":");
    push_json_string(&mut s, &rec.timestamp);
    s.push_str(",\"level\":");
    push_json_string(&mut s, rec.level.as_str());
    s.push_str(",\"event\":");
    push_json_string(&mut s, &rec.event);
    for (key, value) in &rec.fields {
        s.push(',');
        push_json_string(&mut s, key);
        s.push(':');
        match value {
            FieldValue::Str(v) => push_json_string(&mut s, v),
            FieldValue::U64(v) => {
                let _ = write!(s, "{v}");
            }
            FieldValue::I64(v) => {
                let _ = write!(s, "{v}");
            }
            FieldValue::F64(v) => {
                if v.is_finite() {
                    // serde_json produces round-trippable finite numbers.
                    match serde_json::Number::from_f64(*v) {
                        Some(n) => s.push_str(&n.to_string()),
                        None => s.push_str("null"),
                    }
                } else {
                    s.push_str("null");
                }
            }
            FieldValue::Bool(v) => s.push_str(if *v { "true" } else { "false" }),
        }
    }
    s.push('}');
    s
}

fn format_text(rec: &LogRecord) -> String {
    let mut s = String::with_capacity(160);
    let _ = write!(
        s,
        "{} {} {}",
        rec.timestamp,
        rec.level.as_str().to_ascii_uppercase(),
        rec.event
    );
    for (key, value) in &rec.fields {
        s.push(' ');
        s.push_str(key);
        s.push('=');
        match value {
            FieldValue::Str(v) => s.push_str(&quote_text_value(v)),
            FieldValue::U64(v) => {
                let _ = write!(s, "{v}");
            }
            FieldValue::I64(v) => {
                let _ = write!(s, "{v}");
            }
            FieldValue::F64(v) => {
                if v.is_finite() {
                    let _ = write!(s, "{v}");
                } else {
                    s.push_str("null");
                }
            }
            FieldValue::Bool(v) => s.push_str(if *v { "true" } else { "false" }),
        }
    }
    s
}

fn push_json_string(out: &mut String, value: &str) {
    // serde_json handles all escaping rules; fall back to an empty string only
    // if serialization is impossible (it is not for &str).
    match serde_json::to_string(value) {
        Ok(encoded) => out.push_str(&encoded),
        Err(_) => out.push_str("\"\""),
    }
}

/// Quote a text-log field value only when necessary (logfmt-ish).
fn quote_text_value(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.chars().any(|c| {
            c.is_whitespace() || matches!(c, '"' | '=' | '\\' | '\u{7f}') || c.is_control()
        });
    if !needs_quote {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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

/// Format elapsed milliseconds with microsecond precision for access logs.
pub fn duration_ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
        let rec = LogRecord {
            timestamp: "2026-01-01T00:00:00.000Z".to_string(),
            level: LogLevel::Info,
            event: "access".to_string(),
            fields: vec![
                ("request_id", FieldValue::U64(7)),
                ("path", FieldValue::Str("/a b?x=1".to_string())),
                ("status", FieldValue::U64(200)),
            ],
        };
        let json = format_json(&rec);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["path"], "/a b?x=1");
        assert_eq!(parsed["status"], 200);
        let text = format_text(&rec);
        assert!(text.contains("INFO access request_id=7 path=\"/a b?x=1\" status=200"));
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
        logger.access(vec![("path", FieldValue::from("/"))]);
        logger.shutdown();
        let text = String::from_utf8(shared.lock().unwrap().clone()).unwrap();
        assert!(!text.contains("hidden"));
        assert!(text.contains("\"event\":\"shown\""));
        assert!(text.contains("\"event\":\"access\""));
    }
}
