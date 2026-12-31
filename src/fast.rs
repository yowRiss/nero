//! Fast path for HTTP/1.1 connections, plain and TLS.
//!
//! Serves `GET` and `HEAD` requests for existing static files, and requests for
//! proxy routes with or without a `Content-Length` body, directly on the socket.
//! Everything else (chunked bodies, ranges, errors, redirects, upgrades,
//! `Expect`, HTTP/1.0, unusual syntax) is *not* handled here: the
//! connection is handed to the general hyper path together with the bytes that
//! were already read, before any part of that request was acted on.

use std::future::{poll_fn, Future};
use std::io::{self, IoSlice};
use std::net::{IpAddr, SocketAddr};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, Bytes};
use http::header::{HeaderName, DATE, IF_MODIFIED_SINCE, IF_NONE_MATCH};
use http::{HeaderMap, HeaderValue, Response, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, Interest, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, Sleep};
use tokio_rustls::server::TlsStream;

use crate::compress::AcceptEncoding;
use crate::file_cache::{self, CachedFile, FileContent};
use crate::http_util::{
    apply_server_header, error_page, if_none_match_matches, ip_denied, normalize_path,
    not_modified_since, rate_limited_response, write_date, write_head_fields, ResBody,
};
use crate::logger::{AccessRecord, FieldValue};
use crate::model::{LogLevel, RouteAction, RouteConfig, Scheme, UnknownHost};
use crate::server::{parse_host_header, resolve_client_ip, resolve_scheme, Binding, Shared};

/// Initial request buffer; most request heads fit.
const READ_BUFFER: usize = 4096;
/// Most headers parsed here; requests with more use the general path.
pub(crate) const MAX_HEADERS: usize = 100;
/// Bodies up to this size are copied behind the head, which is cheaper than a
/// vectored write.
const COPY_LIMIT: usize = 4 * 1024;
/// Most bytes per `sendfile` call, so one fast client cannot hog a worker.
const SENDFILE_CHUNK: u64 = 2 * 1024 * 1024;

/// Bytes read from a file at a time when `sendfile` cannot be used.
const FILE_CHUNK: usize = 64 * 1024;

/// How long to keep reading after a response that was sent before the request
/// body had arrived. Closing at once would reset the connection, and the client
/// could lose the response.
const LINGER: Duration = Duration::from_secs(2);

/// A client connection the fast path can serve.
pub(crate) trait Transport: AsyncRead + AsyncWrite + Unpin {
    /// The TCP socket that carries the connection.
    fn socket(&self) -> &TcpStream;
    /// True when response bytes may be written to the socket as they are.
    const PLAIN: bool;
}

impl Transport for TcpStream {
    const PLAIN: bool = true;
    fn socket(&self) -> &TcpStream {
        self
    }
}

impl Transport for TlsStream<TcpStream> {
    const PLAIN: bool = false;
    fn socket(&self) -> &TcpStream {
        self.get_ref().0
    }
}

/// How a connection leaves the fast path.
pub(crate) enum Exit<S> {
    /// The connection is finished.
    Closed,
    /// The general path must continue, starting with these unprocessed bytes.
    HandOff(S, Bytes),
    /// The configuration was reloaded; these bytes are the next request.
    Superseded(S, Bytes),
}

/// What to do after one request.
pub(crate) enum Next {
    KeepAlive,
    Close,
    HandOff,
}

/// A single timer reused for every deadline of a connection. Deadlines usually
/// move forward, so the timer is only re-armed when it fires early or when a
/// nearer deadline is needed.
pub(crate) struct Timer(Pin<Box<Sleep>>);

impl Timer {
    fn new(deadline: Instant) -> Self {
        Timer(Box::pin(tokio::time::sleep_until(deadline)))
    }

    /// True once `deadline` has passed; otherwise the task is woken in time.
    pub(crate) fn poll_expired(&mut self, cx: &mut Context<'_>, deadline: Instant) -> bool {
        if self.0.deadline() > deadline {
            self.0.as_mut().reset(deadline);
        }
        while self.0.as_mut().poll(cx).is_ready() {
            if Instant::now() >= deadline {
                return true;
            }
            self.0.as_mut().reset(deadline);
        }
        false
    }
}

/// Resolves when shutdown starts. The waker of a spawned task never changes, so
/// it is enough to register it once and then watch the version counter.
struct Shutdown {
    receiver: watch::Receiver<bool>,
    changed: Pin<Box<dyn Future<Output = ()> + Send>>,
    registered: bool,
}

impl Shutdown {
    fn new(receiver: watch::Receiver<bool>) -> Self {
        let mut waiter = receiver.clone();
        Shutdown {
            receiver,
            changed: Box::pin(async move {
                let _ = waiter.wait_for(|stopping| *stopping).await;
            }),
            registered: false,
        }
    }

    fn started(&self) -> bool {
        // An error means the server is gone, which also ends the connection.
        self.receiver.has_changed().unwrap_or(true)
    }

    fn poll_started(&mut self, cx: &mut Context<'_>) -> bool {
        if !self.registered {
            self.registered = true;
            if self.changed.as_mut().poll(cx).is_ready() {
                return true;
            }
        }
        self.started()
    }
}

/// The parts of a request head the fast path needs, as offsets into the
/// connection's read buffer.
pub(crate) struct Request {
    pub(crate) head: Range<usize>,
    pub(crate) method: &'static str,
    pub(crate) is_head: bool,
    /// Declared body length. The body follows `head`; the part that arrived
    /// with it is in the read buffer.
    pub(crate) content_length: Option<u64>,
    target: Range<usize>,
    host: Range<usize>,
    keep_alive: bool,
    has_range: bool,
    has_conditional: bool,
    has_forwarded: bool,
    accept_encoding: AcceptEncoding,
}

impl Request {
    /// Ranges refer to the uncompressed response.
    pub(crate) fn accepts_gzip(&self) -> bool {
        self.accept_encoding.gzip() && !self.has_range
    }
}

enum Parsed {
    Request(Request),
    Partial,
    /// Valid or not, this request is for the general path.
    Unsupported,
}

pub(crate) struct Connection<'a, S> {
    pub(crate) stream: S,
    scheme: Scheme,
    binding: &'a Binding,
    pub(crate) shared: &'a Arc<Shared>,
    peer_ip: IpAddr,
    peer_trusted: bool,
    pub(crate) buffer: Vec<u8>,
    start: usize,
    end: usize,
    /// Response head under construction; reused between requests.
    pub(crate) out: Vec<u8>,
    pub(crate) timer: Timer,
    /// The connection must close while the client is still sending a body.
    pub(crate) body_unread: bool,
    shutdown: Shutdown,
    /// The last `Host` value and the server block it selected.
    last_host: Option<(Vec<u8>, usize)>,
}

/// Per-request facts shared by the static and proxy handlers.
pub(crate) struct Facts<'a> {
    pub(crate) request: &'a Request,
    pub(crate) server: usize,
    pub(crate) client_ip: IpAddr,
    pub(crate) started: Instant,
    pub(crate) close: bool,
}

/// Serve requests until the connection closes or needs the general path, starting
/// with the bytes in `read`.
pub(crate) async fn serve<S: Transport>(
    stream: S,
    read: Bytes,
    peer_ip: IpAddr,
    scheme: Scheme,
    binding: &Binding,
    shutdown: watch::Receiver<bool>,
) -> Exit<S> {
    let shared = &binding.shared;
    let idle = shared.config.timeouts.keep_alive_idle;
    let trusted = &shared.config.http.trusted_proxies;
    let mut buffer = vec![0; read.len().max(READ_BUFFER)];
    buffer[..read.len()].copy_from_slice(&read);
    let mut conn = Connection {
        stream,
        scheme,
        binding,
        shared,
        peer_ip,
        peer_trusted: trusted.iter().any(|net| net.contains(&peer_ip)),
        buffer,
        start: 0,
        end: read.len(),
        out: Vec::with_capacity(512),
        timer: Timer::new(Instant::now() + idle),
        body_unread: false,
        shutdown: Shutdown::new(shutdown),
        last_host: None,
    };
    loop {
        let request = match conn.next_request().await {
            Ok(Some(request)) => request,
            Ok(None) => return conn.hand_off(),
            Err(_) => return Exit::Closed,
        };
        if shared.is_superseded() && !binding.last {
            let rest = conn.unserved();
            return Exit::Superseded(conn.stream, rest);
        }
        match conn.handle(&request).await {
            Ok(Next::KeepAlive) => conn.start = conn.buffered_body(&request).end,
            Ok(Next::HandOff) => return conn.hand_off(),
            Ok(Next::Close) => {
                let _ = conn.stream.shutdown().await;
                if conn.body_unread {
                    conn.discard_input().await;
                }
                return Exit::Closed;
            }
            Err(_) => return Exit::Closed,
        }
    }
}

impl<S: Transport> Connection<'_, S> {
    fn hand_off(self) -> Exit<S> {
        let rest = self.unserved();
        Exit::HandOff(self.stream, rest)
    }

    fn unserved(&self) -> Bytes {
        Bytes::copy_from_slice(&self.buffer[self.start..self.end])
    }

    /// The part of the request body that is in the read buffer.
    pub(crate) fn buffered_body(&self, request: &Request) -> Range<usize> {
        let start = request.head.end;
        let available = self.end - start;
        let length = request.content_length.unwrap_or(0);
        start..start + usize::try_from(length).map_or(available, |len| len.min(available))
    }

    /// Read and drop what the client still sends, for a short time.
    async fn discard_input(&mut self) {
        let deadline = Instant::now() + LINGER;
        self.start = 0;
        loop {
            self.end = 0;
            if !matches!(self.read_more(deadline, false).await, Ok(1..)) {
                return;
            }
        }
    }

    /// Read until a complete request head is buffered. `Ok(None)` hands the
    /// connection to the general path; an error closes it.
    async fn next_request(&mut self) -> io::Result<Option<Request>> {
        let limits = &self.shared.config.limits;
        let timeouts = &self.shared.config.timeouts;
        let mut header_deadline = None;
        // Bytes that were already scanned without completing the head.
        let mut scanned = 0;
        loop {
            let pending = &self.buffer[self.start..self.end];
            if pending[scanned..].contains(&b'\n') {
                match parse_request(&self.buffer, self.start, self.end, limits.max_headers) {
                    Parsed::Request(request) if request.head.len() <= limits.max_header_bytes => {
                        return Ok(Some(request));
                    }
                    Parsed::Request(_) | Parsed::Unsupported => return Ok(None),
                    Parsed::Partial => {}
                }
            }
            scanned = pending.len();
            if scanned >= limits.max_header_bytes {
                return Ok(None);
            }
            let now = Instant::now();
            let deadline = if scanned == 0 {
                now + timeouts.keep_alive_idle
            } else {
                *header_deadline.get_or_insert(now + timeouts.header_read)
            };
            self.make_room();
            match self.read_more(deadline, scanned == 0).await {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                    if scanned == 0 {
                        self.shared.logger.log(
                            LogLevel::Debug,
                            "connection.idle_timeout",
                            vec![("peer", FieldValue::from(self.peer_ip.to_string()))],
                        );
                    } else {
                        self.out.clear();
                        self.out.extend_from_slice(
                            b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        );
                        self.write_out(&[]).await?;
                        self.stream.shutdown().await?;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Make sure there is free space after `end`.
    fn make_room(&mut self) {
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
            if self.buffer.len() > READ_BUFFER {
                // Idle connections should not keep a large buffer.
                self.buffer = vec![0; READ_BUFFER];
            }
        } else if self.end == self.buffer.len() {
            if self.start > 0 {
                self.buffer.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                self.start = 0;
            } else {
                self.buffer.resize(self.buffer.len() * 2, 0);
            }
        }
    }

    async fn read_more(&mut self, deadline: Instant, idle: bool) -> io::Result<usize> {
        let Connection {
            stream,
            buffer,
            end,
            timer,
            shutdown,
            ..
        } = self;
        let read = poll_fn(|cx| {
            let mut space = ReadBuf::new(&mut buffer[*end..]);
            if let Poll::Ready(result) = Pin::new(&mut *stream).poll_read(cx, &mut space) {
                return Poll::Ready(result.map(|()| space.filled().len()));
            }
            if idle && shutdown.poll_started(cx) {
                // Nothing is in flight: close like a peer that went away.
                return Poll::Ready(Ok(0));
            }
            if timer.poll_expired(cx, deadline) {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
            Poll::Pending
        })
        .await?;
        self.end += read;
        Ok(read)
    }

    async fn handle(&mut self, request: &Request) -> io::Result<Next> {
        let started = Instant::now();
        let shared = self.shared;
        let config = &shared.config;
        let Some(server_index) = self.select_server(&request.host) else {
            return Ok(Next::HandOff);
        };
        let server = &config.servers[server_index];
        if server.redirect_to_https {
            return Ok(Next::HandOff);
        }
        let (client_ip, scheme) = if self.peer_trusted && request.has_forwarded {
            let headers = self.header_map(request, |name| {
                name.eq_ignore_ascii_case("x-forwarded-for")
                    || name.eq_ignore_ascii_case("x-forwarded-proto")
            });
            let trusted = &config.http.trusted_proxies;
            (
                resolve_client_ip(self.peer_ip, &headers, trusted),
                resolve_scheme(self.peer_ip, &headers, trusted, self.scheme),
            )
        } else {
            (self.peer_ip, self.scheme)
        };
        let mut facts = Facts {
            request,
            server: server_index,
            client_ip,
            started,
            close: !request.keep_alive || self.binding.last || self.shutdown.started(),
        };

        let target = &self.buffer[request.target.clone()];
        let raw_path = target.split(|&b| b == b'?').next().unwrap_or(target);
        let is_read = matches!(request.method, "GET" | "HEAD");
        let slot = file_cache::Slot {
            generation: shared.generation,
            server: server_index,
            gzip: config.compression.is_some() && request.accepts_gzip(),
        };
        if is_read && !request.has_range {
            if let Some(file) = file_cache::lookup(slot, raw_path, started.into_std()).await {
                if is_denied(&file.route, client_ip) {
                    return Ok(Next::HandOff);
                }
                if let Err(retry_after) = check_rate(&file.route, &facts) {
                    return self.refuse(&mut facts, &file.route, retry_after).await;
                }
                return self.send_file(&facts, &file).await;
            }
        }

        let Some(path) = std::str::from_utf8(raw_path)
            .ok()
            .and_then(|raw| normalize_path(raw).ok())
        else {
            return Ok(Next::HandOff);
        };
        let Some(route) = server.select_route(&path) else {
            return Ok(Next::HandOff);
        };
        if is_denied(route, client_ip) {
            return Ok(Next::HandOff);
        }
        match &route.action {
            RouteAction::Static { .. } if request.has_range || !is_read => Ok(Next::HandOff),
            RouteAction::Static { .. } => {
                let file = file_cache::load(config, slot, raw_path, &path, route).await;
                let Some(file) = file else {
                    return Ok(Next::HandOff);
                };
                if let Err(retry_after) = check_rate(route, &facts) {
                    return self.refuse(&mut facts, route, retry_after).await;
                }
                self.send_file(&facts, &file).await
            }
            // The general path answers 413 without contacting the upstream.
            RouteAction::Proxy { .. }
                if request.content_length.unwrap_or(0) > route.max_body_size =>
            {
                Ok(Next::HandOff)
            }
            RouteAction::Proxy { upstream } => {
                if let Err(retry_after) = check_rate(route, &facts) {
                    return self.refuse(&mut facts, route, retry_after).await;
                }
                self.proxy(&mut facts, route, upstream, scheme).await
            }
        }
    }

    /// Answer `429`, without contacting the upstream.
    async fn refuse(
        &mut self,
        facts: &mut Facts<'_>,
        route: &RouteConfig,
        retry_after: u64,
    ) -> io::Result<Next> {
        self.shared.metrics.record_request_received();
        let length = facts.request.content_length.unwrap_or(0);
        self.body_unread = length > self.buffered_body(facts.request).len() as u64;
        facts.close |= self.body_unread;
        let response = rate_limited_response(retry_after);
        self.send_error(facts, route, response, None).await
    }

    /// Send a generated error page.
    pub(crate) async fn send_error(
        &mut self,
        facts: &Facts<'_>,
        route: &RouteConfig,
        response: Response<ResBody>,
        upstream: Option<SocketAddr>,
    ) -> io::Result<Next> {
        let config = &self.shared.config;
        let status = response.status();
        let mut headers = response.into_parts().0.headers;
        config.servers[facts.server].headers.apply(&mut headers);
        route.headers.apply(&mut headers);
        apply_server_header(&mut headers, config.http.server_header);
        self.out.clear();
        write_head_fields(&mut self.out, status, &headers);
        self.finish_head(!headers.contains_key(DATE), facts.close);
        let page = if facts.request.is_head {
            String::new()
        } else {
            error_page(status)
        };
        let sent = self.write_out(page.as_bytes()).await;
        let bytes = if sent.is_ok() { page.len() as u64 } else { 0 };
        self.finish_request(facts, status, sent, bytes, upstream)
    }

    /// The server block for a `Host` value, or `None` for the general path.
    fn select_server(&mut self, host: &Range<usize>) -> Option<usize> {
        let raw = &self.buffer[host.clone()];
        if let Some((last, index)) = &self.last_host {
            if last == raw {
                return Some(*index);
            }
        }
        let name = parse_host_header(std::str::from_utf8(raw).ok()?)?;
        let config = &self.shared.config;
        let listener = &self.binding.listener;
        let found = listener
            .servers
            .iter()
            .copied()
            .find(|&index| config.servers[index].server_names.contains(&name));
        let index = match (found, config.http.unknown_host) {
            (Some(index), _) => index,
            (None, UnknownHost::Default) => *listener.servers.first()?,
            (None, UnknownHost::Reject) => return None,
        };
        if self
            .binding
            .tls_server
            .is_some_and(|expected| expected != index)
        {
            return None;
        }
        self.last_host = Some((raw.to_vec(), index));
        Some(index)
    }

    /// Copy selected request headers into a map for the shared helpers.
    fn header_map(&self, request: &Request, select: impl Fn(&str) -> bool) -> HeaderMap {
        let mut map = HeaderMap::new();
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut parsed = httparse::Request::new(&mut headers);
        if parsed.parse(&self.buffer[request.head.clone()]).is_ok() {
            for header in parsed.headers.iter().filter(|header| select(header.name)) {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(header.name.as_bytes()),
                    HeaderValue::from_bytes(header.value),
                ) {
                    map.append(name, value);
                }
            }
        }
        map
    }

    async fn send_file(&mut self, facts: &Facts<'_>, file: &Arc<CachedFile>) -> io::Result<Next> {
        self.shared.metrics.record_request_received();
        let request = facts.request;
        let not_modified = request.has_conditional && {
            let headers = self.header_map(request, |name| {
                name.eq_ignore_ascii_case("if-none-match")
                    || name.eq_ignore_ascii_case("if-modified-since")
            });
            if headers.contains_key(IF_NONE_MATCH) {
                if_none_match_matches(&headers, &file.etag) == Some(true)
            } else {
                headers.contains_key(IF_MODIFIED_SINCE)
                    && not_modified_since(&headers, file.modified).unwrap_or(false)
            }
        };
        let (status, head) = if not_modified {
            (StatusCode::NOT_MODIFIED, &file.not_modified_head)
        } else {
            (StatusCode::OK, &file.ok_head)
        };
        self.out.clear();
        self.out.extend_from_slice(head);
        self.finish_head(!file.has_date, facts.close);

        let no_body = not_modified || request.is_head;
        let sent = match &file.content {
            _ if no_body => self.write_out(&[]).await.map(|()| 0),
            FileContent::Memory(body) if body.len() <= COPY_LIMIT => {
                self.out.extend_from_slice(body);
                self.write_out(&[]).await.map(|()| file.len)
            }
            FileContent::Memory(body) => self.write_out(body).await.map(|()| file.len),
            FileContent::Open(open) if S::PLAIN => {
                self.send_open_file(open, file.len).await.map(|()| file.len)
            }
            FileContent::Open(_) => self.copy_open_file(file).await.map(|()| file.len),
        };
        let bytes = *sent.as_ref().unwrap_or(&0);
        self.finish_request(facts, status, sent.map(|_| ()), bytes, None)
    }

    /// Add the per-response headers and the blank line that ends the head.
    pub(crate) fn finish_head(&mut self, add_date: bool, close: bool) {
        if add_date {
            write_date(&mut self.out);
        }
        if close {
            self.out.extend_from_slice(b"connection: close\r\n");
        }
        self.out.extend_from_slice(b"\r\n");
    }

    /// Record metrics and the access log once a response ended. `bytes` is the
    /// size of the body that was sent, also when it broke off.
    pub(crate) fn finish_request(
        &self,
        facts: &Facts<'_>,
        status: StatusCode,
        sent: io::Result<()>,
        bytes: u64,
        upstream: Option<SocketAddr>,
    ) -> io::Result<Next> {
        let metrics = &self.shared.metrics;
        if sent.is_ok() {
            metrics.record_response_sent();
        }
        if status.is_server_error() || sent.is_err() {
            metrics.record_failed_request();
        }
        if self.shared.logger.access_log_enabled() {
            let mut path = self.target(facts.request);
            // An empty query is not logged, as on the general path.
            if let Some(rest) = path.strip_suffix(b"?") {
                if !rest.contains(&b'?') {
                    path = rest;
                }
            }
            self.shared.logger.access(&AccessRecord {
                request_id: metrics.next_request_id(),
                client_ip: facts.client_ip,
                host: &String::from_utf8_lossy(self.host(facts.request)),
                method: facts.request.method,
                path: &String::from_utf8_lossy(path),
                status: status.as_u16(),
                bytes,
                duration: facts.started.elapsed(),
                upstream,
            });
        }
        sent?;
        Ok(if facts.close {
            Next::Close
        } else {
            Next::KeepAlive
        })
    }

    /// Write `out` followed by `body`. Each write that makes no progress is
    /// bounded by `timeouts.write`.
    pub(crate) async fn write_out(&mut self, body: &[u8]) -> io::Result<()> {
        self.write_out_while(body, |_, _| {}).await
    }

    /// Like [`Self::write_out`]; `meanwhile` runs whenever the client is not
    /// ready to take more.
    pub(crate) async fn write_out_while(
        &mut self,
        body: &[u8],
        mut meanwhile: impl FnMut(&mut Context<'_>, &mut S),
    ) -> io::Result<()> {
        let Connection {
            stream,
            out,
            timer,
            shared,
            ..
        } = self;
        let timeout = shared.config.timeouts.write;
        let (mut head, mut body) = (out.as_slice(), body);
        while !head.is_empty() || !body.is_empty() {
            let written = with_timeout(timer, timeout, |cx| {
                let client = Pin::new(&mut *stream);
                let written = if body.is_empty() {
                    client.poll_write(cx, head)
                } else if head.is_empty() {
                    client.poll_write(cx, body)
                } else {
                    client.poll_write_vectored(cx, &[IoSlice::new(head), IoSlice::new(body)])
                };
                if written.is_pending() {
                    meanwhile(cx, stream);
                }
                written
            })
            .await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let from_head = written.min(head.len());
            head.advance(from_head);
            body.advance(written - from_head);
        }
        // TLS may still hold encrypted bytes.
        with_timeout(timer, timeout, |cx| Pin::new(&mut *stream).poll_flush(cx)).await
    }

    /// Send `out` and then the first `len` bytes of `file` with `sendfile`.
    async fn send_open_file(&mut self, file: &std::fs::File, len: u64) -> io::Result<()> {
        use rustix::net::SendFlags;
        // MORE lets the kernel put the head and the first file bytes together.
        let flags = SendFlags::MORE | SendFlags::NOSIGNAL;
        let sent = self.stream.socket().try_io(Interest::WRITABLE, || {
            rustix::net::send(self.stream.socket(), &self.out, flags).map_err(io::Error::from)
        });
        match sent {
            Ok(sent) if sent == self.out.len() => {}
            Ok(sent) => {
                self.out.drain(..sent);
                self.write_out(&[]).await?;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => self.write_out(&[]).await?,
            Err(err) => return Err(err),
        }

        let timeout = self.shared.config.timeouts.write;
        let mut offset = 0;
        while offset < len {
            let count = (len - offset).min(SENDFILE_CHUNK) as usize;
            let sent = self.stream.socket().try_io(Interest::WRITABLE, || {
                rustix::fs::sendfile(self.stream.socket(), file, Some(&mut offset), count)
                    .map_err(io::Error::from)
            });
            match sent {
                // The file was truncated after its length was announced.
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => tokio::task::consume_budget().await,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let stream = self.stream.socket();
                    with_timeout(&mut self.timer, timeout, |cx| stream.poll_write_ready(cx))
                        .await?;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Send `out` and then the whole file through a buffer, for TLS.
    async fn copy_open_file(&mut self, file: &Arc<CachedFile>) -> io::Result<()> {
        let mut chunk = vec![0; FILE_CHUNK.min(file.len as usize)];
        let mut offset = 0;
        while offset < file.len {
            let count = (file.len - offset).min(chunk.len() as u64) as usize;
            chunk.truncate(count);
            let read = match file.read_cached(&mut chunk, offset) {
                Some(read) => read,
                None => {
                    // Not in the page cache: wait for the disk elsewhere.
                    let file = file.clone();
                    let mut buffer = std::mem::take(&mut chunk);
                    let read;
                    (read, chunk) = tokio::task::spawn_blocking(move || {
                        let read = file.read_blocking(&mut buffer, offset);
                        (read, buffer)
                    })
                    .await
                    .map_err(io::Error::other)?;
                    read?
                }
            };
            if read == 0 {
                // The file was truncated after its length was announced.
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.write_out(&chunk[..read]).await?;
            self.out.clear();
            offset += read as u64;
            tokio::task::consume_budget().await;
        }
        Ok(())
    }

    /// Wait for `poll` while also noticing a client that disconnects.
    pub(crate) async fn while_connected<T>(
        &mut self,
        deadline: Instant,
        mut poll: impl FnMut(&mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Result<T, WaitError> {
        let Connection { stream, timer, .. } = self;
        let mut watch_client = true;
        poll_fn(|cx| {
            if let Poll::Ready(result) = poll(cx) {
                return Poll::Ready(result.map_err(|_| WaitError::Failed));
            }
            if watch_client {
                let mut byte = [0u8; 1];
                match stream.socket().poll_peek(cx, &mut ReadBuf::new(&mut byte)) {
                    Poll::Ready(Ok(0) | Err(_)) => return Poll::Ready(Err(WaitError::ClientGone)),
                    // A pipelined request is waiting; the client is still there.
                    Poll::Ready(Ok(_)) => watch_client = false,
                    Poll::Pending => {}
                }
            }
            if timer.poll_expired(cx, deadline) {
                return Poll::Ready(Err(WaitError::TimedOut));
            }
            Poll::Pending
        })
        .await
    }

    /// The original request target.
    pub(crate) fn target(&self, request: &Request) -> &[u8] {
        &self.buffer[request.target.clone()]
    }

    /// The original `Host` value.
    pub(crate) fn host(&self, request: &Request) -> &[u8] {
        &self.buffer[request.host.clone()]
    }
}

/// Why waiting for an upstream ended without a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitError {
    TimedOut,
    Failed,
    ClientGone,
    /// The client took too long to send the request body.
    ClientSlow,
}

/// Run one I/O operation, failing with `TimedOut` if it stays pending.
async fn with_timeout<T>(
    timer: &mut Timer,
    timeout: Duration,
    mut poll: impl FnMut(&mut Context<'_>) -> Poll<io::Result<T>>,
) -> io::Result<T> {
    let mut deadline = None;
    poll_fn(|cx| {
        if let Poll::Ready(result) = poll(cx) {
            return Poll::Ready(result);
        }
        let deadline = *deadline.get_or_insert_with(|| Instant::now() + timeout);
        if timer.poll_expired(cx, deadline) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Poll::Pending
    })
    .await
}

/// Take a token of the client's rate limit. This must come after every reason to
/// use the general path, which takes one as well. An error is the time to wait.
fn check_rate(route: &RouteConfig, facts: &Facts<'_>) -> Result<(), u64> {
    match &route.rate_limit {
        Some(limiter) => limiter.check(facts.client_ip, facts.started.into_std()),
        None => Ok(()),
    }
}

fn is_denied(route: &RouteConfig, client_ip: IpAddr) -> bool {
    ip_denied(client_ip, &route.allow_ips, &route.deny_ips)
}

/// Bytes that every component involved treats the same way in a target.
fn is_plain_target(target: &[u8]) -> bool {
    target.first() == Some(&b'/')
        && target
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._~%!$&'()*+,;=:@?".contains(b))
}

fn parse_request(buffer: &[u8], start: usize, end: usize, max_headers: usize) -> Parsed {
    let input = &buffer[start..end];
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut headers[..max_headers.min(MAX_HEADERS)]);
    let head_len = match parsed.parse(input) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Parsed::Partial,
        Err(_) => return Parsed::Unsupported,
    };
    let method = match parsed.method {
        Some("GET") => "GET",
        Some("HEAD") => "HEAD",
        Some("POST") => "POST",
        Some("PUT") => "PUT",
        Some("PATCH") => "PATCH",
        Some("DELETE") => "DELETE",
        _ => return Parsed::Unsupported,
    };
    let takes_body = !matches!(method, "GET" | "HEAD");
    let target = parsed.path.unwrap_or("").as_bytes();
    if parsed.version != Some(1) || !is_plain_target(target) {
        return Parsed::Unsupported;
    }
    // Offsets keep the buffer free for the handlers.
    let range = |part: &[u8]| {
        let offset = part.as_ptr() as usize - buffer.as_ptr() as usize;
        offset..offset + part.len()
    };
    let mut request = Request {
        head: start..start + head_len,
        method,
        is_head: method == "HEAD",
        content_length: None,
        target: range(target),
        host: 0..0,
        keep_alive: true,
        has_range: false,
        has_conditional: false,
        has_forwarded: false,
        accept_encoding: AcceptEncoding::default(),
    };
    for header in parsed.headers.iter() {
        let is = |name: &str| header.name.eq_ignore_ascii_case(name);
        // Checking the length first skips almost all string comparisons.
        match header.name.len() {
            4 if is("host") => {
                if !request.host.is_empty() || header.value.is_empty() {
                    return Parsed::Unsupported;
                }
                request.host = range(header.value);
            }
            10 if is("connection") => {
                if header.value.eq_ignore_ascii_case(b"close") {
                    request.keep_alive = false;
                } else if !header.value.eq_ignore_ascii_case(b"keep-alive") {
                    return Parsed::Unsupported;
                }
            }
            6 if is("expect") => return Parsed::Unsupported,
            7 if is("upgrade") => return Parsed::Unsupported,
            14 if is("content-length") => match parse_length(header.value) {
                Some(length) if takes_body && request.content_length.is_none() => {
                    request.content_length = Some(length);
                }
                _ => return Parsed::Unsupported,
            },
            17 if is("transfer-encoding") => return Parsed::Unsupported,
            5 if is("range") => request.has_range = true,
            13 if is("if-none-match") => request.has_conditional = true,
            17 if is("if-modified-since") => request.has_conditional = true,
            15 if is("accept-encoding") => request.accept_encoding.add(header.value),
            15 if is("x-forwarded-for") => request.has_forwarded = true,
            17 if is("x-forwarded-proto") => request.has_forwarded = true,
            _ => {}
        }
    }
    // Browsers send DELETE without a length when it has no body.
    let length_missing = takes_body && method != "DELETE" && request.content_length.is_none();
    if request.host.is_empty() || length_missing {
        return Parsed::Unsupported;
    }
    Parsed::Request(request)
}

/// A `Content-Length` value made of digits only.
pub(crate) fn parse_length(value: &[u8]) -> Option<u64> {
    let digits = std::str::from_utf8(value).ok()?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A stream that first returns bytes that were already read from it.
pub(crate) struct Rewind<S> {
    prefix: Bytes,
    inner: S,
}

impl<S> Rewind<S> {
    pub(crate) fn new(prefix: Bytes, inner: S) -> Self {
        Rewind { prefix, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.is_empty() {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        let len = self.prefix.len().min(buf.remaining());
        buf.put_slice(&self.prefix.split_to(len));
        if self.prefix.is_empty() {
            // Release the allocation; the connection may live for a long time.
            self.prefix = Bytes::new();
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Check one request against the scanner that guards the general path. Panics
/// when a property is broken.
#[cfg(any(fuzzing, test))]
pub(crate) fn check_request(input: &[u8]) {
    let Parsed::Request(request) = parse_request(input, 0, input.len(), MAX_HEADERS) else {
        return;
    };
    let end = request.head.end;
    assert!(end <= input.len());
    for part in [&request.target, &request.host] {
        assert!(part.start < part.end && part.end < end);
    }
    assert!(is_plain_target(&input[request.target.clone()]));

    // The boundary must be the same for both paths, or requests can be smuggled.
    let mut scanner = crate::framing::FramingScanner::new(usize::MAX);
    assert_eq!(scanner.feed(&input[..end - 1]), end - 1);
    assert_eq!(scanner.heads(), 0, "the scanner ends the head earlier");
    scanner.feed(&input[end - 1..end]);
    assert_eq!((scanner.heads(), scanner.ambiguous_from()), (1, None));
    assert_eq!(scanner.body_left(), request.content_length.unwrap_or(0));

    // More bytes never change a complete head, and fewer never complete it.
    let step = (end / 16).max(1);
    for cut in (0..end).step_by(step).chain([end - 1]) {
        assert!(matches!(
            parse_request(input, 0, cut, MAX_HEADERS),
            Parsed::Partial
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Parsed {
        let buffer = format!("xx{raw}").into_bytes();
        parse_request(&buffer, 2, buffer.len(), 100)
    }

    #[test]
    fn simple_requests_are_supported() {
        let raw = "GET /a?b=1 HTTP/1.1\r\nHost: x\r\nIf-None-Match: \"1\"\r\n\r\nGET /next";
        let Parsed::Request(request) = parse(raw) else {
            panic!("must be supported");
        };
        assert_eq!(request.head.start, 2);
        assert_eq!(&raw[request.head.end - 2..], "GET /next");
        assert_eq!(
            &raw[request.target.start - 2..request.target.end - 2],
            "/a?b=1"
        );
        assert_eq!(&raw[request.host.start - 2..request.host.end - 2], "x");
        assert!(request.keep_alive && request.has_conditional && !request.is_head);
        assert!(matches!(
            parse("GET / HTTP/1.1\r\nHost: x\r\n"),
            Parsed::Partial
        ));
    }

    #[test]
    fn declared_bodies_are_supported() {
        for (method, header, length) in [
            ("POST", "Content-Length: 12\r\n", Some(12)),
            ("PUT", "content-length: 0\r\n", Some(0)),
            ("PATCH", "Content-Length: 007\r\n", Some(7)),
            ("DELETE", "Content-Length: 3\r\n", Some(3)),
            ("DELETE", "", None),
        ] {
            let raw = format!("{method} / HTTP/1.1\r\nHost: x\r\n{header}\r\nbody");
            let Parsed::Request(request) = parse(&raw) else {
                panic!("must be supported: {raw:?}");
            };
            assert_eq!((request.method, request.content_length), (method, length));
            assert_eq!(&raw[request.head.end - 2..], "body");
        }
    }

    #[test]
    fn anything_unusual_goes_to_the_general_path() {
        for raw in [
            "POST / HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET / HTTP/1.0\r\nHost: x\r\n\r\n",
            "GET / HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nHost: y\r\n\r\n",
            "GET / HTTP/1.1\r\nHost:\r\nHost: y\r\n\r\n",
            "GET http://x/ HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET /a|b HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nConnection: close, x-hop\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: +5\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5, 5\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length:\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999999999999999\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n",
            "OPTIONS / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
            "BAD\r\n\r\n",
        ] {
            assert!(matches!(parse(raw), Parsed::Unsupported), "{raw:?}");
        }
    }

    #[tokio::test]
    async fn rewind_returns_the_prefix_first() {
        use tokio::io::AsyncReadExt;
        let mut stream = Rewind::new(Bytes::from_static(b"abc"), &b"def"[..]);
        let mut all = String::new();
        stream.read_to_string(&mut all).await.unwrap();
        assert_eq!(all, "abcdef");
    }
}
