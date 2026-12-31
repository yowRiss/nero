//! Reverse proxy: forwards requests to configured HTTP/1.1 upstreams.
//!
//! One pooled legacy client is created per upstream at startup. Request and
//! response bodies are streamed in both directions (never buffered) so
//! backpressure propagates end to end.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_LENGTH, EXPECT, HOST, TRAILER, TRANSFER_ENCODING};
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
};
use http_body::{Body, Frame, SizeHint};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as LegacyClient;
use hyper_util::rt::TokioExecutor;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::http_util::{box_body, error_response, remove_hop_by_hop, BoxError, ReqBody, ResBody};
#[cfg(target_os = "linux")]
use crate::model::UpstreamConfig;
use crate::model::{Config, RequestMeta, RouteAction, RouteConfig, Scheme};

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const FORWARDED: HeaderName = HeaderName::from_static("forwarded");

/// Per-upstream pooled HTTP/1.1 clients.
pub struct ProxySet {
    clients: HashMap<String, LegacyClient<HttpConnector, ReqBody>>,
    /// Idle fast-path connections per upstream, across all workers.
    idle: HashMap<String, Arc<AtomicUsize>>,
}

impl ProxySet {
    /// Build one pooled client for every configured upstream.
    ///
    /// Must be called from inside the Tokio runtime (the legacy client spawns
    /// its connections on the current executor).
    pub fn new(config: &Config) -> Self {
        let mut clients: HashMap<String, LegacyClient<HttpConnector, ReqBody>> =
            HashMap::with_capacity(config.upstreams.len());
        for upstream in config.upstreams.values() {
            let mut connector = HttpConnector::new();
            connector.set_connect_timeout(Some(upstream.connect_timeout));
            connector.set_nodelay(true);
            connector.enforce_http(true);
            // A request abandoned after a timeout can leave hyper blocked on
            // writing its body to an upstream that no longer reads. Let the
            // kernel drop such connections, or they would never be released.
            #[cfg(target_os = "linux")]
            connector.set_tcp_user_timeout(Some(longest_response_timeout(config, upstream)));

            let client: LegacyClient<HttpConnector, ReqBody> =
                LegacyClient::builder(TokioExecutor::new())
                    .pool_idle_timeout(Some(upstream.idle_timeout))
                    .pool_max_idle_per_host(upstream.max_idle_connections)
                    // hyper must never replay a request behind our back: retries
                    // are decided exclusively in `forward` (PX-08).
                    .retry_canceled_requests(false)
                    .build(connector);
            clients.insert(upstream.name.clone(), client);
        }
        let idle = config
            .upstreams
            .keys()
            .map(|name| (name.clone(), Arc::default()))
            .collect();
        ProxySet { clients, idle }
    }

    /// Counter that bounds the fast path's idle connections to an upstream.
    pub fn idle_counter(&self, upstream: &str) -> Option<&Arc<AtomicUsize>> {
        self.idle.get(upstream)
    }

    /// Forward one request to the route's upstream and return the upstream
    /// response, or a safe gateway error.
    pub async fn forward<B>(
        &self,
        meta: &RequestMeta,
        req: Request<B>,
        route: &RouteConfig,
    ) -> Response<ResBody>
    where
        B: Body<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<BoxError>,
    {
        let upstream = match &route.action {
            RouteAction::Proxy { upstream } => upstream,
            // The core only calls `forward` for proxy routes; stay defensive.
            _ => return error_response(StatusCode::INTERNAL_SERVER_ERROR),
        };
        let Some(client) = self.clients.get(&upstream.name) else {
            // No usable target for this upstream. In 0.1.0 every valid route
            // references an upstream that has a client, so this is defensive.
            return error_response(StatusCode::SERVICE_UNAVAILABLE);
        };

        // RT-07 / HTTP-05: reject a declared oversized body before touching the
        // upstream. Chunked bodies are bounded while streaming instead.
        if exceeds_body_limit(req.headers(), route.max_body_size) {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE);
        }

        // PX-09 (prefix stripping) is P1; 0.1.0 forwards the original encoded
        // path and query unchanged.
        let uri = match build_upstream_uri(upstream.target, &meta.raw_target()) {
            Ok(uri) => uri,
            Err(_) => return error_response(StatusCode::BAD_REQUEST),
        };

        let method = req.method().clone();
        let mut headers =
            proxy_request_headers(req.headers(), upstream.target, meta.client_ip, meta.scheme);
        let has_length = req.headers().contains_key(CONTENT_LENGTH);
        let body = req.into_body();
        if has_length && body.size_hint().exact() == Some(0) {
            // hyper sends no length for an empty body, but some servers answer
            // 411 to a `POST` without one.
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        }

        // PX-08: only an idempotent request with a provably empty body is
        // replayable. Everything else is streamed exactly once.
        let replayable = is_idempotent_method(&method) && body.size_hint().exact() == Some(0);
        let exceeded = Arc::new(AtomicBool::new(false));
        let saw_frame = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(UploadProgress::default());
        let limited = LimitedBody::new(
            body,
            route.max_body_size,
            exceeded.clone(),
            saw_frame.clone(),
            progress.clone(),
        );
        let mut first_body: Option<ReqBody> = Some(box_body(limited));

        let response_timeout = route.response_timeout.unwrap_or(upstream.response_timeout);
        let mut retries_left = upstream.max_retries;

        loop {
            // The inbound body is consumed by the first attempt. Retries are
            // only possible for replayable (empty) requests, which get a fresh
            // empty body each time.
            let attempt_body = match first_body.take() {
                Some(body) => body,
                None => empty_req_body(),
            };
            let mut outbound = Request::new(attempt_body);
            *outbound.method_mut() = method.clone();
            *outbound.uri_mut() = uri.clone();
            *outbound.version_mut() = Version::HTTP_11;
            *outbound.headers_mut() = headers.clone();

            // The response timeout covers time spent waiting for the upstream.
            // Waiting for the client's body is bounded by `body_read_timeout`.
            progress.touch(false);
            let outcome = tokio::select! {
                biased;
                result = client.request(outbound) => Some(result),
                () = progress.stalled(response_timeout) => None,
            };
            let can_retry = replayable && retries_left > 0 && !saw_frame.load(Ordering::SeqCst);

            match outcome {
                Some(Ok(response)) => {
                    if exceeded.load(Ordering::SeqCst) {
                        return error_response(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                        // Upgrade forwarding is P1 (PX-10).
                        return error_response(StatusCode::BAD_GATEWAY);
                    }
                    return proxy_response(response, upstream.idle_timeout);
                }
                Some(Err(error)) => {
                    if exceeded.load(Ordering::SeqCst) {
                        return error_response(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    // A client that was too slow sending its request body shows
                    // up as an io::Error(TimedOut) in the body error chain. It is
                    // a client failure, not an upstream one, so never retry it.
                    // An upstream connect timeout also carries TimedOut, but
                    // `is_connect()` distinguishes it and it maps to 504.
                    let timed_out = error_has_timed_out_io(&error);
                    if timed_out && !error.is_connect() {
                        return error_response(StatusCode::REQUEST_TIMEOUT);
                    }
                    if progress.body_failed.load(Ordering::SeqCst) {
                        return error_response(StatusCode::BAD_REQUEST);
                    }
                    if can_retry {
                        retries_left -= 1;
                        continue;
                    }
                    if timed_out && error.is_connect() {
                        return error_response(StatusCode::GATEWAY_TIMEOUT);
                    }
                    return error_response(StatusCode::BAD_GATEWAY);
                }
                None => {
                    if exceeded.load(Ordering::SeqCst) {
                        return error_response(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    if can_retry {
                        retries_left -= 1;
                        continue;
                    }
                    return error_response(StatusCode::GATEWAY_TIMEOUT);
                }
            }
        }
    }
}

/// The longest response timeout any route may apply to `upstream`.
#[cfg(target_os = "linux")]
fn longest_response_timeout(config: &Config, upstream: &UpstreamConfig) -> Duration {
    config
        .servers
        .iter()
        .flat_map(|server| &server.routes)
        .filter(|route| {
            matches!(&route.action, RouteAction::Proxy { upstream: used } if used.name == upstream.name)
        })
        .filter_map(|route| route.response_timeout)
        .fold(upstream.response_timeout, Duration::max)
}

/// Build the headers sent to the upstream.
///
/// Hop-by-hop headers, framing headers, and any client supplied forwarded
/// headers are removed; the forwarded headers are rebuilt from the peer
/// identity the core resolved (HTTP-10, PX-05/06).
fn proxy_request_headers(
    incoming: &HeaderMap,
    target: SocketAddr,
    client_ip: IpAddr,
    scheme: Scheme,
) -> HeaderMap {
    // Capture the original Host before hop-by-hop removal so that a
    // `Connection: host` token cannot make us lose it.
    let original_host = incoming.get(HOST).cloned();

    let mut headers = incoming.clone();
    remove_hop_by_hop(&mut headers);
    // Framing is rebuilt by hyper from the body's size hint (LimitedBody
    // forwards the inner hint). `Expect` is answered by our own HTTP/1 server
    // when it polls the body, so it must not be forwarded.
    headers.remove(CONTENT_LENGTH);
    headers.remove(EXPECT);
    headers.remove(TRANSFER_ENCODING);

    // Never forward untrusted forwarded headers.
    headers.remove(X_FORWARDED_FOR);
    headers.remove(X_FORWARDED_PROTO);
    headers.remove(X_FORWARDED_HOST);
    headers.remove(FORWARDED);

    if let Ok(value) = HeaderValue::from_str(&client_ip.to_string()) {
        headers.insert(X_FORWARDED_FOR, value);
    }
    headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static(scheme.as_str()));
    if let Some(host) = &original_host {
        headers.insert(X_FORWARDED_HOST, host.clone());
    }

    // Preserve the original Host, or synthesize it from the upstream authority
    // when the client sent none.
    if !headers.contains_key(HOST) {
        if let Some(host) =
            original_host.or_else(|| HeaderValue::from_str(&target.to_string()).ok())
        {
            headers.insert(HOST, host);
        }
    }
    headers
}

/// Build the headers returned to the client.
///
/// Hop-by-hop headers (including those named in `Connection`) are removed.
/// `Content-Length` is preserved: the streaming wrappers do not change the byte
/// count and hyper can frame the response from it.
fn proxy_response_headers(incoming: &HeaderMap) -> HeaderMap {
    let mut headers = incoming.clone();
    remove_hop_by_hop(&mut headers);
    headers.remove(TRANSFER_ENCODING);
    headers.remove(TRAILER);
    headers
}

/// Convert an upstream response into a downstream response.
fn proxy_response(response: Response<Incoming>, idle_timeout: Duration) -> Response<ResBody> {
    let (parts, body) = response.into_parts();
    let headers = proxy_response_headers(&parts.headers);
    let body = IdleTimeoutBody::new(body, idle_timeout);
    let mut out = Response::new(box_body(body));
    *out.status_mut() = parts.status;
    *out.headers_mut() = headers;
    out
}

/// Build the absolute URI for an upstream request.
fn build_upstream_uri(target: SocketAddr, raw_target: &str) -> Result<Uri, http::uri::InvalidUri> {
    format!("http://{target}{raw_target}").parse::<Uri>()
}

/// True when the incoming `Content-Length` declares a body over `limit`.
fn exceeds_body_limit(headers: &HeaderMap, limit: u64) -> bool {
    headers
        .get_all(CONTENT_LENGTH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.trim().parse::<u64>().ok())
        .any(|len| len > limit)
}

/// Methods that may be retried when the request is replayable (PX-08).
fn is_idempotent_method(method: &Method) -> bool {
    matches!(
        method.as_str(),
        "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS" | "TRACE"
    )
}

/// Does the error's source chain contain an `io::Error` with
/// `ErrorKind::TimedOut`?
fn error_has_timed_out_io(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::TimedOut {
                return true;
            }
        }
        current = err.source();
    }
    false
}

/// A fresh empty request body for retry attempts.
fn empty_req_body() -> ReqBody {
    Empty::<Bytes>::new()
        .map_err(|never| -> BoxError { match never {} })
        .boxed_unsync()
}

/// Tracks who a proxied request is waiting for while its body is uploaded.
///
/// The upstream is on the clock except while the proxy waits for more body
/// bytes from the client, and every body frame restarts that clock. An upload
/// therefore takes as long as it needs, while an upstream that stops reading or
/// never answers still hits the response timeout.
struct UploadProgress {
    /// The client's body was malformed or broke off.
    body_failed: AtomicBool,
    state: Mutex<UploadState>,
    resumed: Notify,
}

#[derive(Clone, Copy)]
struct UploadState {
    waiting_for_client: bool,
    since: Instant,
}

impl Default for UploadProgress {
    fn default() -> Self {
        UploadProgress {
            body_failed: AtomicBool::new(false),
            state: Mutex::new(UploadState {
                waiting_for_client: false,
                since: Instant::now(),
            }),
            resumed: Notify::new(),
        }
    }
}

impl UploadProgress {
    fn lock(&self) -> std::sync::MutexGuard<'_, UploadState> {
        // The state is plain data, so it stays valid if a holder panicked.
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Record activity now, and whether the client owes the next bytes.
    fn touch(&self, waiting_for_client: bool) {
        let mut state = self.lock();
        let resumed = state.waiting_for_client && !waiting_for_client;
        *state = UploadState {
            waiting_for_client,
            since: Instant::now(),
        };
        drop(state);
        if resumed {
            self.resumed.notify_one();
        }
    }

    /// Resolves once the upstream has kept the proxy waiting for `timeout`.
    async fn stalled(&self, timeout: Duration) {
        loop {
            let state = *self.lock();
            if state.waiting_for_client {
                self.resumed.notified().await;
                continue;
            }
            let deadline = state.since + timeout;
            if deadline <= Instant::now() {
                return;
            }
            tokio::time::sleep_until(deadline).await;
        }
    }
}

/// Streaming request body limiter.
///
/// Counts data frame bytes and fails once `limit` is exceeded. The inner body's
/// size hint is forwarded untouched so hyper can frame the outbound request
/// with `Content-Length` when the incoming length is known.
struct LimitedBody<B> {
    inner: B,
    limit: u64,
    seen: u64,
    exceeded: Arc<AtomicBool>,
    saw_frame: Arc<AtomicBool>,
    progress: Arc<UploadProgress>,
}

impl<B> Drop for LimitedBody<B> {
    fn drop(&mut self) {
        // The upload is over; from here only the upstream can be late.
        self.progress.touch(false);
    }
}

impl<B> LimitedBody<B> {
    fn new(
        inner: B,
        limit: u64,
        exceeded: Arc<AtomicBool>,
        saw_frame: Arc<AtomicBool>,
        progress: Arc<UploadProgress>,
    ) -> Self {
        LimitedBody {
            inner,
            limit,
            seen: 0,
            exceeded,
            saw_frame,
            progress,
        }
    }
}

impl<B> Body for LimitedBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        this.progress.touch(polled.is_pending());
        match polled {
            Poll::Ready(Some(Ok(frame))) => {
                this.saw_frame.store(true, Ordering::SeqCst);
                if let Some(data) = frame.data_ref() {
                    let next = this.seen.saturating_add(data.len() as u64);
                    if next > this.limit {
                        this.exceeded.store(true, Ordering::SeqCst);
                        return Poll::Ready(Some(Err(Box::new(BodyLimitExceeded))));
                    }
                    this.seen = next;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.progress.body_failed.store(true, Ordering::SeqCst);
                Poll::Ready(Some(Err(error.into())))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Wraps an upstream response body and fails if waiting for the next frame
/// takes longer than the upstream idle timeout.
///
/// The timer is allocated only when the inner body returns `Pending` and is
/// discarded whenever a frame arrives, so ready streams never allocate it and
/// every frame resets the deadline.
struct IdleTimeoutBody<B> {
    inner: B,
    idle_timeout: Duration,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<B> IdleTimeoutBody<B> {
    fn new(inner: B, idle_timeout: Duration) -> Self {
        IdleTimeoutBody {
            inner,
            idle_timeout,
            sleep: None,
        }
    }
}

impl<B> Body for IdleTimeoutBody<B>
where
    B: Body + Unpin,
    B::Error: Into<BoxError>,
{
    type Data = B::Data;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                // A frame arrived: reset the idle deadline.
                this.sleep = None;
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                if this.sleep.is_none() {
                    this.sleep = Some(Box::pin(tokio::time::sleep(this.idle_timeout)));
                }
                let sleep = this.sleep.as_mut().expect("sleep was just installed");
                match sleep.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Some(Err(Box::new(UpstreamIdleTimeout)))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Error returned by [`LimitedBody`] when the route's body limit is exceeded.
#[derive(Debug)]
struct BodyLimitExceeded;

impl std::fmt::Display for BodyLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request body limit exceeded")
    }
}

impl std::error::Error for BodyLimitExceeded {}

/// Error returned by [`IdleTimeoutBody`] when the upstream stalls mid-body.
#[derive(Debug)]
struct UpstreamIdleTimeout;

impl std::fmt::Display for UpstreamIdleTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("upstream response body idle timeout")
    }
}

impl std::error::Error for UpstreamIdleTimeout {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use http::header::{CONNECTION, UPGRADE};

    /// In-memory body used to exercise the wrappers without hyper.
    struct TestBody {
        frames: VecDeque<Result<Bytes, BoxError>>,
        exact: Option<u64>,
    }

    impl TestBody {
        fn data(chunks: &[&'static [u8]], exact: Option<u64>) -> Self {
            TestBody {
                frames: chunks
                    .iter()
                    .map(|chunk| Ok(Bytes::from_static(chunk)))
                    .collect(),
                exact,
            }
        }
    }

    impl Body for TestBody {
        type Data = Bytes;
        type Error = BoxError;

        fn poll_frame(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            let this = self.get_mut();
            match this.frames.pop_front() {
                Some(Ok(data)) => Poll::Ready(Some(Ok(Frame::data(data)))),
                Some(Err(error)) => Poll::Ready(Some(Err(error))),
                None => Poll::Ready(None),
            }
        }

        fn size_hint(&self) -> SizeHint {
            match self.exact {
                Some(len) => SizeHint::with_exact(len),
                None => SizeHint::default(),
            }
        }
    }

    #[test]
    fn proxy_set_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ProxySet>();
    }

    #[test]
    fn idempotent_methods_are_recognized() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
            Method::TRACE,
        ] {
            assert!(is_idempotent_method(&method), "{method:?}");
        }
        for method in [Method::POST, Method::PATCH, Method::CONNECT] {
            assert!(!is_idempotent_method(&method), "{method:?}");
        }
    }

    #[test]
    fn upstream_uri_preserves_encoded_path_and_query() {
        let target: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let uri = build_upstream_uri(target, "/a%20b/c?x=1&next=%2Fhere").unwrap();
        assert_eq!(
            uri.to_string(),
            "http://127.0.0.1:8080/a%20b/c?x=1&next=%2Fhere"
        );

        let target: SocketAddr = "[::1]:9090".parse().unwrap();
        let uri = build_upstream_uri(target, "/").unwrap();
        assert_eq!(uri.to_string(), "http://[::1]:9090/");
    }

    #[test]
    fn upstream_uri_rejects_invalid_raw_target() {
        let target: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert!(build_upstream_uri(target, "/bad path").is_err());
    }

    #[test]
    fn content_length_over_limit_is_rejected() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("100"));
        assert!(exceeds_body_limit(&headers, 99));
        assert!(!exceeds_body_limit(&headers, 100));

        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("not-a-number"));
        assert!(!exceeds_body_limit(&headers, 1));

        let mut headers = HeaderMap::new();
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("5"));
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("50"));
        assert!(exceeds_body_limit(&headers, 10));
    }

    #[test]
    fn upstream_request_headers_are_sanitized() {
        let target: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let mut incoming = HeaderMap::new();
        incoming.insert(HOST, HeaderValue::from_static("example.com"));
        incoming.append(X_FORWARDED_FOR, HeaderValue::from_static("6.6.6.6"));
        incoming.append(X_FORWARDED_FOR, HeaderValue::from_static("7.7.7.7"));
        incoming.insert(X_FORWARDED_PROTO, HeaderValue::from_static("https"));
        incoming.insert(X_FORWARDED_HOST, HeaderValue::from_static("forged.example"));
        incoming.insert(FORWARDED, HeaderValue::from_static("for=6.6.6.6"));
        incoming.insert(CONNECTION, HeaderValue::from_static("keep-alive, x-hop"));
        incoming.insert("x-hop", HeaderValue::from_static("drop"));
        incoming.insert("x-end-to-end", HeaderValue::from_static("keep"));
        incoming.insert(CONTENT_LENGTH, HeaderValue::from_static("10"));
        incoming.insert(EXPECT, HeaderValue::from_static("100-continue"));
        incoming.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        incoming.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        incoming.insert(UPGRADE, HeaderValue::from_static("websocket"));

        let headers = proxy_request_headers(
            &incoming,
            target,
            "203.0.113.9".parse().unwrap(),
            Scheme::Https,
        );

        assert_eq!(headers.get(HOST).unwrap(), "example.com");
        assert_eq!(headers.get_all(X_FORWARDED_FOR).iter().count(), 1);
        assert_eq!(headers.get(X_FORWARDED_FOR).unwrap(), "203.0.113.9");
        assert_eq!(headers.get(X_FORWARDED_PROTO).unwrap(), "https");
        assert_eq!(headers.get(X_FORWARDED_HOST).unwrap(), "example.com");
        assert!(headers.get(FORWARDED).is_none());
        assert!(headers.get("x-hop").is_none());
        assert!(headers.get("x-end-to-end").unwrap() == "keep");
        assert!(headers.get(CONNECTION).is_none());
        assert!(headers.get("keep-alive").is_none());
        assert!(headers.get(UPGRADE).is_none());
        assert!(headers.get(CONTENT_LENGTH).is_none());
        assert!(headers.get(EXPECT).is_none());
        assert!(headers.get(TRANSFER_ENCODING).is_none());
    }

    #[test]
    fn upstream_request_headers_add_host_from_target_when_missing() {
        let target: SocketAddr = "[::1]:8080".parse().unwrap();
        let mut incoming = HeaderMap::new();
        incoming.insert(X_FORWARDED_HOST, HeaderValue::from_static("forged.example"));

        let headers = proxy_request_headers(
            &incoming,
            target,
            "2001:db8::1".parse().unwrap(),
            Scheme::Http,
        );

        assert_eq!(headers.get(HOST).unwrap(), "[::1]:8080");
        assert!(headers.get(X_FORWARDED_HOST).is_none());
        assert_eq!(headers.get(X_FORWARDED_FOR).unwrap(), "2001:db8::1");
        assert_eq!(headers.get(X_FORWARDED_PROTO).unwrap(), "http");
    }

    #[test]
    fn connection_header_cannot_suppress_original_host() {
        let target: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let mut incoming = HeaderMap::new();
        incoming.insert(HOST, HeaderValue::from_static("example.com"));
        incoming.insert(CONNECTION, HeaderValue::from_static("host"));

        let headers = proxy_request_headers(
            &incoming,
            target,
            "203.0.113.9".parse().unwrap(),
            Scheme::Http,
        );

        assert_eq!(headers.get(HOST).unwrap(), "example.com");
        assert_eq!(headers.get(X_FORWARDED_HOST).unwrap(), "example.com");
    }

    #[test]
    fn response_headers_drop_hop_by_hop_and_keep_content_length() {
        let mut incoming = HeaderMap::new();
        incoming.insert(CONTENT_LENGTH, HeaderValue::from_static("42"));
        incoming.insert("content-type", HeaderValue::from_static("text/plain"));
        incoming.insert(CONNECTION, HeaderValue::from_static("close, x-hop"));
        incoming.insert("x-hop", HeaderValue::from_static("secret"));
        incoming.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        incoming.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        incoming.insert(TRAILER, HeaderValue::from_static("x-trailer"));
        incoming.insert("x-end-to-end", HeaderValue::from_static("kept"));

        let headers = proxy_response_headers(&incoming);

        assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "42");
        assert_eq!(headers.get("content-type").unwrap(), "text/plain");
        assert_eq!(headers.get("x-end-to-end").unwrap(), "kept");
        assert!(headers.get(CONNECTION).is_none());
        assert!(headers.get("x-hop").is_none());
        assert!(headers.get("keep-alive").is_none());
        assert!(headers.get(TRANSFER_ENCODING).is_none());
        assert!(headers.get(TRAILER).is_none());
    }

    /// A tiny wrapper modelling hyper's error chain (a custom error whose
    /// source is the underlying cause).
    #[derive(Debug)]
    struct ChainError(BoxError);

    impl std::fmt::Display for ChainError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("outer error")
        }
    }

    impl std::error::Error for ChainError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    #[test]
    fn timed_out_io_error_is_found_in_source_chain() {
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "slow client");
        let wrapped = ChainError(Box::new(timed_out));
        assert!(error_has_timed_out_io(&wrapped));

        let other = ChainError(Box::new(std::io::Error::other("not a timeout")));
        assert!(!error_has_timed_out_io(&other));
    }

    #[tokio::test]
    async fn limited_body_allows_exact_limit_and_forwards_size_hint() {
        let exceeded = Arc::new(AtomicBool::new(false));
        let saw_frame = Arc::new(AtomicBool::new(false));
        let body = TestBody::data(&[&b"hello"[..], &b" world"[..]], Some(11));
        let limited = LimitedBody::new(
            body,
            11,
            exceeded.clone(),
            saw_frame.clone(),
            Arc::default(),
        );

        assert_eq!(limited.size_hint().exact(), Some(11));

        let collected = limited.collect().await.expect("body is within the limit");
        assert_eq!(collected.to_bytes(), Bytes::from_static(b"hello world"));
        assert!(!exceeded.load(Ordering::SeqCst));
        assert!(saw_frame.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn limited_body_fails_and_flags_after_limit() {
        let exceeded = Arc::new(AtomicBool::new(false));
        let saw_frame = Arc::new(AtomicBool::new(false));
        let body = TestBody::data(&[&b"hello"[..], &b" world"[..]], None);
        let limited =
            LimitedBody::new(body, 8, exceeded.clone(), saw_frame.clone(), Arc::default());

        assert!(limited.collect().await.is_err());
        assert!(exceeded.load(Ordering::SeqCst));
        assert!(saw_frame.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn limited_body_propagates_inner_errors_without_flagging_limit() {
        let exceeded = Arc::new(AtomicBool::new(false));
        let saw_frame = Arc::new(AtomicBool::new(false));
        let mut body = TestBody::data(&[], None);
        body.frames
            .push_back(Err(std::io::Error::other("client body failed").into()));
        let limited =
            LimitedBody::new(body, 8, exceeded.clone(), saw_frame.clone(), Arc::default());

        assert!(limited.collect().await.is_err());
        assert!(!exceeded.load(Ordering::SeqCst));
        assert!(!saw_frame.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn idle_timeout_body_passes_ready_frames() {
        let body = TestBody::data(&[&b"a"[..], &b"b"[..]], Some(2));
        let wrapped = IdleTimeoutBody::new(body, Duration::ZERO);

        let collected = wrapped
            .collect()
            .await
            .expect("ready frames must not time out");
        assert_eq!(collected.to_bytes(), Bytes::from_static(b"ab"));
    }

    struct StalledBody;

    impl Body for StalledBody {
        type Data = Bytes;
        type Error = BoxError;

        fn poll_frame(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn idle_timeout_body_fails_when_upstream_stalls() {
        let wrapped = IdleTimeoutBody::new(StalledBody, Duration::from_millis(10));

        let collected = tokio::time::timeout(Duration::from_secs(5), wrapped.collect())
            .await
            .expect("idle wrapper must complete");
        assert!(collected.is_err());
    }
}
