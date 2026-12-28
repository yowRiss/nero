//! Connection IO wrapper that enforces NERO's header-read, body-read, and write
//! timeouts (PRD HTTP-04, HTTP-02).
//!
//! Hyper does not expose separate header and body deadlines, so timeouts are
//! applied at the byte-stream layer:
//!
//! * **Header read** — from the first byte of a request until the end of its
//!   headers, a single total deadline of `timeouts.header_read`. On timeout a
//!   `408 Request Timeout` is written before the connection closes.
//! * **Request body read** — while the request body is being polled by a
//!   handler (tracked by [`WatchBody`]), each read has
//!   `route.body_read_timeout` (default `timeouts.body_read`).
//! * **Keep-alive idle** — enforced by the connection task using
//!   [`IoState::notified`] and [`IoState::is_idle`], so it resets exactly when
//!   a request starts or its response finishes.
//! * **Write** — each write/flush operation has `timeouts.write`.
//!
//! The header deadline is the only fixed-deadline timer in the read path; the
//! body deadline is per-read and is disarmed when the body is not being polled.
//! This keeps idle connections and slow upstream responses from being cut short
//! by the body-read timeout.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use http_body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::{sleep_until, Instant, Sleep};

use crate::model::Timeouts;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Header,
    Active,
}

struct Inner {
    phase: Phase,
    /// Deadline for the header-read phase. `None` while Idle/Active.
    deadline: Option<Instant>,
    body_read: Duration,
}

/// Shared timeout state for one connection. Cloned into the request service so
/// it can mark request/response transitions.
pub struct IoState {
    inner: Mutex<Inner>,
    timeouts: Timeouts,
    response_ready: AtomicBool,
    read_timed_out: AtomicBool,
    ambiguous_framing: AtomicBool,
    body_reading: AtomicBool,
    idle_notify: Notify,
    /// Largest raw request head the framing scanner will buffer.
    header_scan_limit: usize,
}

impl std::fmt::Debug for IoState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoState")
            .field("phase", &self.phase_and_deadline().0)
            .field(
                "response_ready",
                &self.response_ready.load(Ordering::Relaxed),
            )
            .field("body_reading", &self.body_reading.load(Ordering::Relaxed))
            .finish()
    }
}

impl IoState {
    pub fn new(timeouts: &Timeouts, max_header_bytes: usize) -> Arc<Self> {
        Arc::new(IoState {
            inner: Mutex::new(Inner {
                phase: Phase::Idle,
                deadline: None,
                body_read: timeouts.body_read,
            }),
            timeouts: *timeouts,
            response_ready: AtomicBool::new(false),
            read_timed_out: AtomicBool::new(false),
            ambiguous_framing: AtomicBool::new(false),
            body_reading: AtomicBool::new(false),
            idle_notify: Notify::new(),
            header_scan_limit: max_header_bytes.saturating_add(4).min(4 * 1024 * 1024),
        })
    }

    /// Use a route-specific body-read timeout for the current request.
    pub fn set_body_read_timeout(&self, timeout: Duration) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.body_read = timeout;
        }
    }

    /// Headers for a request have been parsed and the service is starting.
    pub fn request_started(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.phase = Phase::Active;
            inner.deadline = None;
        }
        self.body_reading.store(false, Ordering::Relaxed);
        self.idle_notify.notify_one();
    }

    /// A response is ready to be written to the client.
    pub fn response_ready(&self) {
        self.response_ready.store(true, Ordering::Relaxed);
    }

    /// The response body has been fully written (or dropped).
    pub fn response_done(&self) {
        self.response_ready.store(false, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            inner.phase = Phase::Idle;
            inner.deadline = None;
        }
        self.body_reading.store(false, Ordering::Relaxed);
        self.idle_notify.notify_one();
    }

    /// True while the connection is between requests.
    pub fn is_idle(&self) -> bool {
        self.phase_and_deadline().0 == Phase::Idle
    }

    /// Resolves the next time a request starts or a response finishes, so the
    /// connection task can reset its keep-alive idle timer.
    pub async fn notified(&self) {
        self.idle_notify.notified().await;
    }

    /// True if a read on this connection hit a timeout.
    pub fn read_timed_out(&self) -> bool {
        self.read_timed_out.load(Ordering::Relaxed)
    }

    /// Headers for the current request carried both `Content-Length` and
    /// `Transfer-Encoding` (ambiguous framing). Hyper strips one of them from
    /// the parsed headers, so the raw header block is inspected by the IO layer
    /// and reported here.
    pub fn take_ambiguous_framing(&self) -> bool {
        self.ambiguous_framing.swap(false, Ordering::Relaxed)
    }

    fn flag_ambiguous_framing(&self) {
        self.ambiguous_framing.store(true, Ordering::Relaxed);
    }

    fn set_body_reading(&self, reading: bool) {
        self.body_reading.store(reading, Ordering::Relaxed);
    }

    fn is_body_reading(&self) -> bool {
        self.body_reading.load(Ordering::Relaxed)
    }

    fn is_response_ready(&self) -> bool {
        self.response_ready.load(Ordering::Relaxed)
    }

    fn body_read(&self) -> Duration {
        self.inner
            .lock()
            .map(|i| i.body_read)
            .unwrap_or(self.timeouts.body_read)
    }

    fn header_read(&self) -> Duration {
        self.timeouts.header_read
    }

    fn phase_and_deadline(&self) -> (Phase, Option<Instant>) {
        match self.inner.lock() {
            Ok(i) => (i.phase, i.deadline),
            Err(_) => (Phase::Active, None),
        }
    }

    fn force_deadline(&self, deadline: Instant) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.deadline = Some(deadline);
        }
    }
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    if buf.len() < 4 {
        return None;
    }
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Header name checks on a raw request head for ambiguous framing (HTTP-08).
fn head_has_ambiguous_framing(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let mut has_cl = false;
    let mut has_te = false;
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, _)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("content-length") {
                has_cl = true;
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                has_te = true;
            }
        }
    }
    has_cl && has_te
}

/// Wraps an async stream with NERO's connection timeouts. Use with
/// `hyper_util::rt::TokioIo`.
pub struct TimeoutIo<S> {
    inner: S,
    state: Arc<IoState>,
    read_sleep: Option<Pin<Box<Sleep>>>,
    /// Mode and deadline of the armed read timer:
    /// `(1, deadline)` for the header phase, `(2, deadline)` for an in-progress
    /// request body read.
    read_armed: Option<(u8, Instant)>,
    header_buf: Vec<u8>,
    write_sleep: Option<Pin<Box<Sleep>>>,
    write_armed: bool,
}

impl<S> TimeoutIo<S> {
    pub fn new(inner: S, state: Arc<IoState>) -> Self {
        TimeoutIo {
            inner,
            state,
            read_sleep: None,
            read_armed: None,
            header_buf: Vec::new(),
            write_sleep: None,
            write_armed: false,
        }
    }

    pub fn state(&self) -> &Arc<IoState> {
        &self.state
    }

    /// Feed bytes seen on the read path into the header state machine.
    fn observe_read(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let state = self.state.clone();
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        match inner.phase {
            Phase::Idle => {
                inner.phase = Phase::Header;
                inner.deadline = Some(Instant::now() + state.timeouts.header_read);
                self.header_buf.clear();
                self.header_buf.extend_from_slice(data);
                self.check_request_head(&mut inner, &state);
            }
            Phase::Header => {
                // Bound the scan buffer; oversized heads are rejected by hyper.
                if self.header_buf.len() < state.header_scan_limit {
                    let remaining = state.header_scan_limit - self.header_buf.len();
                    let take = data.len().min(remaining);
                    self.header_buf.extend_from_slice(&data[..take]);
                }
                self.check_request_head(&mut inner, &state);
            }
            Phase::Active => {}
        }
    }

    fn check_request_head(&mut self, inner: &mut Inner, state: &IoState) {
        if let Some(pos) = find_crlfcrlf(&self.header_buf) {
            if head_has_ambiguous_framing(&self.header_buf[..pos + 4]) {
                state.flag_ambiguous_framing();
            }
            self.header_buf.clear();
            inner.phase = Phase::Active;
            inner.deadline = None;
        }
    }

    fn arm_read_timer(&mut self, deadline: Instant) {
        match &mut self.read_sleep {
            Some(sleep) => sleep.as_mut().reset(deadline),
            None => self.read_sleep = Some(Box::pin(sleep_until(deadline))),
        }
    }

    fn arm_write_timer(&mut self, deadline: Instant) {
        match &mut self.write_sleep {
            Some(sleep) => sleep.as_mut().reset(deadline),
            None => self.write_sleep = Some(Box::pin(sleep_until(deadline))),
        }
    }

    fn read_sleep_poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.read_sleep {
            Some(sleep) => sleep.as_mut().poll(cx),
            None => Poll::Pending,
        }
    }

    fn write_sleep_poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.write_sleep {
            Some(sleep) => sleep.as_mut().poll(cx),
            None => Poll::Pending,
        }
    }
}

impl<S: AsyncWrite + Unpin> TimeoutIo<S> {
    fn handle_header_timeout(&mut self, cx: &mut Context<'_>) -> io::Error {
        self.state.read_timed_out.store(true, Ordering::Relaxed);
        self.send_408(cx);
        io::Error::new(io::ErrorKind::TimedOut, "header read timeout")
    }

    /// Write an explicit 408 response for a slow client before closing.
    fn send_408(&mut self, cx: &mut Context<'_>) {
        if self.state.is_response_ready() || self.state.phase_and_deadline().0 != Phase::Header {
            return;
        }
        self.state.response_ready();
        let response: &[u8] =
            b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        let mut remaining = response;
        for _ in 0..4 {
            if remaining.is_empty() {
                break;
            }
            match Pin::new(&mut self.inner).poll_write(cx, remaining) {
                Poll::Ready(Ok(0)) => break,
                Poll::Ready(Ok(n)) => remaining = &remaining[n..],
                Poll::Ready(Err(_)) => break,
                Poll::Pending => break,
            }
        }
        let _ = Pin::new(&mut self.inner).poll_flush(cx);
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TimeoutIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let after = buf.filled().len();
                if after > before {
                    this.read_armed = None;
                    let data = buf.filled()[before..after].to_vec();
                    this.observe_read(&data);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => {
                this.read_armed = None;
                Poll::Ready(Err(e))
            }
            Poll::Pending => {
                let now = Instant::now();
                let (phase, deadline) = this.state.phase_and_deadline();
                // Determine whether a read deadline currently applies:
                // 1 = header phase (fixed total deadline), 2 = request body
                // being polled (per-read deadline), 0 = no read deadline.
                let mut mode = 0u8;
                let mut arm_deadline = None;
                match phase {
                    Phase::Header => {
                        let d = deadline.unwrap_or_else(|| {
                            let d = now + this.state.header_read();
                            this.state.force_deadline(d);
                            d
                        });
                        mode = 1;
                        arm_deadline = Some(d);
                    }
                    Phase::Active if this.state.is_body_reading() => {
                        mode = 2;
                        let d = match this.read_armed {
                            Some((2, d)) => d,
                            _ => now + this.state.body_read(),
                        };
                        arm_deadline = Some(d);
                    }
                    _ => {}
                }
                if let Some(deadline) = arm_deadline {
                    let keep = matches!(
                        this.read_armed,
                        Some((m, d)) if m == mode && (mode == 2 || d == deadline)
                    );
                    if !keep {
                        this.arm_read_timer(deadline);
                        this.read_armed = Some((mode, deadline));
                    }
                    if this.read_sleep_poll(cx).is_ready() {
                        let (phase_now, _) = this.state.phase_and_deadline();
                        let still_applies = match mode {
                            1 => phase_now == Phase::Header,
                            2 => phase_now == Phase::Active && this.state.is_body_reading(),
                            _ => false,
                        };
                        this.read_armed = None;
                        if still_applies {
                            if mode == 1 {
                                return Poll::Ready(Err(this.handle_header_timeout(cx)));
                            }
                            this.state.read_timed_out.store(true, Ordering::Relaxed);
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "request body read timeout",
                            )));
                        }
                    }
                } else {
                    this.read_armed = None;
                }
                Poll::Pending
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TimeoutIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !this.write_armed {
            let deadline = Instant::now() + this.state.timeouts.write;
            this.arm_write_timer(deadline);
            this.write_armed = true;
        }
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(result) => {
                this.write_armed = false;
                Poll::Ready(result)
            }
            Poll::Pending => {
                if this.write_sleep_poll(cx).is_ready() {
                    this.write_armed = false;
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "connection write timeout",
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.write_armed {
            let deadline = Instant::now() + this.state.timeouts.write;
            this.arm_write_timer(deadline);
            this.write_armed = true;
        }
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(result) => {
                this.write_armed = false;
                Poll::Ready(result)
            }
            Poll::Pending => {
                if this.write_sleep_poll(cx).is_ready() {
                    this.write_armed = false;
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "connection flush timeout",
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.write_armed {
            let deadline = Instant::now() + this.state.timeouts.write;
            this.arm_write_timer(deadline);
            this.write_armed = true;
        }
        match Pin::new(&mut this.inner).poll_shutdown(cx) {
            Poll::Ready(result) => {
                this.write_armed = false;
                Poll::Ready(result)
            }
            Poll::Pending => {
                if this.write_sleep_poll(cx).is_ready() {
                    this.write_armed = false;
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "connection shutdown timeout",
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !this.write_armed {
            let deadline = Instant::now() + this.state.timeouts.write;
            this.arm_write_timer(deadline);
            this.write_armed = true;
        }
        match Pin::new(&mut this.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(result) => {
                this.write_armed = false;
                Poll::Ready(result)
            }
            Poll::Pending => {
                if this.write_sleep_poll(cx).is_ready() {
                    this.write_armed = false;
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "connection write timeout",
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

/// Wraps a request body so the IO layer knows when the request body is
/// actually being polled (and should apply the body-read timeout).
pub struct WatchBody<B> {
    inner: B,
    state: Arc<IoState>,
}

impl<B> WatchBody<B> {
    pub fn new(inner: B, state: Arc<IoState>) -> Self {
        WatchBody { inner, state }
    }
}

impl<B> Drop for WatchBody<B> {
    fn drop(&mut self) {
        self.state.set_body_reading(false);
    }
}

impl<B> Body for WatchBody<B>
where
    B: Body + Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        this.state.set_body_reading(true);
        let result = Pin::new(&mut this.inner).poll_frame(cx);
        if !matches!(result, Poll::Pending) {
            this.state.set_body_reading(false);
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn timeouts() -> Timeouts {
        Timeouts {
            header_read: Duration::from_millis(80),
            body_read: Duration::from_millis(120),
            write: Duration::from_millis(80),
            keep_alive_idle: Duration::from_millis(150),
            tls_handshake: Duration::from_millis(100),
        }
    }

    #[tokio::test]
    async fn header_timeout_fires_and_writes_408() {
        let (client, server) = tokio::io::duplex(1024);
        let state = IoState::new(&timeouts(), 16 * 1024);
        let io = TimeoutIo::new(server, state.clone());
        let task = tokio::spawn(async move {
            let mut io = io;
            let mut buf = [0u8; 16];
            loop {
                match io.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
        });
        let mut client = client;
        tokio::time::sleep(Duration::from_millis(20)).await;
        tokio::io::AsyncWriteExt::write_all(&mut client, b"GET / HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), client.read(&mut buf)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    got.extend_from_slice(&buf[..n]);
                    if got.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&got);
        assert!(text.starts_with("HTTP/1.1 408"), "got: {text:?}");
        assert!(state.read_timed_out());
        let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
    }

    #[tokio::test]
    async fn idle_read_has_no_read_timer_but_header_does() {
        let (mut client, server) = tokio::io::duplex(1024);
        let state = IoState::new(&timeouts(), 16 * 1024);
        let mut io = TimeoutIo::new(server, state.clone());
        // While idle, a pending read is NOT timed out by the IO layer (the
        // connection task owns the keep-alive idle timer).
        let result =
            tokio::time::timeout(Duration::from_millis(400), io.read(&mut [0u8; 16])).await;
        assert!(result.is_err(), "idle read should stay pending: {result:?}");
        tokio::io::AsyncWriteExt::write_all(&mut client, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let n = io.read(&mut buf).await.unwrap();
        assert!(n > 0);
        let (phase, _) = io.state().phase_and_deadline();
        assert_eq!(phase, Phase::Active);
        assert!(!state.take_ambiguous_framing());
    }

    #[tokio::test]
    async fn body_reading_timeout_only_applies_while_body_is_polled() {
        let (mut client, server) = tokio::io::duplex(1024);
        let state = IoState::new(&timeouts(), 16 * 1024);
        let mut io = TimeoutIo::new(server, state.clone());
        state.request_started();
        // Not reading a body: a pending read must not hit body_read.
        let result =
            tokio::time::timeout(Duration::from_millis(300), io.read(&mut [0u8; 16])).await;
        assert!(
            result.is_err(),
            "pending read should not time out while not body-reading"
        );
        // Now mark body reading and try to read with a body timeout.
        state.set_body_reading(true);
        let result = tokio::time::timeout(Duration::from_millis(600), io.read(&mut [0u8; 16]))
            .await
            .expect("outer timeout")
            .expect_err("inner body read timeout");
        assert_eq!(result.kind(), io::ErrorKind::TimedOut);
        state.set_body_reading(false);
        let _ = &mut client;
    }

    #[tokio::test]
    async fn ambiguous_framing_is_detected() {
        let (_client, server) = tokio::io::duplex(1024);
        let state = IoState::new(&timeouts(), 16 * 1024);
        let mut io = TimeoutIo::new(server, state.clone());
        io.observe_read(
            b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        assert!(state.take_ambiguous_framing());
        assert!(!state.take_ambiguous_framing());
        let (_client2, server2) = tokio::io::duplex(1024);
        let state2 = IoState::new(&timeouts(), 16 * 1024);
        let mut io2 = TimeoutIo::new(server2, state2.clone());
        io2.observe_read(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(!state2.take_ambiguous_framing());
    }
}
