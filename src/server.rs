//! Runtime core: listeners, connection management, request dispatch, admin
//! endpoints, metrics, logging, and graceful shutdown.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{ALLOW, CONNECTION, CONTENT_LENGTH, HOST, LOCATION};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body::Body;
use http_body_util::BodyExt;
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use ipnet::IpNet;
use tokio::net::TcpListener;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use crate::http_util::{
    apply_server_header, body_empty, box_body, error_response, json_response, normalize_path,
    strip_body_for_head, BoxError, ResBody,
};
use crate::logger::{duration_ms, FieldValue, Logger};
use crate::metrics::{ConnectionGuard, Metrics};
use crate::model::{
    Config, LogLevel, RequestMeta, RouteAction, RouteConfig, Scheme, ServerConfig, UnknownHost,
    VERSION,
};
use crate::proxy::ProxySet;
use crate::static_files;
use crate::timeout_io::{IoState, TimeoutIo, WatchBody};
use crate::tls::{build_listener_tls, ListenerTlsConfig};
use crate::worker::WorkerPool;

/// Error returned when the server cannot start.
#[derive(Debug)]
pub struct StartError(pub String);

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartError {}

/// A running NERO instance. Dropping it aborts all listeners and connections;
/// prefer calling [`RunningServer::shutdown`] for graceful shutdown.
pub struct RunningServer {
    data_tasks: JoinSet<()>,
    admin_task: Option<JoinHandle<()>>,
    shutdown_tx: watch::Sender<bool>,
    admin_stop_tx: Option<watch::Sender<bool>>,
    data_addrs: Vec<SocketAddr>,
    admin_addr: Option<SocketAddr>,
    metrics: Arc<Metrics>,
    logger: Arc<Logger>,
    shutdown_timeout: Duration,
    /// Keeps the worker runtimes alive until every connection has ended.
    _workers: Arc<WorkerPool>,
}

impl RunningServer {
    /// Actual addresses bound for data listeners (resolves port 0).
    pub fn data_addrs(&self) -> &[SocketAddr] {
        &self.data_addrs
    }

    /// Actual address bound for the admin listener, if enabled.
    pub fn admin_addr(&self) -> Option<SocketAddr> {
        self.admin_addr
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }

    pub fn logger(&self) -> Arc<Logger> {
        self.logger.clone()
    }

    /// Stop accepting connections, finish in-flight requests within the
    /// configured shutdown timeout, then stop the admin listener.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        let wait = self.shutdown_timeout + Duration::from_secs(1);
        let drained = tokio::time::timeout(wait, async {
            while self.data_tasks.join_next().await.is_some() {}
        })
        .await
        .is_ok();
        if !drained {
            self.data_tasks.abort_all();
            while self.data_tasks.join_next().await.is_some() {}
        }
        // Stop the admin listener after data connections have drained so the
        // health endpoint reports "shutting_down" (503) during the drain.
        if let Some(tx) = self.admin_stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(mut task) = self.admin_task.take() {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        self.logger.log(LogLevel::Info, "server.stopped", vec![]);
        self.logger.shutdown();
    }
}

/// Shared state for all listeners of one server process.
pub(crate) struct Shared {
    pub(crate) config: Arc<Config>,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) logger: Arc<Logger>,
    pub(crate) proxy: Arc<ProxySet>,
    semaphore: Arc<Semaphore>,
    shutdown: watch::Receiver<bool>,
    workers: Arc<WorkerPool>,
}

/// One bound listen address and the server blocks served on it.
pub(crate) struct ListenerInfo {
    pub(crate) servers: Vec<usize>,
    tls: Option<Arc<ListenerTlsConfig>>,
}

/// Per-connection context shared by every request on that connection.
struct ConnCtx {
    shared: Arc<Shared>,
    listener: Arc<ListenerInfo>,
    io_state: Arc<IoState>,
    peer_ip: IpAddr,
    scheme: Scheme,
    tls_selected_server: Option<usize>,
}

impl ConnCtx {
    fn default_server(&self) -> usize {
        self.listener.servers[0]
    }

    fn find_server_by_name(&self, host: &str) -> Option<usize> {
        self.listener.servers.iter().copied().find(|&i| {
            self.shared.config.servers[i]
                .server_names
                .iter()
                .any(|n| n == host)
        })
    }
}

/// Data returned by request handling that is needed for access logging.
struct AccessSeed {
    request_id: u64,
    client_ip: IpAddr,
    host: String,
    method: Method,
    path: String,
    upstream: String,
    started: Instant,
}

/// Start NERO: bind all listeners, build TLS contexts, and spawn accept loops.
pub async fn start(config: Arc<Config>, logger: Arc<Logger>) -> Result<RunningServer, StartError> {
    let metrics = Metrics::new();
    let proxy = Arc::new(ProxySet::new(&config));
    let semaphore = Arc::new(Semaphore::new(config.limits.max_connections.max(1)));
    let workers = WorkerPool::start(config.runtime.worker_threads.resolve())
        .map(Arc::new)
        .map_err(|e| StartError(format!("cannot start worker threads: {e}")))?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (admin_stop_tx, admin_stop_rx) = watch::channel(false);
    let shared = Arc::new(Shared {
        config: config.clone(),
        metrics: metrics.clone(),
        logger: logger.clone(),
        proxy,
        semaphore,
        shutdown: shutdown_rx,
        workers: workers.clone(),
    });

    let groups = group_listeners(&config);

    // Bind every data listener before spawning anything so a partial failure
    // leaves no background tasks behind.
    let mut bound: Vec<(SocketAddr, TcpListener, Arc<ListenerInfo>, SocketAddr)> = Vec::new();
    for (addr, servers) in groups {
        let std_listener = bind_listener(addr)
            .map_err(|e| StartError(format!("cannot bind data listener {addr}: {e}")))?;
        let local_addr = std_listener
            .local_addr()
            .map_err(|e| StartError(format!("cannot read local address for {addr}: {e}")))?;
        let tls = if config.servers[servers[0]].tls.is_some() {
            let built = build_listener_tls(&config, &servers).map_err(|e| {
                StartError(format!(
                    "cannot configure TLS on listener {addr}: {} (fix: {})",
                    e.problem, e.fix
                ))
            })?;
            Some(Arc::new(built))
        } else {
            None
        };
        let info = Arc::new(ListenerInfo { servers, tls });
        let listener = TcpListener::from_std(std_listener)
            .map_err(|e| StartError(format!("cannot register listener {addr}: {e}")))?;
        bound.push((addr, listener, info, local_addr));
    }

    // Bind the admin listener (kept alive during data drain).
    let mut admin: Option<(TcpListener, SocketAddr)> = None;
    if config.admin.enabled {
        let addr = config.admin.listen;
        let std_listener = bind_listener(addr)
            .map_err(|e| StartError(format!("cannot bind admin listener {addr}: {e}")))?;
        let local_addr = std_listener
            .local_addr()
            .map_err(|e| StartError(format!("cannot read admin local address {addr}: {e}")))?;
        let listener = TcpListener::from_std(std_listener)
            .map_err(|e| StartError(format!("cannot register admin listener {addr}: {e}")))?;
        admin = Some((listener, local_addr));
    }

    let mut data_tasks: JoinSet<()> = JoinSet::new();
    let mut data_addrs = Vec::new();
    for (cfg_addr, listener, info, local_addr) in bound {
        let shared = shared.clone();
        let is_tls = info.tls.is_some();
        data_tasks.spawn(async move {
            data_accept_loop(listener, info, shared, cfg_addr).await;
        });
        data_addrs.push(local_addr);
        logger.log(
            LogLevel::Info,
            "listener.started",
            vec![
                ("address", FieldValue::from(local_addr.to_string())),
                ("tls", FieldValue::from(is_tls)),
            ],
        );
    }

    let mut admin_task = None;
    let mut admin_addr = None;
    if let Some((listener, local_addr)) = admin {
        admin_addr = Some(local_addr);
        let admin_ctx = AdminCtx {
            config: config.clone(),
            metrics: metrics.clone(),
            logger: logger.clone(),
            shutdown: shared.shutdown.clone(),
            io_timeouts: config.timeouts,
        };
        let admin_shutdown_timeout = config.runtime.shutdown_timeout;
        let task = tokio::spawn(async move {
            admin_accept_loop(listener, admin_ctx, admin_stop_rx, admin_shutdown_timeout).await;
        });
        admin_task = Some(task);
        logger.log(
            LogLevel::Info,
            "admin.started",
            vec![("address", FieldValue::from(local_addr.to_string()))],
        );
    }

    logger.log(
        LogLevel::Info,
        "server.started",
        vec![
            ("version", FieldValue::from(VERSION)),
            (
                "worker_threads",
                FieldValue::from(config.runtime.worker_threads.resolve()),
            ),
            ("listeners", FieldValue::from(data_addrs.len())),
        ],
    );

    Ok(RunningServer {
        data_tasks,
        admin_task,
        shutdown_tx,
        admin_stop_tx: if admin_addr.is_some() {
            Some(admin_stop_tx)
        } else {
            None
        },
        data_addrs,
        admin_addr,
        metrics,
        logger,
        shutdown_timeout: config.runtime.shutdown_timeout,
        _workers: workers,
    })
}

/// Group server blocks by listen address, preserving config order.
fn group_listeners(config: &Config) -> Vec<(SocketAddr, Vec<usize>)> {
    let mut index: HashMap<SocketAddr, usize> = HashMap::new();
    let mut groups: Vec<(SocketAddr, Vec<usize>)> = Vec::new();
    for (server_idx, server) in config.servers.iter().enumerate() {
        for addr in &server.listen {
            match index.get(addr) {
                Some(&i) => groups[i].1.push(server_idx),
                None => {
                    index.insert(*addr, groups.len());
                    groups.push((*addr, vec![server_idx]));
                }
            }
        }
    }
    groups
}

fn bind_listener(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    if addr.is_ipv6() {
        // Keep IPv4 and IPv6 wildcard listeners independent (RT-01).
        socket.set_only_v6(true)?;
    }
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

// ---------------------------------------------------------------------------
// Accept loops
// ---------------------------------------------------------------------------

async fn data_accept_loop(
    listener: TcpListener,
    info: Arc<ListenerInfo>,
    shared: Arc<Shared>,
    _cfg_addr: SocketAddr,
) {
    let mut conns: JoinSet<()> = JoinSet::new();
    let mut shutdown = shared.shutdown.clone();
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            Some(joined) = conns.join_next(), if !conns.is_empty() => {
                log_join_result(joined, &shared.logger);
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        let guard = ConnectionGuard::new(shared.metrics.clone());
                        match shared.semaphore.clone().try_acquire_owned() {
                            Ok(permit) => {
                                let info = info.clone();
                                let shared_conn = shared.clone();
                                let shutdown_conn = shared.shutdown.clone();
                                // Move the socket to its worker's runtime.
                                let stream = match stream.into_std() {
                                    Ok(stream) => stream,
                                    Err(_) => continue,
                                };
                                let worker = shared.workers.next();
                                conns.spawn_on(async move {
                                    let Ok(stream) = tokio::net::TcpStream::from_std(stream) else {
                                        return;
                                    };
                                    serve_accepted(stream, peer, info, shared_conn, shutdown_conn, guard, permit).await;
                                }, worker);
                            }
                            Err(_) => {
                                // Connection limit reached: reply 503 and close.
                                shared.metrics.record_failed_request();
                                let logger = shared.logger.clone();
                                let write_timeout = shared.config.timeouts.write;
                                conns.spawn(async move {
                                    let _guard = guard;
                                    let _ = tokio::time::timeout(write_timeout, async move {
                                        use tokio::io::AsyncWriteExt;
                                        let mut stream = stream;
                                        let _ = stream
                                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                                            .await;
                                        let _ = stream.shutdown().await;
                                    })
                                    .await;
                                    logger.log(LogLevel::Warn, "connection.limit_reached", vec![]);
                                    let _ = peer;
                                });
                            }
                        }
                    }
                    Err(e) => {
                        // Back off briefly when file descriptors run out (§8).
                        match e.raw_os_error() {
                            Some(24) | Some(23) => {
                                shared.logger.log(
                                    LogLevel::Error,
                                    "accept.fd_exhausted",
                                    vec![("error", FieldValue::from(e.to_string()))],
                                );
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            _ => {
                                shared.logger.log(
                                    LogLevel::Debug,
                                    "accept.error",
                                    vec![("error", FieldValue::from(e.to_string()))],
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Graceful drain of existing connections within the deadline.
    let deadline = tokio::time::Instant::now() + shared.config.runtime.shutdown_timeout;
    while !conns.is_empty() {
        match tokio::time::timeout_at(deadline, conns.join_next()).await {
            Ok(Some(joined)) => log_join_result(joined, &shared.logger),
            Ok(None) => break,
            Err(_) => {
                conns.abort_all();
                break;
            }
        }
    }
    while let Some(joined) = conns.join_next().await {
        log_join_result(joined, &shared.logger);
    }
}

fn log_join_result(joined: Result<(), tokio::task::JoinError>, logger: &Logger) {
    if let Err(e) = joined {
        if e.is_panic() {
            logger.log(
                LogLevel::Error,
                "connection.panic",
                vec![("error", FieldValue::from(e.to_string()))],
            );
        }
    }
}

async fn serve_accepted(
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    info: Arc<ListenerInfo>,
    shared: Arc<Shared>,
    shutdown: watch::Receiver<bool>,
    guard: ConnectionGuard,
    permit: OwnedSemaphorePermit,
) {
    let _guard = guard;
    let _permit = permit;
    let io_state = IoState::new(
        &shared.config.timeouts,
        shared.config.limits.max_header_bytes,
    );
    let peer_ip = peer.ip();
    if let Some(tls_cfg) = info.tls.clone() {
        let handshake_timeout = shared.config.timeouts.tls_handshake;
        let handshake = async {
            let acceptor = tokio_rustls::LazyConfigAcceptor::new(
                tokio_rustls::rustls::server::Acceptor::default(),
                stream,
            );
            let start = acceptor.await.inspect_err(|e| {
                shared.logger.log(
                    LogLevel::Debug,
                    "tls.client_hello_error",
                    vec![("error", FieldValue::from(e.to_string()))],
                );
            })?;
            let sni = start
                .client_hello()
                .server_name()
                .map(|s| s.to_ascii_lowercase());
            let config_server = tls_cfg.select_server(sni.as_deref()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "no certificate for the requested SNI name",
                )
            })?;
            let Some(cfg) = tls_cfg.config_for(config_server) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing TLS configuration",
                ));
            };
            let tls_stream = start.into_stream(cfg.clone()).await?;
            // If the client sent no SNI, selection stays Host-based.
            let selected = if sni.is_some() {
                Some(config_server)
            } else {
                None
            };
            Ok::<_, io::Error>((tls_stream, selected))
        };
        match tokio::time::timeout(handshake_timeout, handshake).await {
            Ok(Ok((tls_stream, selected))) => {
                #[cfg(target_os = "linux")]
                let tls_stream = match crate::fast::serve(
                    tls_stream,
                    peer_ip,
                    Scheme::Https,
                    selected,
                    &info,
                    &shared,
                    shutdown.clone(),
                )
                .await
                {
                    crate::fast::Exit::Closed => return,
                    crate::fast::Exit::HandOff(stream, read) => {
                        crate::fast::Rewind::new(read, stream)
                    }
                };
                serve_connection(
                    tls_stream,
                    peer_ip,
                    info,
                    shared,
                    shutdown,
                    io_state,
                    Scheme::Https,
                    selected,
                )
                .await;
            }
            Ok(Err(e)) => {
                shared.logger.log(
                    LogLevel::Debug,
                    "tls.handshake_failed",
                    vec![
                        ("peer", FieldValue::from(peer_ip.to_string())),
                        ("error", FieldValue::from(e.to_string())),
                    ],
                );
            }
            Err(_) => {
                shared.logger.log(
                    LogLevel::Debug,
                    "tls.handshake_timeout",
                    vec![("peer", FieldValue::from(peer_ip.to_string()))],
                );
            }
        }
    } else {
        #[cfg(target_os = "linux")]
        let stream = match crate::fast::serve(
            stream,
            peer_ip,
            Scheme::Http,
            None,
            &info,
            &shared,
            shutdown.clone(),
        )
        .await
        {
            crate::fast::Exit::Closed => return,
            crate::fast::Exit::HandOff(stream, read) => crate::fast::Rewind::new(read, stream),
        };
        serve_connection(
            stream,
            peer_ip,
            info,
            shared,
            shutdown,
            io_state,
            Scheme::Http,
            None,
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_connection<S>(
    stream: S,
    peer_ip: IpAddr,
    info: Arc<ListenerInfo>,
    shared: Arc<Shared>,
    shutdown: watch::Receiver<bool>,
    io_state: Arc<IoState>,
    scheme: Scheme,
    tls_selected_server: Option<usize>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(TimeoutIo::new(stream, io_state.clone()));
    let ctx = Arc::new(ConnCtx {
        shared: shared.clone(),
        listener: info,
        io_state: io_state.clone(),
        peer_ip,
        scheme,
        tls_selected_server,
    });
    let service_ctx = ctx.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx = service_ctx.clone();
        async move { Ok::<_, Infallible>(handle_data_request(req, ctx).await) }
    });

    let mut builder = http1::Builder::new();
    builder
        .max_headers(shared.config.limits.max_headers)
        .max_header_size(shared.config.limits.max_header_bytes)
        .header_read_timeout(None::<Duration>)
        .keep_alive(true)
        .timer(TokioTimer::new());
    let buf_size = (shared.config.limits.max_header_bytes + 8192).max(64 * 1024);
    if buf_size >= 8192 {
        builder.max_buf_size(buf_size);
    }
    let conn = builder.serve_connection(io, service);
    tokio::pin!(conn);

    let mut shutdown = shutdown;
    let mut shutting = *shutdown.borrow();
    if shutting {
        conn.as_mut().graceful_shutdown();
    }
    let idle_timeout = shared.config.timeouts.keep_alive_idle;
    let mut idle_sleep = std::pin::pin!(tokio::time::sleep(idle_timeout));
    loop {
        tokio::select! {
            res = conn.as_mut() => {
                if let Err(e) = res {
                    if !e.is_canceled() {
                        shared.logger.log(
                            LogLevel::Debug,
                            "connection.error",
                            vec![
                                ("peer", FieldValue::from(peer_ip.to_string())),
                                ("error", FieldValue::from(e.to_string())),
                            ],
                        );
                    }
                }
                break;
            }
            changed = shutdown.changed(), if !shutting => {
                if changed.is_err() || *shutdown.borrow() {
                    conn.as_mut().graceful_shutdown();
                    shutting = true;
                }
            }
            _ = io_state.notified() => {
                idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }
            _ = idle_sleep.as_mut() => {
                if io_state.is_idle() {
                    shared.logger.log(
                        LogLevel::Debug,
                        "connection.idle_timeout",
                        vec![("peer", FieldValue::from(peer_ip.to_string()))],
                    );
                    break;
                }
                idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Request handling (data listeners)
// ---------------------------------------------------------------------------

async fn handle_data_request(req: Request<Incoming>, ctx: Arc<ConnCtx>) -> Response<ResBody> {
    let start = Instant::now();
    ctx.io_state.request_started();
    ctx.io_state
        .set_body_read_timeout(ctx.shared.config.timeouts.body_read);
    let request_id = ctx.shared.metrics.next_request_id();
    ctx.shared.metrics.record_request_received();

    let method = req.method().clone();
    let version = req.version();
    let raw_path = req.uri().path().to_string();
    let query = req.uri().query().map(|q| q.to_string());
    let client_ip = resolve_client_ip(
        ctx.peer_ip,
        req.headers(),
        &ctx.shared.config.http.trusted_proxies,
    );
    let scheme = resolve_scheme(
        ctx.peer_ip,
        req.headers(),
        &ctx.shared.config.http.trusted_proxies,
        ctx.scheme,
    );
    let host_raw = req
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let host_values = req.headers().get_all(HOST).iter().count();
    let host_present = host_values > 0;
    let host_normalized = if host_values > 1 {
        // Multiple Host headers are invalid (RFC 9112 §3.2).
        None
    } else {
        host_raw.as_deref().and_then(parse_host_header)
    };
    let access_host = host_raw.clone().unwrap_or_else(|| "-".to_string());
    let access_path = match &query {
        Some(q) if !q.is_empty() => format!("{raw_path}?{q}"),
        _ => raw_path.clone(),
    };

    let selected_server: Option<usize>;
    let mut selected_route: Option<Arc<RouteConfig>> = None;
    let mut upstream_label = "-".to_string();
    // Requests that carry both Content-Length and Transfer-Encoding are
    // rejected (HTTP-08). Hyper strips one of the two headers, so the IO layer
    // inspects the raw bytes.
    let ambiguous_framing = ctx.io_state.has_ambiguous_framing();

    let resp: Response<ResBody> = 'handle: {
        let server_idx =
            match choose_server(&ctx, version, host_normalized.as_deref(), host_present) {
                Ok(i) => i,
                Err(status) => {
                    selected_server = Some(
                        ctx.tls_selected_server
                            .unwrap_or_else(|| ctx.default_server()),
                    );
                    break 'handle error_response(if ambiguous_framing {
                        StatusCode::BAD_REQUEST
                    } else {
                        status
                    });
                }
            };
        selected_server = Some(server_idx);
        let config = &ctx.shared.config;
        let server = &config.servers[server_idx];

        if ambiguous_framing {
            break 'handle error_response(StatusCode::BAD_REQUEST);
        }

        let path = match normalize_path(&raw_path) {
            Ok(p) => p,
            Err(e) => break 'handle error_response(e.status()),
        };

        if server.redirect_to_https && scheme == Scheme::Http {
            // The Host port is the HTTP port, so only the name is reused.
            let host = host_normalized
                .clone()
                .or_else(|| server.server_names.first().cloned())
                .unwrap_or_default();
            let authority = https_authority(&host, server.https_port);
            let mut location = format!("https://{authority}{raw_path}");
            if let Some(q) = &query {
                if !q.is_empty() {
                    location.push('?');
                    location.push_str(q);
                }
            }
            let mut r = Response::new(body_empty());
            *r.status_mut() = StatusCode::PERMANENT_REDIRECT;
            if let Ok(v) = HeaderValue::from_str(&location) {
                r.headers_mut().insert(LOCATION, v);
            }
            r.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
            break 'handle r;
        }

        let meta = RequestMeta {
            method: method.clone(),
            path: path.clone(),
            raw_path: raw_path.clone(),
            query: query.clone(),
            client_ip,
            peer_ip: ctx.peer_ip,
            scheme,
            host: host_raw.clone(),
            server_index: server_idx,
            request_id,
        };

        let Some(route) = server.select_route(&path) else {
            break 'handle error_response(StatusCode::NOT_FOUND);
        };
        selected_route = Some(route.clone());

        if crate::http_util::ip_denied(client_ip, &route.allow_ips, &route.deny_ips) {
            break 'handle error_response(StatusCode::FORBIDDEN);
        }

        if let Some(cl) = req
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            if cl > route.max_body_size {
                break 'handle error_response(StatusCode::PAYLOAD_TOO_LARGE);
            }
        }

        ctx.io_state.set_body_read_timeout(route.body_read_timeout);

        match &route.action {
            RouteAction::Static { .. } => {
                // For non-GET/HEAD methods without a known length, read the
                // body in bounded form so an oversized chunked body gets 413
                // rather than 405 (HTTP-05, RT-07).
                if method != Method::GET && method != Method::HEAD {
                    let (parts, body) = req.into_parts();
                    let mut watched = WatchBody::new(body, ctx.io_state.clone());
                    if let Err(status) =
                        enforce_body_limit(&mut watched, route.max_body_size, &ctx.io_state).await
                    {
                        break 'handle error_response(status);
                    }
                    static_files::handle_static(&meta, &parts.headers, route, config).await
                } else {
                    static_files::handle_static(&meta, req.headers(), route, config).await
                }
            }
            RouteAction::Proxy { upstream } => {
                upstream_label = upstream.target.to_string();
                let (parts, body) = req.into_parts();
                let watched = WatchBody::new(body, ctx.io_state.clone());
                let req = Request::from_parts(parts, watched);
                ctx.shared.proxy.forward(&meta, req, route).await
            }
        }
    };

    let server: Option<&ServerConfig> =
        selected_server.map(|i| ctx.shared.config.servers[i].as_ref());
    let route: Option<&RouteConfig> = selected_route.as_deref();
    let mut resp = resp;
    if let Some(s) = server {
        s.headers.apply(resp.headers_mut());
    }
    if let Some(r) = route {
        r.headers.apply(resp.headers_mut());
    }
    apply_server_header(resp.headers_mut(), ctx.shared.config.http.server_header);
    if method == Method::HEAD {
        strip_body_for_head(&mut resp);
    }

    if ambiguous_framing {
        // Never reuse a connection whose message boundaries are in doubt.
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }

    ctx.io_state.response_ready();
    let failure_counted = resp.status().is_server_error();
    if failure_counted {
        ctx.shared.metrics.record_failed_request();
    }

    let info = AccessSeed {
        request_id,
        client_ip,
        host: access_host,
        method,
        path: access_path,
        upstream: upstream_label,
        started: start,
    };
    wrap_counting(resp, info, ctx)
}

async fn enforce_body_limit<B>(body: &mut B, max: u64, io_state: &IoState) -> Result<(), StatusCode>
where
    B: Body<Data = Bytes> + Unpin,
{
    let mut seen: u64 = 0;
    loop {
        match body.frame().await {
            None => return Ok(()),
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    seen = seen.saturating_add(data.len() as u64);
                    if seen > max {
                        return Err(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                }
            }
            Some(Err(_)) => {
                return Err(if io_state.read_timed_out() {
                    StatusCode::REQUEST_TIMEOUT
                } else {
                    StatusCode::BAD_REQUEST
                });
            }
        }
    }
}

fn wrap_counting(
    resp: Response<ResBody>,
    info: AccessSeed,
    ctx: Arc<ConnCtx>,
) -> Response<ResBody> {
    let failure_counted = resp.status().is_server_error();
    let status = resp.status();
    let (parts, body) = resp.into_parts();
    let counting = CountingBody {
        inner: body,
        info,
        state: ctx.io_state.clone(),
        metrics: ctx.shared.metrics.clone(),
        logger: ctx.shared.logger.clone(),
        bytes: 0,
        failure_counted,
        finished: false,
        status,
    };
    Response::from_parts(parts, box_body(counting))
}

fn choose_server(
    ctx: &ConnCtx,
    version: Version,
    host: Option<&str>,
    host_present: bool,
) -> Result<usize, StatusCode> {
    if host_present && host.is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let unknown = ctx.shared.config.http.unknown_host;
    let mut selected = match host {
        Some(h) => match ctx.find_server_by_name(h) {
            Some(i) => i,
            None => match unknown {
                UnknownHost::Default => ctx.default_server(),
                UnknownHost::Reject => return Err(StatusCode::MISDIRECTED_REQUEST),
            },
        },
        None => {
            if version == Version::HTTP_11 || version == Version::HTTP_2 {
                return Err(StatusCode::BAD_REQUEST);
            }
            ctx.tls_selected_server
                .unwrap_or_else(|| ctx.default_server())
        }
    };
    if let Some(tls_idx) = ctx.tls_selected_server {
        if tls_idx != selected {
            return Err(StatusCode::MISDIRECTED_REQUEST);
        }
        selected = tls_idx;
    }
    Ok(selected)
}

/// Extract the lowercased host name (without port) from a `Host` header.
pub(crate) fn parse_host_header(value: &str) -> Option<String> {
    let s = value.trim();
    if s.is_empty() || s.len() > 255 {
        return None;
    }
    if s.bytes()
        .any(|b| b <= b' ' || b == 0x7f || b == b'/' || b == b'\\' || b == b'?' || b == b'#')
    {
        return None;
    }
    let (host_part, port_part): (&str, Option<&str>) = if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let inside = &rest[..end];
        let after = &rest[end + 1..];
        if after.is_empty() {
            (inside, None)
        } else {
            (inside, Some(after.strip_prefix(':')?))
        }
    } else if let Some((h, p)) = s.rsplit_once(':') {
        if h.contains(':') {
            return None;
        }
        (h, Some(p))
    } else {
        (s, None)
    };
    if let Some(port) = port_part {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if host_part.is_empty() {
        return None;
    }
    if !host_part
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
    {
        return None;
    }
    Some(host_part.to_ascii_lowercase())
}

/// Build the authority of an HTTPS redirect from a host name without a port.
fn https_authority(host: &str, port: u16) -> String {
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if port == 443 {
        host
    } else {
        format!("{host}:{port}")
    }
}

/// Resolve the scheme the client used. `X-Forwarded-Proto` is honored only from
/// trusted proxies, and only when all of its values agree; otherwise the scheme
/// of this connection is used.
pub(crate) fn resolve_scheme(
    peer: IpAddr,
    headers: &HeaderMap,
    trusted: &[IpNet],
    connection: Scheme,
) -> Scheme {
    if !trusted.iter().any(|net| net.contains(&peer)) {
        return connection;
    }
    let mut resolved = None;
    for value in headers.get_all("x-forwarded-proto") {
        let Ok(text) = value.to_str() else {
            return connection;
        };
        for part in text.split(',').map(str::trim) {
            let scheme = if part.eq_ignore_ascii_case("https") {
                Scheme::Https
            } else if part.eq_ignore_ascii_case("http") {
                Scheme::Http
            } else {
                return connection;
            };
            if resolved.is_some_and(|seen| seen != scheme) {
                return connection;
            }
            resolved = Some(scheme);
        }
    }
    resolved.unwrap_or(connection)
}

/// Resolve the real client IP from trusted proxies only (Tech Design §5.1).
pub(crate) fn resolve_client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    if trusted.is_empty() || !trusted.iter().any(|net| net.contains(&peer)) {
        return peer;
    }
    let mut chain: Vec<IpAddr> = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        if let Ok(text) = value.to_str() {
            for part in text.split(',') {
                if let Ok(ip) = part.trim().parse::<IpAddr>() {
                    chain.push(ip);
                }
            }
        }
    }
    for ip in chain.iter().rev() {
        if !trusted.iter().any(|net| net.contains(ip)) {
            return *ip;
        }
    }
    chain.first().copied().unwrap_or(peer)
}

// ---------------------------------------------------------------------------
// Response body wrappers
// ---------------------------------------------------------------------------

/// One access-log entry.
pub(crate) struct AccessRecord<'a> {
    pub(crate) request_id: u64,
    pub(crate) client_ip: IpAddr,
    pub(crate) host: String,
    pub(crate) method: &'a str,
    pub(crate) path: String,
    pub(crate) status: StatusCode,
    pub(crate) bytes: u64,
    pub(crate) duration: Duration,
    pub(crate) upstream: String,
}

pub(crate) fn log_access(logger: &Logger, record: AccessRecord<'_>) {
    logger.access(vec![
        ("request_id", FieldValue::U64(record.request_id)),
        ("client_ip", FieldValue::from(record.client_ip.to_string())),
        ("host", FieldValue::from(record.host)),
        ("method", FieldValue::from(record.method)),
        ("path", FieldValue::from(record.path)),
        ("status", FieldValue::U64(record.status.as_u16() as u64)),
        ("bytes", FieldValue::U64(record.bytes)),
        ("duration_ms", FieldValue::F64(duration_ms(record.duration))),
        ("upstream", FieldValue::from(record.upstream)),
    ]);
}

/// Streams a response body while counting bytes and recording metrics/access
/// logs once the body finishes (or the stream is dropped).
struct CountingBody {
    inner: ResBody,
    info: AccessSeed,
    state: Arc<IoState>,
    metrics: Arc<Metrics>,
    logger: Arc<Logger>,
    bytes: u64,
    failure_counted: bool,
    finished: bool,
    status: StatusCode,
}

impl CountingBody {
    fn finish(&mut self, count_response: bool) {
        if self.finished {
            return;
        }
        self.finished = true;
        if count_response {
            self.metrics.record_response_sent();
        }
        // Building the record allocates several strings, so skip it entirely
        // when access logging is disabled.
        if self.logger.access_log_enabled() {
            log_access(
                &self.logger,
                AccessRecord {
                    request_id: self.info.request_id,
                    client_ip: self.info.client_ip,
                    host: self.info.host.clone(),
                    method: self.info.method.as_str(),
                    path: self.info.path.clone(),
                    status: self.status,
                    bytes: self.bytes,
                    duration: self.info.started.elapsed(),
                    upstream: self.info.upstream.clone(),
                },
            );
        }
        self.state.response_done();
    }
}

impl Drop for CountingBody {
    fn drop(&mut self) {
        if !self.finished {
            // Hyper sometimes drops a body without polling it to completion
            // (e.g. HEAD/304). Treat that as a completed response.
            self.finish(true);
        }
    }
}

impl Body for CountingBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.finished {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    self.bytes = self.bytes.saturating_add(data.len() as u64);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => {
                if !self.failure_counted {
                    self.failure_counted = true;
                    self.metrics.record_failed_request();
                }
                self.finish(false);
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                self.finish(true);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.finished || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

struct AdminCtx {
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    logger: Arc<Logger>,
    shutdown: watch::Receiver<bool>,
    io_timeouts: crate::model::Timeouts,
}

async fn admin_accept_loop(
    listener: TcpListener,
    ctx: AdminCtx,
    mut stop: watch::Receiver<bool>,
    shutdown_timeout: Duration,
) {
    let mut conns: JoinSet<()> = JoinSet::new();
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            Some(joined) = conns.join_next(), if !conns.is_empty() => {
                log_join_result(joined, &ctx.logger);
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nodelay(true);
                        let io_state = IoState::new(&ctx.io_timeouts, ctx.config.limits.max_header_bytes);
                        let admin_ctx = AdminConnCtx {
                            admin: AdminCtx {
                                config: ctx.config.clone(),
                                metrics: ctx.metrics.clone(),
                                logger: ctx.logger.clone(),
                                shutdown: ctx.shutdown.clone(),
                                io_timeouts: ctx.io_timeouts,
                            },
                            io_state,
                        };
                        conns.spawn(async move {
                            serve_admin_connection(stream, admin_ctx).await;
                        });
                    }
                    Err(e) => {
                        ctx.logger.log(
                            LogLevel::Debug,
                            "admin.accept.error",
                            vec![("error", FieldValue::from(e.to_string()))],
                        );
                    }
                }
            }
        }
    }
    let deadline = tokio::time::Instant::now() + shutdown_timeout.min(Duration::from_secs(2));
    while !conns.is_empty() {
        match tokio::time::timeout_at(deadline, conns.join_next()).await {
            Ok(Some(joined)) => log_join_result(joined, &ctx.logger),
            Ok(None) => break,
            Err(_) => {
                conns.abort_all();
                break;
            }
        }
    }
    while let Some(joined) = conns.join_next().await {
        log_join_result(joined, &ctx.logger);
    }
}

struct AdminConnCtx {
    admin: AdminCtx,
    io_state: Arc<IoState>,
}

async fn serve_admin_connection(stream: tokio::net::TcpStream, ctx: AdminConnCtx) {
    let io = TokioIo::new(TimeoutIo::new(stream, ctx.io_state.clone()));
    let admin = Arc::new(ctx.admin);
    let state = ctx.io_state.clone();
    let loop_state = state.clone();
    let service_ctx = admin.clone();
    let service_state = state.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        let admin = service_ctx.clone();
        let state = service_state.clone();
        async move {
            state.request_started();
            let resp = if state.has_ambiguous_framing() {
                let mut resp = error_response(StatusCode::BAD_REQUEST);
                resp.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                resp
            } else {
                handle_admin_request(req, &admin, &state)
            };
            state.response_ready();
            Ok::<_, Infallible>(wrap_done(resp, state))
        }
    });

    let mut builder = http1::Builder::new();
    builder
        .max_headers(admin.config.limits.max_headers)
        .max_header_size(admin.config.limits.max_header_bytes)
        .header_read_timeout(None::<Duration>)
        .keep_alive(true)
        .timer(TokioTimer::new());
    let buf_size = (admin.config.limits.max_header_bytes + 8192).max(64 * 1024);
    if buf_size >= 8192 {
        builder.max_buf_size(buf_size);
    }
    let conn = builder.serve_connection(io, service);
    tokio::pin!(conn);
    let idle_timeout = admin.config.timeouts.keep_alive_idle;
    let mut idle_sleep = std::pin::pin!(tokio::time::sleep(idle_timeout));
    loop {
        tokio::select! {
            res = conn.as_mut() => {
                if let Err(e) = res {
                    if !e.is_canceled() {
                        admin.logger.log(
                            LogLevel::Debug,
                            "admin.connection.error",
                            vec![("error", FieldValue::from(e.to_string()))],
                        );
                    }
                }
                break;
            }
            _ = loop_state.notified() => {
                idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }
            _ = idle_sleep.as_mut() => {
                if loop_state.is_idle() {
                    break;
                }
                idle_sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }
        }
    }
}

fn handle_admin_request(
    req: Request<Incoming>,
    ctx: &AdminCtx,
    _state: &IoState,
) -> Response<ResBody> {
    let shutting_down = *ctx.shutdown.borrow();
    let mut resp = if req.method() != Method::GET {
        let mut r = error_response(StatusCode::METHOD_NOT_ALLOWED);
        r.headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET"));
        r
    } else {
        match req.uri().path() {
            "/__internal/health" => {
                let status = if shutting_down {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::OK
                };
                let snap = ctx.metrics.snapshot();
                json_response(
                    status,
                    &serde_json::json!({
                        "status": if shutting_down { "shutting_down" } else { "running" },
                        "version": VERSION,
                        "uptime_seconds": ctx.metrics.uptime_seconds(),
                        "requests_received": snap.requests_received,
                        "responses_sent": snap.responses_sent,
                        "active_connections": snap.active_connections,
                        "accepted_connections": snap.accepted_connections,
                        "failed_requests": snap.failed_requests,
                    }),
                )
            }
            "/__internal/stats" => {
                let snap = ctx.metrics.snapshot();
                json_response(
                    StatusCode::OK,
                    &serde_json::json!({
                        "requests_received": snap.requests_received,
                        "responses_sent": snap.responses_sent,
                        "active_connections": snap.active_connections,
                        "accepted_connections": snap.accepted_connections,
                        "failed_requests": snap.failed_requests,
                    }),
                )
            }
            _ => error_response(StatusCode::NOT_FOUND),
        }
    };
    apply_server_header(resp.headers_mut(), ctx.config.http.server_header);
    resp
}

fn wrap_done(resp: Response<ResBody>, state: Arc<IoState>) -> Response<ResBody> {
    let (parts, body) = resp.into_parts();
    Response::from_parts(
        parts,
        box_body(DoneBody {
            inner: body,
            state,
            done: false,
        }),
    )
}

/// Signals `response_done` when an admin body finishes or is dropped.
struct DoneBody {
    inner: ResBody,
    state: Arc<IoState>,
    done: bool,
}

impl DoneBody {
    fn complete(&mut self) {
        if !self.done {
            self.done = true;
            self.state.response_done();
        }
    }
}

impl Drop for DoneBody {
    fn drop(&mut self) {
        self.complete();
    }
}

impl Body for DoneBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(None) => {
                self.complete();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(e))) => {
                self.complete();
                Poll::Ready(Some(Err(e)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Convenience helper used by tests and tools: start with a logger built from
/// the configuration.
pub async fn start_with_config(config: Arc<Config>) -> Result<RunningServer, StartError> {
    let logger = Logger::new(&config.logging);
    start(config, logger).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_header_parsing() {
        assert_eq!(
            parse_host_header("Example.COM").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            parse_host_header("example.com:8080").as_deref(),
            Some("example.com")
        );
        assert_eq!(parse_host_header("[::1]:8080").as_deref(), Some("::1"));
        assert_eq!(parse_host_header("[::1]").as_deref(), Some("::1"));
        assert_eq!(parse_host_header("example.com:abc"), None);
        assert_eq!(parse_host_header("exa mple.com"), None);
        assert_eq!(parse_host_header("example.com/path"), None);
        assert_eq!(parse_host_header(""), None);
        assert_eq!(parse_host_header("::1"), None);
    }

    #[test]
    fn client_ip_trusted_proxy_resolution() {
        let trusted: Vec<IpNet> = vec!["10.0.0.0/8".parse().unwrap()];
        let hdr = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", HeaderValue::from_str(v).unwrap());
            h
        };
        let peer: IpAddr = "10.1.2.3".parse().unwrap();
        assert_eq!(
            resolve_client_ip(peer, &hdr("203.0.113.9"), &trusted),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        // Spoofed left-most value is ignored when a trusted hop appended the real one.
        assert_eq!(
            resolve_client_ip(peer, &hdr("1.1.1.1, 203.0.113.9, 10.0.0.5"), &trusted),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        // Untrusted peers cannot influence the client IP at all.
        let public_peer: IpAddr = "198.51.100.7".parse().unwrap();
        assert_eq!(
            resolve_client_ip(public_peer, &hdr("203.0.113.9"), &trusted),
            public_peer
        );
    }
}
