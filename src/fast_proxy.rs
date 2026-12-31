//! Proxying for the fast path: requests without a body or with a
//! `Content-Length` body, forwarded over per-worker keep-alive connections to
//! the upstream.
//!
//! One task reads the client, writes the upstream, reads the upstream, and
//! writes the client, so no other thread or task is involved. Header, retry,
//! timeout, and status rules are the same as in [`crate::proxy`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::{poll_fn, Future as _};
use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use http::header::{
    HeaderName, CONNECTION, CONTENT_LENGTH, DATE, SERVER, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::compress::{self, Gzip};
use crate::fast::{parse_length, Connection, Facts, Next, Request, Transport, WaitError};
use crate::framing::FramingScanner;
use crate::http_util::{
    apply_server_header, error_response, server_header_value, write_head_fields, write_header,
    write_status_line,
};
use crate::model::{RouteConfig, Scheme, UpstreamConfig};

/// Buffer kept with every upstream connection.
const HEAD_BUFFER: usize = 8 * 1024;
/// Buffer used while a large response body is relayed.
const BODY_BUFFER: usize = 64 * 1024;
/// Buffer used while a request body is relayed that did not arrive with its head.
const UPLOAD_BUFFER: usize = 32 * 1024;
/// While compressing, output and input collected before they are sent on. The
/// second also bounds the work done at a stretch.
const GATHER_OUTPUT: usize = 16 * 1024;
const GATHER_INPUT: usize = 128 * 1024;
/// Largest accepted upstream response head.
const MAX_RESPONSE_HEAD: usize = 256 * 1024;
const MAX_RESPONSE_HEADERS: usize = 128;
/// Longest chunk-size or trailer line in an upstream response.
const MAX_CHUNK_LINE: usize = 8 * 1024;

struct Upstream {
    stream: TcpStream,
    buffer: Vec<u8>,
    start: usize,
    end: usize,
}

impl Upstream {
    /// Forget the used bytes and prepare for a large body.
    fn make_room(&mut self) {
        self.start = 0;
        self.end = 0;
        if self.buffer.len() < BODY_BUFFER {
            self.buffer.resize(BODY_BUFFER, 0);
        }
    }

    /// Replace the used bytes with more of the body, if it is here already.
    fn read_available(&mut self) -> bool {
        self.make_room();
        // The end of the stream and errors show up again on the next read.
        self.end = self.stream.try_read(&mut self.buffer).unwrap_or(0);
        self.end > 0
    }
}

/// A pooled connection. `slot` counts against `max_idle_connections`.
struct Idle {
    upstream: Upstream,
    since: Instant,
    timeout: Duration,
    _slot: Slot,
}

struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(idle: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        // Dropping the slot undoes the increment when the pool is full.
        let taken = idle.fetch_add(1, Ordering::Relaxed);
        let slot = Slot(idle.clone());
        (taken < max).then_some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

thread_local! {
    static POOL: RefCell<HashMap<SocketAddr, Vec<Idle>>> = RefCell::new(HashMap::new());
}

/// Close pooled connections that expired or that the upstream closed.
pub fn sweep() {
    POOL.with_borrow_mut(|pool| {
        for idle in pool.values_mut() {
            idle.retain(Idle::is_usable);
        }
    });
}

/// Close all pooled connections of this worker.
pub fn clear() {
    POOL.with_borrow_mut(HashMap::clear);
}

impl Idle {
    fn is_usable(&self) -> bool {
        // Any readable byte, end of stream, or error means the connection
        // cannot carry another request.
        self.since.elapsed() < self.timeout
            && matches!(
                self.upstream.stream.try_read(&mut [0u8; 1]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock
            )
    }

    /// Ask the kernel instead of the event loop, which may not have seen yet
    /// that the upstream closed the connection.
    fn is_open_now(&self) -> bool {
        use rustix::net::{recv, RecvFlags};
        let flags = RecvFlags::PEEK | RecvFlags::DONTWAIT;
        matches!(
            recv(&self.upstream.stream, &mut [0u8; 1], flags),
            Err(rustix::io::Errno::AGAIN)
        )
    }
}

/// An idle connection to `target`. A request that cannot be repeated passes
/// `must_be_open`, to keep the chance of losing it to a closing upstream small.
fn take_pooled(target: &SocketAddr, must_be_open: bool) -> Option<Upstream> {
    POOL.with_borrow_mut(|pool| {
        let idle = pool.get_mut(target)?;
        while let Some(candidate) = idle.pop() {
            if candidate.is_usable() && (!must_be_open || candidate.is_open_now()) {
                return Some(candidate.upstream);
            }
        }
        None
    })
}

/// How the end of an upstream response body is found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    Empty,
    Length(u64),
    Chunked,
    UntilClose,
}

struct ResponseHead {
    status: StatusCode,
    framing: Framing,
    reusable: bool,
    /// Compression level, when the body is compressed on its way.
    gzip: Option<u32>,
}

/// The part of a request body that is still on its way to the upstream after
/// the request head was sent.
struct Upload {
    /// Bytes the client has not sent yet.
    unread: u64,
    chunk: Vec<u8>,
    /// Bytes in `chunk` the upstream has not taken yet.
    unsent: Range<usize>,
    /// The upload was given up.
    stopped: bool,
    waiting_for_client: bool,
    /// Last time any byte moved; `None` when the body arrived with the head.
    progress: Option<Instant>,
}

impl Upload {
    fn new(unread: u64) -> Self {
        Upload {
            unread,
            chunk: Vec::new(),
            unsent: 0..0,
            stopped: false,
            waiting_for_client: false,
            progress: (unread > 0).then(Instant::now),
        }
    }

    fn is_active(&self) -> bool {
        !self.stopped && (self.unread > 0 || !self.unsent.is_empty())
    }

    /// The upstream received the whole body.
    fn is_complete(&self) -> bool {
        !self.stopped && self.unread == 0 && self.unsent.is_empty()
    }

    /// Move bytes until both sides would block or the body ends. An upstream
    /// that stops reading only stops the upload: it may still answer.
    fn advance<S: Transport>(
        &mut self,
        cx: &mut Context<'_>,
        client: &mut S,
        upstream: &mut TcpStream,
    ) -> Result<(), WaitError> {
        while self.is_active() {
            match self.poll_step(cx, client, upstream) {
                Poll::Ready(Ok(())) => self.progress = Some(Instant::now()),
                Poll::Ready(Err(error)) => {
                    self.stopped = true;
                    return Err(error);
                }
                Poll::Pending => return Ok(()),
            }
        }
        self.chunk = Vec::new();
        Ok(())
    }

    fn poll_step<S: Transport>(
        &mut self,
        cx: &mut Context<'_>,
        client: &mut S,
        upstream: &mut TcpStream,
    ) -> Poll<Result<(), WaitError>> {
        self.waiting_for_client = self.unsent.is_empty();
        if !self.waiting_for_client {
            let unsent = &self.chunk[self.unsent.clone()];
            match ready!(Pin::new(upstream).poll_write(cx, unsent)) {
                Ok(written) if written > 0 => self.unsent.start += written,
                _ => self.stopped = true,
            }
            return Poll::Ready(Ok(()));
        }
        // Never read past the body: the next request may follow it.
        let limit = self.unread.min(UPLOAD_BUFFER as u64) as usize;
        if self.chunk.len() < limit {
            self.chunk.resize(limit, 0);
        }
        let mut space = ReadBuf::new(&mut self.chunk[..limit]);
        let read = ready!(Pin::new(client).poll_read(cx, &mut space));
        let read = read.map_or(0, |()| space.filled().len());
        if read == 0 {
            return Poll::Ready(Err(WaitError::ClientGone));
        }
        self.unread -= read as u64;
        self.unsent = 0..read;
        Poll::Ready(Ok(()))
    }
}

/// How long the upstream may stay silent, and the client while it still owes
/// part of the body.
#[derive(Clone, Copy)]
struct Limits {
    upstream: Duration,
    client: Duration,
}

#[derive(Debug, PartialEq, Eq)]
enum HeadError {
    Invalid,
}

impl<S: Transport> Connection<'_, S> {
    pub(crate) async fn proxy(
        &mut self,
        facts: &mut Facts<'_>,
        route: &RouteConfig,
        config: &UpstreamConfig,
        scheme: Scheme,
    ) -> io::Result<Next> {
        self.shared.metrics.record_request_received();
        let request = facts.request;
        // The start of the body, often all of it, is sent along with the head.
        let first_bytes = self.upstream_request(facts, scheme);
        let length = request.content_length.unwrap_or(0);
        let mut upload = Upload::new(length - self.buffered_body(request).len() as u64);

        // Any other request may have had an effect even if no answer came, so
        // it is sent only once (PX-08).
        let repeatable = length == 0 && !matches!(request.method, "POST" | "PATCH");
        let mut retries_left = if repeatable { config.max_retries } else { 0 };
        let mut pooled = take_pooled(&config.target, !repeatable);
        let answered = loop {
            let attempt = self
                .attempt(
                    facts,
                    route,
                    config,
                    pooled.take(),
                    &first_bytes,
                    &mut upload,
                )
                .await;
            match attempt {
                Err(WaitError::TimedOut | WaitError::Failed) if retries_left > 0 => {
                    retries_left -= 1;
                }
                other => break other,
            }
        };
        let (upstream, head) = match answered {
            Ok(answered) => answered,
            Err(WaitError::ClientGone) => return Err(io::ErrorKind::ConnectionAborted.into()),
            Err(error) => {
                let status = match error {
                    WaitError::TimedOut => StatusCode::GATEWAY_TIMEOUT,
                    WaitError::ClientSlow => StatusCode::REQUEST_TIMEOUT,
                    _ => StatusCode::BAD_GATEWAY,
                };
                self.body_unread = upload.unread > 0;
                facts.close |= self.body_unread;
                let response = error_response(status);
                return self
                    .send_error(facts, route, response, Some(config.target))
                    .await;
            }
        };
        let limits = Limits {
            upstream: config.idle_timeout,
            client: route.body_read_timeout,
        };
        let mut bytes = 0;
        let sent = self
            .relay(upstream, &head, config, &mut upload, limits, &mut bytes)
            .await;
        self.body_unread = upload.unread > 0;
        self.finish_request(facts, head.status, sent, bytes, Some(config.target))
    }

    /// Send the request once and read the response head into `self.out`.
    async fn attempt(
        &mut self,
        facts: &mut Facts<'_>,
        route: &RouteConfig,
        config: &UpstreamConfig,
        pooled: Option<Upstream>,
        first_bytes: &[u8],
        upload: &mut Upload,
    ) -> Result<(Upstream, ResponseHead), WaitError> {
        let limits = Limits {
            upstream: route.response_timeout.unwrap_or(config.response_timeout),
            client: route.body_read_timeout,
        };
        let deadline = Instant::now() + limits.upstream;
        // A repeated request starts afresh; it never has a body.
        upload.stopped = false;
        let mut upstream = match pooled {
            Some(upstream) => upstream,
            None => {
                let limit = deadline.min(Instant::now() + config.connect_timeout);
                let mut connect = Box::pin(TcpStream::connect(config.target));
                let stream = self
                    .while_connected(limit, |cx| connect.as_mut().poll(cx))
                    .await?;
                let _ = stream.set_nodelay(true);
                Upstream {
                    stream,
                    buffer: vec![0; HEAD_BUFFER],
                    start: 0,
                    end: 0,
                }
            }
        };

        let mut unsent = first_bytes;
        while !unsent.is_empty() {
            let stream = &mut upstream.stream;
            let written = self
                .while_connected(deadline, |cx| Pin::new(&mut *stream).poll_write(cx, unsent))
                .await;
            match written {
                Ok(written) if written > 0 => unsent = &unsent[written..],
                Ok(_) | Err(WaitError::Failed) => {
                    // It may have answered before it stopped reading.
                    upload.stopped = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }

        loop {
            if upstream.end == upstream.buffer.len() {
                if upstream.buffer.len() >= MAX_RESPONSE_HEAD {
                    return Err(WaitError::Failed);
                }
                upstream.buffer.resize(upstream.buffer.len() * 2, 0);
            }
            let read = self
                .read_upstream(&mut upstream, upload, deadline, limits)
                .await?;
            if read == 0 {
                return Err(WaitError::Failed);
            }
            // An answer that overtakes the body ends the connection after it.
            let close = facts.close || upload.unread > 0;
            // Interim responses are consumed here, one after another.
            loop {
                let received = &upstream.buffer[upstream.start..upstream.end];
                let parsed = self
                    .parse_response(received, facts, route, close)
                    .map_err(|HeadError::Invalid| WaitError::Failed)?;
                let Some((len, head)) = parsed else { break };
                upstream.start += len;
                if let Some(mut head) = head {
                    facts.close = close;
                    // Leftovers of this body would become the next request.
                    head.reusable &= upload.is_complete();
                    return Ok((upstream, head));
                }
            }
        }
    }

    /// Read from the upstream while the request body, if any is left, moves on.
    /// Progress of the upload extends the deadline.
    async fn read_upstream(
        &mut self,
        upstream: &mut Upstream,
        upload: &mut Upload,
        deadline: Instant,
        limits: Limits,
    ) -> Result<usize, WaitError> {
        let Upstream {
            stream,
            buffer,
            end,
            ..
        } = upstream;
        if upload.is_active() {
            let Connection {
                stream: client,
                timer,
                ..
            } = self;
            let read = poll_fn(|cx| {
                upload.advance(cx, client, stream)?;
                let mut space = ReadBuf::new(&mut buffer[*end..]);
                if let Poll::Ready(read) = Pin::new(&mut *stream).poll_read(cx, &mut space) {
                    let read = read.map(|()| Some(space.filled().len()));
                    return Poll::Ready(read.map_err(|_| WaitError::Failed));
                }
                if !upload.is_active() {
                    return Poll::Ready(Ok(None));
                }
                let progress = upload.progress.unwrap_or(deadline);
                let (deadline, late) = if upload.waiting_for_client {
                    (progress + limits.client, WaitError::ClientSlow)
                } else {
                    (
                        deadline.max(progress + limits.upstream),
                        WaitError::TimedOut,
                    )
                };
                if timer.poll_expired(cx, deadline) {
                    return Poll::Ready(Err(late));
                }
                Poll::Pending
            })
            .await?;
            if let Some(read) = read {
                *end += read;
                return Ok(read);
            }
        }
        let deadline = match upload.progress {
            Some(progress) => deadline.max(progress + limits.upstream),
            None => deadline,
        };
        let read = self
            .while_connected(deadline, |cx| {
                let mut space = ReadBuf::new(&mut buffer[*end..]);
                Pin::new(&mut *stream)
                    .poll_read(cx, &mut space)
                    .map_ok(|()| space.filled().len())
            })
            .await?;
        *end += read;
        Ok(read)
    }

    /// Build the upstream request head (HTTP-10, PX-05/06), followed by the
    /// part of the body that is already here.
    fn upstream_request(&self, facts: &Facts<'_>, scheme: Scheme) -> Vec<u8> {
        let request = facts.request;
        let body = &self.buffer[self.buffered_body(request)];
        let mut out = Vec::with_capacity(request.head.len() + 160 + body.len());
        out.extend_from_slice(request.method.as_bytes());
        out.push(b' ');
        let target = self.target(request);
        // An empty query is dropped, as on the general path.
        out.extend_from_slice(match target.strip_suffix(b"?") {
            Some(path) if !path.contains(&b'?') => path,
            _ => target,
        });
        out.extend_from_slice(b" HTTP/1.1\r\n");
        self.copy_request_headers(request, &mut out);
        let _ = write!(
            out,
            "x-forwarded-for: {}\r\nx-forwarded-proto: {}\r\n",
            facts.client_ip,
            scheme.as_str()
        );
        write_header(&mut out, b"x-forwarded-host", self.host(request));
        if let Some(length) = request.content_length {
            let _ = write!(out, "content-length: {length}\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(body);
        out
    }

    fn copy_request_headers(&self, request: &Request, out: &mut Vec<u8>) {
        const DROPPED: [&str; 11] = [
            "connection",
            "keep-alive",
            "proxy-connection",
            "te",
            "trailer",
            "x-forwarded-for",
            "x-forwarded-proto",
            "x-forwarded-host",
            "forwarded",
            "content-length",
            "transfer-encoding",
        ];
        let mut headers = [httparse::EMPTY_HEADER; crate::fast::MAX_HEADERS];
        let mut parsed = httparse::Request::new(&mut headers);
        if parsed.parse(&self.buffer[request.head.clone()]).is_err() {
            // The same bytes were parsed before, so this cannot happen.
            return;
        }
        for header in parsed.headers.iter() {
            if !DROPPED
                .iter()
                .any(|name| header.name.eq_ignore_ascii_case(name))
            {
                write_header(out, header.name.as_bytes(), header.value);
            }
        }
    }

    /// Parse an upstream response head and write the client's head to
    /// `self.out`. Returns the head length, and no head for interim responses.
    fn parse_response(
        &mut self,
        received: &[u8],
        facts: &Facts<'_>,
        route: &RouteConfig,
        close: bool,
    ) -> Result<Option<(usize, Option<ResponseHead>)>, HeadError> {
        let mut headers = [httparse::EMPTY_HEADER; MAX_RESPONSE_HEADERS];
        let mut parsed = httparse::Response::new(&mut headers);
        let (len, mut head) =
            match parse_response_head(&mut parsed, received, facts.request.is_head)? {
                None => return Ok(None),
                Some((len, None)) => return Ok(Some((len, None))),
                Some((len, Some(head))) => (len, head),
            };
        let status = head.status;

        let config = &self.shared.config;
        let server_ops = &config.servers[facts.server].headers;
        let server_header = config.http.server_header;
        self.out.clear();
        let compression = config.compression.as_ref();
        let as_is = server_ops.is_empty() && route.headers.is_empty() && compression.is_none();
        let has_date = if as_is {
            write_response_head(&mut self.out, &head, parsed.headers, server_header)
        } else {
            let mut headers = response_headers(&head, parsed.headers);
            server_ops.apply(&mut headers);
            route.headers.apply(&mut headers);
            if let Some(options) = compression {
                let accepted = facts.request.accepts_gzip();
                if compress::negotiate(options, accepted, status, &mut headers) {
                    head.gzip = Some(options.level);
                }
            }
            apply_server_header(&mut headers, server_header);
            write_head_fields(&mut self.out, status, &headers);
            headers.contains_key(DATE)
        };
        // A body that ends with the connection is sent chunked, so the client
        // can tell a complete body from a truncated one.
        if matches!(head.framing, Framing::Chunked | Framing::UntilClose)
            || (head.gzip.is_some() && head.framing != Framing::Empty)
        {
            self.out
                .extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
        self.finish_head(!has_date, close);
        Ok(Some((len, Some(head))))
    }

    /// Send `self.out` and stream the response body to the client, counting its
    /// bytes in `total`.
    async fn relay(
        &mut self,
        mut upstream: Upstream,
        head: &ResponseHead,
        config: &UpstreamConfig,
        upload: &mut Upload,
        limits: Limits,
        total: &mut u64,
    ) -> io::Result<()> {
        let mut scanner = FramingScanner::for_chunked_body(MAX_CHUNK_LINE);
        let has_body = head.framing != Framing::Empty;
        let mut gzip = head.gzip.filter(|_| has_body).map(Gzip::new);
        let mut compressed = Vec::new();
        // Input compressed since the last write to the client.
        let mut gathered = 0;
        let mut remaining = match head.framing {
            Framing::Length(len) => len,
            _ => 0,
        };
        loop {
            let available = upstream.end - upstream.start;
            // Bytes without chunk sizes.
            let mut content = 0;
            let (take, done) = match head.framing {
                Framing::Empty => (0, true),
                Framing::Length(_) => {
                    let take = remaining.min(available as u64);
                    remaining -= take;
                    (take as usize, remaining == 0)
                }
                Framing::Chunked => {
                    let received = &upstream.buffer[upstream.start..upstream.end];
                    let take = scanner.feed_with(received, |data| {
                        content += data.len() as u64;
                        if let Some(gzip) = &mut gzip {
                            gzip.write(data, &mut compressed);
                        }
                    });
                    if scanner.is_lost() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    (take, scanner.body_done())
                }
                Framing::UntilClose => (available, false),
            };
            let mut body = upstream.start..upstream.start + take;
            upstream.start += take;
            if let Some(gzip) = &mut gzip {
                if head.framing != Framing::Chunked {
                    gzip.write(&upstream.buffer[body], &mut compressed);
                }
                gathered += take;
                if done {
                    gzip.finish(&mut compressed);
                } else if compressed.len() < GATHER_OUTPUT
                    && gathered < GATHER_INPUT
                    && upstream.read_available()
                {
                    // Fewer and fuller chunks than one per read.
                    continue;
                } else if !matches!(head.framing, Framing::Length(_)) {
                    // More may only come much later.
                    gzip.flush(&mut compressed);
                }
                gathered = 0;
                *total += compressed.len() as u64;
                self.push_chunk(&mut compressed);
                if done {
                    self.out.extend_from_slice(b"0\r\n\r\n");
                }
                body = 0..0;
            } else {
                *total += if head.framing == Framing::Chunked {
                    content
                } else {
                    take as u64
                };
                if head.framing == Framing::UntilClose && take > 0 {
                    let _ = write!(self.out, "{take:x}\r\n");
                }
            }
            let chunk_open = head.framing == Framing::UntilClose && !body.is_empty();
            let Upstream { stream, buffer, .. } = &mut upstream;
            self.write_out_while(&buffer[body], |cx, client| {
                // Failures also show up on the next read or write.
                let _ = upload.advance(cx, client, stream);
            })
            .await?;
            self.out.clear();
            if chunk_open {
                self.out.extend_from_slice(b"\r\n");
            }
            if done {
                break;
            }

            upstream.make_room();
            let deadline = Instant::now() + limits.upstream;
            let read = self
                .read_upstream(&mut upstream, upload, deadline, limits)
                .await;
            let read = match read {
                Ok(read) => read,
                Err(WaitError::TimedOut | WaitError::ClientSlow) => {
                    return Err(io::ErrorKind::TimedOut.into())
                }
                Err(_) => return Err(io::ErrorKind::ConnectionAborted.into()),
            };
            if read == 0 {
                if head.framing != Framing::UntilClose {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                if let Some(gzip) = &mut gzip {
                    gzip.finish(&mut compressed);
                    *total += compressed.len() as u64;
                    self.push_chunk(&mut compressed);
                }
                self.out.extend_from_slice(b"0\r\n\r\n");
                self.write_out(&[]).await?;
                break;
            }
        }
        // Extra bytes would be mistaken for the next response.
        if head.reusable && upstream.start == upstream.end {
            self.release(upstream, config);
        }
        Ok(())
    }

    /// Move `data` to the output as one chunk. An empty one would end the body.
    fn push_chunk(&mut self, data: &mut Vec<u8>) {
        if !data.is_empty() {
            let _ = write!(self.out, "{:x}\r\n", data.len());
            self.out.append(data);
            self.out.extend_from_slice(b"\r\n");
        }
    }

    fn release(&self, mut upstream: Upstream, config: &UpstreamConfig) {
        let Some(idle) = self.shared.proxy.idle_counter(&config.name) else {
            return;
        };
        let Some(slot) = Slot::take(idle, config.max_idle_connections) else {
            return;
        };
        upstream.start = 0;
        upstream.end = 0;
        if upstream.buffer.len() > HEAD_BUFFER {
            upstream.buffer = vec![0; HEAD_BUFFER];
        }
        let idle = Idle {
            upstream,
            since: Instant::now(),
            timeout: config.idle_timeout,
            _slot: slot,
        };
        POOL.with_borrow_mut(|pool| pool.entry(config.target).or_default().push(idle));
    }
}

/// Parse a response head. Returns its length, and no head for interim responses.
fn parse_response_head<'b>(
    parsed: &mut httparse::Response<'_, 'b>,
    received: &'b [u8],
    is_head: bool,
) -> Result<Option<(usize, Option<ResponseHead>)>, HeadError> {
    let len = match parsed.parse(received) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(_) => return Err(HeadError::Invalid),
    };
    let status = parsed
        .code
        .and_then(|code| StatusCode::from_u16(code).ok())
        .ok_or(HeadError::Invalid)?;
    // Upgrades are never requested, so 101 is a protocol error (PX-10).
    if status == StatusCode::SWITCHING_PROTOCOLS {
        return Err(HeadError::Invalid);
    }
    if status.is_informational() {
        return Ok(Some((len, None)));
    }
    let head = response_framing(status, parsed.version == Some(1), is_head, parsed.headers)?;
    Ok(Some((len, Some(head))))
}

/// Decide how the response body ends (RFC 9112 §6.3), rejecting ambiguity.
fn response_framing(
    status: StatusCode,
    http11: bool,
    is_head: bool,
    headers: &[httparse::Header<'_>],
) -> Result<ResponseHead, HeadError> {
    let mut length = None;
    let mut chunked = false;
    let mut close = false;
    for header in headers {
        if header.name.eq_ignore_ascii_case("content-length") {
            let value = parse_length(header.value).ok_or(HeadError::Invalid)?;
            if length.is_some_and(|seen| seen != value) {
                return Err(HeadError::Invalid);
            }
            length = Some(value);
        } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !http11 || !header.value.eq_ignore_ascii_case(b"chunked") {
                return Err(HeadError::Invalid);
            }
            chunked = true;
        } else if header.name.eq_ignore_ascii_case("connection") {
            close |= tokens(header.value).any(|token| token.eq_ignore_ascii_case(b"close"));
        }
    }
    if chunked && length.is_some() {
        return Err(HeadError::Invalid);
    }
    let bodyless =
        is_head || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED;
    let framing = match length {
        _ if bodyless => Framing::Empty,
        _ if chunked => Framing::Chunked,
        Some(0) => Framing::Empty,
        Some(len) => Framing::Length(len),
        None => Framing::UntilClose,
    };
    Ok(ResponseHead {
        status,
        framing,
        reusable: http11 && !close && framing != Framing::UntilClose,
        gzip: None,
    })
}

fn tokens(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value.split(|&b| b == b',').map(<[u8]>::trim_ascii)
}

/// Headers that end at this hop, plus those replaced by NERO.
fn is_dropped(name: &str, all: &[httparse::Header<'_>], status: StatusCode) -> bool {
    const DROPPED: [&HeaderName; 6] = [
        &CONNECTION,
        &TE,
        &TRAILER,
        &TRANSFER_ENCODING,
        &UPGRADE,
        &SERVER,
    ];
    if DROPPED
        .iter()
        .any(|dropped| name.eq_ignore_ascii_case(dropped.as_str()))
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("proxy-connection")
    {
        return true;
    }
    if name.eq_ignore_ascii_case(CONTENT_LENGTH.as_str()) {
        // Framing was taken from this header, so `Connection` cannot remove it.
        return status == StatusCode::NO_CONTENT;
    }
    all.iter()
        .filter(|header| header.name.eq_ignore_ascii_case("connection"))
        .flat_map(|header| tokens(header.value))
        .any(|token| token.eq_ignore_ascii_case(name.as_bytes()))
}

/// Copy the response head as is. Returns true when it contains `Date`.
fn write_response_head(
    out: &mut Vec<u8>,
    head: &ResponseHead,
    headers: &[httparse::Header<'_>],
    server_header: bool,
) -> bool {
    let mut has_date = false;
    let mut has_length = false;
    write_status_line(out, head.status);
    for header in headers {
        if is_dropped(header.name, headers, head.status) {
            continue;
        }
        if header.name.eq_ignore_ascii_case("content-length") {
            if has_length {
                continue;
            }
            has_length = true;
        }
        has_date |= header.name.eq_ignore_ascii_case("date");
        write_header(out, header.name.as_bytes(), header.value);
    }
    if server_header {
        write_header(out, b"server", server_header_value().as_bytes());
    }
    has_date
}

/// Like [`write_response_head`], as a map that can be changed.
fn response_headers(head: &ResponseHead, headers: &[httparse::Header<'_>]) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(headers.len() + 4);
    for header in headers {
        if is_dropped(header.name, headers, head.status) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(header.name.as_bytes()),
            HeaderValue::from_bytes(header.value),
        ) {
            if name == CONTENT_LENGTH {
                // Repeated lengths are equal, but may be spelled differently.
                map.entry(name).or_insert(value);
            } else {
                map.append(name, value);
            }
        }
    }
    map
}

/// Check one upstream response. Panics when a property is broken.
#[cfg(any(fuzzing, test))]
pub(crate) fn check_response(received: &[u8], is_head: bool) {
    let mut fields = [httparse::EMPTY_HEADER; MAX_RESPONSE_HEADERS];
    let mut parsed = httparse::Response::new(&mut fields);
    let Ok(Some((len, Some(head)))) = parse_response_head(&mut parsed, received, is_head) else {
        return;
    };
    assert!(len <= received.len());

    // Both ways to write the head must give the client the same fields.
    let mut copied = Vec::new();
    write_response_head(&mut copied, &head, parsed.headers, false);
    let mut mapped = Vec::new();
    let map = response_headers(&head, parsed.headers);
    write_head_fields(&mut mapped, head.status, &map);
    if matches!(head.framing, Framing::Chunked | Framing::UntilClose) {
        for out in [&mut copied, &mut mapped] {
            out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
    }
    let read_back = |out: &mut Vec<u8>| {
        out.extend_from_slice(b"\r\n");
        let mut fields = [httparse::EMPTY_HEADER; MAX_RESPONSE_HEADERS + 1];
        let mut client = httparse::Response::new(&mut fields);
        let (end, seen) = parse_response_head(&mut client, out, is_head)
            .expect("a valid head")
            .expect("a complete head");
        assert_eq!(end, out.len(), "the head ends early");
        let expected = match head.framing {
            Framing::UntilClose => Framing::Chunked,
            other => other,
        };
        let seen = seen.expect("a final response");
        assert_eq!((seen.status, seen.framing), (head.status, expected));
        let mut fields: Vec<_> = client
            .headers
            .iter()
            .map(|field| (field.name.to_ascii_lowercase(), field.value.to_vec()))
            .collect();
        fields.sort();
        // Checked without the parser above, which may share its mistakes.
        let count = |name: &str| fields.iter().filter(|(field, _)| field == name).count();
        let framings = count("content-length") + count("transfer-encoding");
        assert!(framings <= 1, "the client gets two framings");
        fields
    };
    assert_eq!(read_back(&mut copied), read_back(&mut mapped));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framing(
        status: u16,
        head: bool,
        raw: &[(&str, &str)],
    ) -> Result<(Framing, bool), HeadError> {
        let headers: Vec<_> = raw
            .iter()
            .map(|(name, value)| httparse::Header {
                name,
                value: value.as_bytes(),
            })
            .collect();
        response_framing(StatusCode::from_u16(status).unwrap(), true, head, &headers)
            .map(|head| (head.framing, head.reusable))
    }

    #[test]
    fn response_framing_follows_the_rfc() {
        let length = ("Content-Length", "5");
        let chunked = ("Transfer-Encoding", "chunked");
        assert_eq!(
            framing(200, false, &[length]),
            Ok((Framing::Length(5), true))
        );
        assert_eq!(framing(200, true, &[length]), Ok((Framing::Empty, true)));
        assert_eq!(framing(304, false, &[length]), Ok((Framing::Empty, true)));
        assert_eq!(
            framing(200, false, &[chunked]),
            Ok((Framing::Chunked, true))
        );
        assert_eq!(framing(200, false, &[]), Ok((Framing::UntilClose, false)));
        assert_eq!(
            framing(200, false, &[length, ("Connection", "x, Close")]),
            Ok((Framing::Length(5), false))
        );
    }

    #[test]
    fn ambiguous_responses_are_rejected() {
        for raw in [
            &[("Content-Length", "5"), ("Content-Length", "6")][..],
            &[("Content-Length", "5"), ("Transfer-Encoding", "chunked")],
            &[("Content-Length", "+5")],
            &[("Transfer-Encoding", "gzip, chunked")],
        ] {
            assert_eq!(framing(200, false, raw), Err(HeadError::Invalid), "{raw:?}");
        }
    }

    #[test]
    fn idle_slots_are_bounded_and_returned() {
        let idle = Arc::new(AtomicUsize::new(0));
        let first = Slot::take(&idle, 1).unwrap();
        assert!(Slot::take(&idle, 1).is_none());
        drop(first);
        assert!(Slot::take(&idle, 1).is_some());
    }
}
