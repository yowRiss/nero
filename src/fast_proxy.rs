//! Proxying for the fast path: requests without a body, forwarded over
//! per-worker keep-alive connections to the upstream.
//!
//! One task reads the client, writes the upstream, reads the upstream, and
//! writes the client, so no other thread or task is involved. Header, retry,
//! timeout, and status rules are the same as in [`crate::proxy`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future as _;
use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use http::header::{
    HeaderName, CONNECTION, CONTENT_LENGTH, DATE, SERVER, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::fast::{Connection, Facts, Next, Request, Transport, WaitError};
use crate::framing::FramingScanner;
use crate::http_util::{
    apply_server_header, error_page, error_response, server_header_value, write_head_fields,
    write_header, write_status_line,
};
use crate::model::{HeaderOps, RouteConfig, Scheme, UpstreamConfig};

/// Buffer kept with every upstream connection.
const HEAD_BUFFER: usize = 8 * 1024;
/// Buffer used while a large response body is relayed.
const BODY_BUFFER: usize = 64 * 1024;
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
}

fn take_pooled(target: &SocketAddr) -> Option<Upstream> {
    POOL.with_borrow_mut(|pool| {
        let idle = pool.get_mut(target)?;
        while let Some(candidate) = idle.pop() {
            if candidate.is_usable() {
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
}

#[derive(Debug, PartialEq, Eq)]
enum HeadError {
    Invalid,
}

impl<S: Transport> Connection<'_, S> {
    pub(crate) async fn proxy(
        &mut self,
        facts: &Facts<'_>,
        route: &RouteConfig,
        config: &UpstreamConfig,
        scheme: Scheme,
    ) -> io::Result<Next> {
        self.shared.metrics.record_request_received();
        let label = if self.shared.logger.access_log_enabled() {
            config.target.to_string()
        } else {
            String::new()
        };
        let request_head = self.upstream_request(facts, scheme);
        let timeout = route.response_timeout.unwrap_or(config.response_timeout);

        let mut retries_left = config.max_retries;
        let mut pooled = take_pooled(&config.target);
        let answered = loop {
            let deadline = Instant::now() + timeout;
            let attempt = self
                .attempt(facts, route, config, pooled.take(), &request_head, deadline)
                .await;
            match attempt {
                // Only GET and HEAD without a body get here, so a request that
                // was not answered may always be repeated.
                Err(WaitError::TimedOut | WaitError::Failed) if retries_left > 0 => {
                    retries_left -= 1;
                }
                other => break other,
            }
        };
        let (upstream, head) = match answered {
            Ok(answered) => answered,
            Err(WaitError::TimedOut) => {
                return self
                    .send_error(facts, route, StatusCode::GATEWAY_TIMEOUT, &label)
                    .await;
            }
            Err(WaitError::Failed) => {
                return self
                    .send_error(facts, route, StatusCode::BAD_GATEWAY, &label)
                    .await;
            }
            Err(WaitError::ClientGone) => return Err(io::ErrorKind::ConnectionAborted.into()),
        };
        let sent = self.relay(upstream, &head, config).await;
        self.finish_request(facts, head.status, sent, &label)
    }

    /// Send the request once and read the response head into `self.out`.
    async fn attempt(
        &mut self,
        facts: &Facts<'_>,
        route: &RouteConfig,
        config: &UpstreamConfig,
        pooled: Option<Upstream>,
        request_head: &[u8],
        deadline: Instant,
    ) -> Result<(Upstream, ResponseHead), WaitError> {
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

        let mut unsent = request_head;
        while !unsent.is_empty() {
            let stream = &mut upstream.stream;
            let written = self
                .while_connected(deadline, |cx| Pin::new(&mut *stream).poll_write(cx, unsent))
                .await?;
            if written == 0 {
                return Err(WaitError::Failed);
            }
            unsent = &unsent[written..];
        }

        loop {
            if upstream.end == upstream.buffer.len() {
                if upstream.buffer.len() >= MAX_RESPONSE_HEAD {
                    return Err(WaitError::Failed);
                }
                upstream.buffer.resize(upstream.buffer.len() * 2, 0);
            }
            if self.read_upstream(&mut upstream, deadline).await? == 0 {
                return Err(WaitError::Failed);
            }
            // Interim responses are consumed here, one after another.
            loop {
                let received = &upstream.buffer[upstream.start..upstream.end];
                let parsed = self
                    .parse_response(received, facts, route)
                    .map_err(|HeadError::Invalid| WaitError::Failed)?;
                let Some((len, head)) = parsed else { break };
                upstream.start += len;
                if let Some(head) = head {
                    return Ok((upstream, head));
                }
            }
        }
    }

    async fn read_upstream(
        &mut self,
        upstream: &mut Upstream,
        deadline: Instant,
    ) -> Result<usize, WaitError> {
        let Upstream {
            stream,
            buffer,
            end,
            ..
        } = upstream;
        let read = self
            .while_connected(deadline, |cx| {
                let mut space = ReadBuf::new(&mut buffer[*end..]);
                Pin::new(&mut *stream)
                    .poll_read(cx, &mut space)
                    .map_ok(|()| space.filled().len())
            })
            .await?;
        upstream.end += read;
        Ok(read)
    }

    /// Build the upstream request head (HTTP-10, PX-05/06).
    fn upstream_request(&self, facts: &Facts<'_>, scheme: Scheme) -> Vec<u8> {
        let request = facts.request;
        let mut out = Vec::with_capacity(request.head.len() + 128);
        out.extend_from_slice(if request.is_head { b"HEAD " } else { b"GET " });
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
        out.extend_from_slice(b"\r\n");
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
    ) -> Result<Option<(usize, Option<ResponseHead>)>, HeadError> {
        let mut headers = [httparse::EMPTY_HEADER; MAX_RESPONSE_HEADERS];
        let mut parsed = httparse::Response::new(&mut headers);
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
        let head = response_framing(
            status,
            parsed.version == Some(1),
            facts.request.is_head,
            parsed.headers,
        )?;

        let config = &self.shared.config;
        let server_ops = &config.servers[facts.server].headers;
        let server_header = config.http.server_header;
        self.out.clear();
        let has_date = if server_ops.is_empty() && route.headers.is_empty() {
            write_response_head(&mut self.out, &head, parsed.headers, server_header)
        } else {
            let ops = [server_ops, &route.headers];
            write_response_head_with_ops(&mut self.out, &head, parsed.headers, server_header, ops)
        };
        // A body that ends with the connection is sent chunked, so the client
        // can tell a complete body from a truncated one.
        if matches!(head.framing, Framing::Chunked | Framing::UntilClose) {
            self.out
                .extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
        self.finish_head(!has_date, facts.close);
        Ok(Some((len, Some(head))))
    }

    /// Send `self.out` and stream the response body to the client.
    async fn relay(
        &mut self,
        mut upstream: Upstream,
        head: &ResponseHead,
        config: &UpstreamConfig,
    ) -> io::Result<u64> {
        let mut total = 0u64;
        let mut scanner = FramingScanner::for_chunked_body(MAX_CHUNK_LINE);
        let mut remaining = match head.framing {
            Framing::Length(len) => len,
            _ => 0,
        };
        loop {
            let available = upstream.end - upstream.start;
            let (take, done) = match head.framing {
                Framing::Empty => (0, true),
                Framing::Length(_) => {
                    let take = remaining.min(available as u64);
                    remaining -= take;
                    (take as usize, remaining == 0)
                }
                Framing::Chunked => {
                    let take = scanner.feed(&upstream.buffer[upstream.start..upstream.end]);
                    if scanner.is_lost() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    (take, scanner.body_done())
                }
                Framing::UntilClose => (available, false),
            };
            let body = upstream.start..upstream.start + take;
            if head.framing == Framing::UntilClose && take > 0 {
                let _ = write!(self.out, "{take:x}\r\n");
            }
            self.write_out(&upstream.buffer[body]).await?;
            self.out.clear();
            if head.framing == Framing::UntilClose && take > 0 {
                self.out.extend_from_slice(b"\r\n");
            }
            total += take as u64;
            upstream.start += take;
            if done {
                break;
            }

            upstream.start = 0;
            upstream.end = 0;
            if upstream.buffer.len() < BODY_BUFFER {
                upstream.buffer.resize(BODY_BUFFER, 0);
            }
            let deadline = Instant::now() + config.idle_timeout;
            let read = match self.read_upstream(&mut upstream, deadline).await {
                Ok(read) => read,
                Err(WaitError::TimedOut) => return Err(io::ErrorKind::TimedOut.into()),
                Err(_) => return Err(io::ErrorKind::ConnectionAborted.into()),
            };
            if read == 0 {
                if head.framing != Framing::UntilClose {
                    return Err(io::ErrorKind::UnexpectedEof.into());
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
        Ok(total)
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

    async fn send_error(
        &mut self,
        facts: &Facts<'_>,
        route: &RouteConfig,
        status: StatusCode,
        label: &str,
    ) -> io::Result<Next> {
        let config = &self.shared.config;
        let mut headers = error_response(status).into_parts().0.headers;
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
        self.finish_request(facts, status, sent.map(|()| page.len() as u64), label)
    }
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
            let value = std::str::from_utf8(header.value)
                .ok()
                .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|text| text.parse::<u64>().ok())
                .ok_or(HeadError::Invalid)?;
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

/// Like [`write_response_head`], with configured header changes applied.
fn write_response_head_with_ops(
    out: &mut Vec<u8>,
    head: &ResponseHead,
    headers: &[httparse::Header<'_>],
    server_header: bool,
    ops: [&HeaderOps; 2],
) -> bool {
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
                map.insert(name, value);
            } else {
                map.append(name, value);
            }
        }
    }
    for op in ops {
        op.apply(&mut map);
    }
    apply_server_header(&mut map, server_header);
    write_head_fields(out, head.status, &map);
    map.contains_key(DATE)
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
