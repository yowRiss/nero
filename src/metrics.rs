//! Lock-free runtime counters (PRD §5.12, Tech Design §7).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Monitoring counters shared by every connection. Admin requests are never
/// counted; counters persist for the lifetime of the process.
#[derive(Debug)]
pub struct Metrics {
    /// Counters updated by every request, split so that threads do not compete
    /// for one cache line.
    requests: [RequestCounters; SHARDS],
    active_connections: AtomicU64,
    accepted_connections: AtomicU64,
    failed_requests: AtomicU64,
    next_request_id: AtomicU64,
    started: Instant,
}

const SHARDS: usize = 16;

#[derive(Debug, Default)]
#[repr(align(64))]
struct RequestCounters {
    received: AtomicU64,
    sent: AtomicU64,
}

/// The counter shard of the current thread.
fn shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: usize = NEXT.fetch_add(1, Ordering::Relaxed) % SHARDS;
    }
    SHARD.with(|shard| *shard)
}

/// A plain snapshot of the counters for the admin API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub requests_received: u64,
    pub responses_sent: u64,
    pub active_connections: u64,
    pub accepted_connections: u64,
    pub failed_requests: u64,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Metrics {
            requests: Default::default(),
            active_connections: AtomicU64::new(0),
            accepted_connections: AtomicU64::new(0),
            failed_requests: AtomicU64::new(0),
            next_request_id: AtomicU64::new(1),
            started: Instant::now(),
        })
    }

    pub fn requests_received(&self) -> u64 {
        let received = |shard: &RequestCounters| shard.received.load(Ordering::Relaxed);
        self.requests.iter().map(received).sum()
    }

    pub fn responses_sent(&self) -> u64 {
        let sent = |shard: &RequestCounters| shard.sent.load(Ordering::Relaxed);
        self.requests.iter().map(sent).sum()
    }

    pub fn record_request_received(&self) {
        self.requests[shard()]
            .received
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_response_sent(&self) {
        self.requests[shard()].sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_failed_request(&self) {
        self.failed_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_accepted_connection(&self) {
        self.accepted_connections.fetch_add(1, Ordering::Relaxed);
        self.active_connections.fetch_add(1, Ordering::AcqRel);
    }

    pub fn record_closed_connection(&self) {
        // Saturating decrement: a logic bug must never wrap the gauge.
        let mut current = self.active_connections.load(Ordering::Acquire);
        loop {
            let next = current.saturating_sub(1);
            match self.active_connections.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    /// Next unique request identifier (starts at 1).
    pub fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            requests_received: self.requests_received(),
            responses_sent: self.responses_sent(),
            active_connections: self.active_connections.load(Ordering::Acquire),
            accepted_connections: self.accepted_connections.load(Ordering::Relaxed),
            failed_requests: self.failed_requests.load(Ordering::Relaxed),
        }
    }
}

/// RAII guard that keeps `active_connections` accurate even if a connection
/// task ends early, is cancelled, or panics.
#[derive(Debug)]
pub struct ConnectionGuard {
    metrics: Arc<Metrics>,
}

impl ConnectionGuard {
    pub fn new(metrics: Arc<Metrics>) -> Self {
        metrics.record_accepted_connection();
        ConnectionGuard { metrics }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.metrics.record_closed_connection();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_and_guard() {
        let m = Metrics::new();
        m.record_accepted_connection();
        {
            let _g = ConnectionGuard::new(m.clone());
            let s = m.snapshot();
            assert_eq!(s.accepted_connections, 2);
            assert_eq!(s.active_connections, 2);
        }
        assert_eq!(m.snapshot().active_connections, 1);
        m.record_request_received();
        m.record_response_sent();
        m.record_failed_request();
        let s = m.snapshot();
        assert_eq!(s.requests_received, 1);
        assert_eq!(s.responses_sent, 1);
        assert_eq!(s.failed_requests, 1);
        assert_eq!(m.next_request_id(), 1);
        assert_eq!(m.next_request_id(), 2);
    }
}
