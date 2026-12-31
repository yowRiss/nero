//! Runtime core: listeners, connection management, request dispatch, admin
//! endpoints, metrics, logging, and graceful shutdown.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{ALLOW, CONNECTION, CONTENT_LENGTH, HOST, LOCATION, RANGE};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Version};
use http_body::Body;
use http_body_util::BodyExt;
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use ipnet::IpNet;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::compress::{compress_response, AcceptEncoding, FullHeaders};
use crate::http_util::{
    apply_server_header, body_empty, box_body, error_response, json_response, normalize_path,
    rate_limited_response, strip_body_for_head, BoxError, ResBody,
};
use crate::logger::{AccessRecord, FieldValue, Logger};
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
    listeners: Vec<DataListener>,
    data_addrs: Vec<SocketAddr>,
    admin: Option<AdminListener>,
    shutdown_tx: watch::Sender<bool>,
    metrics: Arc<Metrics>,
    logger: Arc<Logger>,
    /// Also keeps the worker runtimes alive until every connection has ended.
    live: Arc<Live>,
}

struct DataListener {
    /// As configured, so port 0 stays 0.
    address: SocketAddr,
    local_addr: SocketAddr,
    /// Ends this listener and lets its connections finish.
    stop: watch::Sender<bool>,
}

struct AdminListener {
    address: SocketAddr,
    local_addr: SocketAddr,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RunningServer {
    /// Actual addresses bound for data listeners (resolves port 0).
    pub fn data_addrs(&self) -> &[SocketAddr] {
        &self.data_addrs
    }

    /// Actual address bound for the admin listener, if enabled.
    pub fn admin_addr(&self) -> Option<SocketAddr> {
        self.admin.as_ref().map(|admin| admin.local_addr)
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }

    pub fn logger(&self) -> Arc<Logger> {
        self.logger.clone()
    }

    /// Switch to `config` without closing connections (CFG-06). Requests that
    /// are being served finish with the old configuration and the next request
    /// of every connection uses the new one. On an error nothing has changed.
    pub fn reload(&mut self, config: Arc<Config>) -> Result<(), StartError> {
        let old = self.live.latest();
        let config = keep_rate_limiters(config, &old.config);
        let next = Shared::build(
            config,
            old.generation + 1,
            self.metrics.clone(),
            self.logger.clone(),
        )?;
        let config = next.config.clone();
        let is_new = |address: &SocketAddr| {
            let known = |listener: &DataListener| listener.address == *address;
            !self.listeners.iter().any(known)
        };
        let mut added = Vec::new();
        for (address, _) in group_listeners(&config) {
            if is_new(&address) {
                added.push((address, bind("data", address)?));
            }
        }
        let admin_address = config.admin.enabled.then_some(config.admin.listen);
        let admin_changed = admin_address != self.admin.as_ref().map(|admin| admin.address);
        let new_admin = match admin_address {
            Some(address) if admin_changed => Some((address, bind("admin", address)?)),
            _ => None,
        };

        // Nothing below can fail.
        self.logger.configure(&config.logging);
        self.live.replace(next);
        let (kept, removed) = std::mem::take(&mut self.listeners)
            .into_iter()
            .partition(|listener| old_address_is_used(&config, listener.address));
        self.listeners = kept;
        for listener in removed {
            self.log_address("listener.stopping", listener.local_addr);
            let _ = listener.stop.send(true);
        }
        for (address, listener) in added {
            self.spawn_data_listener(address, listener);
        }
        self.data_addrs = self.listeners.iter().map(|l| l.local_addr).collect();
        if admin_changed {
            if let Some(admin) = self.admin.take() {
                self.log_address("listener.stopping", admin.local_addr);
                let _ = admin.stop.send(true);
            }
            if let Some((address, listener)) = new_admin {
                self.spawn_admin_listener(address, listener);
            }
        }
        // Forget listeners that ended after an earlier reload.
        while self.data_tasks.try_join_next().is_some() {}

        if config.runtime.worker_threads != old.config.runtime.worker_threads {
            self.logger.log(
                LogLevel::Warn,
                "config.restart_required",
                vec![("option", FieldValue::from("runtime.worker_threads"))],
            );
        }
        Ok(())
    }

    fn log_address(&self, event: &str, address: SocketAddr) {
        let fields = vec![("address", FieldValue::from(address.to_string()))];
        self.logger.log(LogLevel::Info, event, fields);
    }

    fn spawn_data_listener(&mut self, address: SocketAddr, bound: Bound) {
        let (stop, stopped) = watch::channel(false);
        let live = self.live.clone();
        let tls = live.latest().listeners[&address].tls.is_some();
        self.data_tasks
            .spawn(data_accept_loop(bound.listener, address, live, stopped));
        self.listeners.push(DataListener {
            address,
            local_addr: bound.local_addr,
            stop,
        });
        self.logger.log(
            LogLevel::Info,
            "listener.started",
            vec![
                ("address", FieldValue::from(bound.local_addr.to_string())),
                ("tls", FieldValue::from(tls)),
            ],
        );
    }

    fn spawn_admin_listener(&mut self, address: SocketAddr, bound: Bound) {
        let (stop, stopped) = watch::channel(false);
        let shutdown = self.shutdown_tx.subscribe();
        let live = self.live.clone();
        let task = tokio::spawn(admin_accept_loop(bound.listener, live, shutdown, stopped));
        self.admin = Some(AdminListener {
            address,
            local_addr: bound.local_addr,
            stop,
            task,
        });
        self.log_address("admin.started", bound.local_addr);
    }

    /// Stop accepting connections, finish in-flight requests within the
    /// configured shutdown timeout, then stop the admin listener.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        for listener in &self.listeners {
            let _ = listener.stop.send(true);
        }
        let shutdown_timeout = self.live.latest().config.runtime.shutdown_timeout;
        let wait = shutdown_timeout + Duration::from_secs(1);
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
        if let Some(mut admin) = self.admin.take() {
            let _ = admin.stop.send(true);
            if tokio::time::timeout(Duration::from_secs(2), &mut admin.task)
                .await
                .is_err()
            {
                admin.task.abort();
                let _ = admin.task.await;
            }
        }
        self.logger.log(LogLevel::Info, "server.stopped", vec![]);
        self.logger.shutdown();
    }
}

fn old_address_is_used(config: &Config, address: SocketAddr) -> bool {
    let mut servers = config.servers.iter();
    servers.any(|server| server.listen.contains(&address))
}

/// Routes that keep their rate limit also keep their clients' buckets, so a
/// reload does not hand out new bursts.
fn keep_rate_limiters(mut config: Arc<Config>, old: &Config) -> Arc<Config> {
    for server in &mut Arc::make_mut(&mut config).servers {
        let same = |other: &&Arc<ServerConfig>| {
            other.listen == server.listen && other.server_names == server.server_names
        };
        let Some(old_server) = old.servers.iter().find(same) else {
            continue;
        };
        for route in &mut Arc::make_mut(server).routes {
            let kept = old_server.routes.iter().find_map(|old_route| {
                let (new, old) = (route.rate_limit.as_ref()?, old_route.rate_limit.as_ref()?);
                let same = old_route.path_prefix == route.path_prefix && old.limit() == new.limit();
                same.then(|| old.clone())
            });
            if kept.is_some() {
                Arc::make_mut(route).rate_limit = kept;
            }
        }
    }
    config
}

/// One configuration and everything built from it. Immutable: a reload makes a
/// new one.
pub(crate) struct Shared {
    pub(crate) config: Arc<Config>,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) logger: Arc<Logger>,
    pub(crate) proxy: Arc<ProxySet>,
    /// Increases with every reload.
    pub(crate) generation: u64,
    listeners: HashMap<SocketAddr, Arc<ListenerInfo>>,
    superseded: AtomicBool,
}

impl Shared {
    fn build(
        config: Arc<Config>,
        generation: u64,
        metrics: Arc<Metrics>,
        logger: Arc<Logger>,
    ) -> Result<Arc<Self>, StartError> {
        let mut listeners = HashMap::new();
        for (address, servers) in group_listeners(&config) {
            let tls = if config.servers[servers[0]].tls.is_some() {
                let built = build_listener_tls(&config, &servers).map_err(|e| {
                    StartError(format!(
                        "cannot configure TLS on listener {address}: {} (fix: {})",
                        e.problem, e.fix
                    ))
                })?;
                Some(Arc::new(built))
            } else {
                None
            };
            listeners.insert(address, Arc::new(ListenerInfo { servers, tls }));
        }
        Ok(Arc::new(Shared {
            proxy: Arc::new(ProxySet::new(&config)),
            config,
            metrics,
            logger,
            generation,
            listeners,
            superseded: AtomicBool::new(false),
        }))
    }

    /// True once a newer configuration is in use.
    pub(crate) fn is_superseded(&self) -> bool {
        self.superseded.load(Ordering::Relaxed)
    }
}

/// The parts of a server process that outlive a configuration.
struct Live {
    latest: Mutex<Arc<Shared>>,
    workers: WorkerPool,
    /// Open client connections, bounded by `limits.max_connections`.
    connections: AtomicUsize,
}

impl Live {
    fn latest(&self) -> Arc<Shared> {
        let latest = self.latest.lock();
        latest.unwrap_or_else(|err| err.into_inner()).clone()
    }

    fn replace(&self, next: Arc<Shared>) {
        let mut latest = self.latest.lock().unwrap_or_else(|err| err.into_inner());
        let old = std::mem::replace(&mut *latest, next);
        // Whoever sees this flag must find the new configuration.
        old.superseded.store(true, Ordering::Relaxed);
    }
}

/// Permission to have one more client connection open.
struct ConnectionPermit(Arc<Live>);

impl ConnectionPermit {
    fn acquire(live: &Arc<Live>, max: usize) -> Option<Self> {
        // Dropping the permit undoes the increment when the limit is reached.
        let open = live.connections.fetch_add(1, Ordering::Relaxed);
        let permit = ConnectionPermit(live.clone());
        (open < max).then_some(permit)
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The server blocks served on one listen address.
pub(crate) struct ListenerInfo {
    pub(crate) servers: Vec<usize>,
    tls: Option<Arc<ListenerTlsConfig>>,
}

/// The facts about a client connection that no configuration changes.
struct Client {
    live: Arc<Live>,
    /// The listen address as configured.
    address: SocketAddr,
    peer_ip: IpAddr,
    scheme: Scheme,
    sni: Option<String>,
}

/// The configuration a connection currently uses.
#[derive(Clone)]
pub(crate) struct Binding {
    pub(crate) shared: Arc<Shared>,
    pub(crate) listener: Arc<ListenerInfo>,
    /// The server block selected by SNI, which `Host` must agree with.
    pub(crate) tls_server: Option<usize>,
    /// The newest configuration cannot serve this connection, so it closes
    /// after one more request.
    pub(crate) last: bool,
}

impl Client {
    /// The newest configuration, unless this connection does not fit it: the
    /// address is gone, it switched between HTTP and HTTPS, or the host name of
    /// the TLS handshake is no longer served.
    fn newest_binding(&self) -> Option<Binding> {
        let shared = self.live.latest();
        let listener = shared.listeners.get(&self.address)?.clone();
        let tls_server = match (self.scheme, &listener.tls) {
            (Scheme::Http, None) => None,
            (Scheme::Https, Some(tls)) => match &self.sni {
                Some(name) => Some(tls.select_server(Some(name))?),
                // Without SNI, selection stays Host-based.
                None => None,
            },
            _ => return None,
        };
        Some(Binding {
            shared,
            listener,
            tls_server,
            last: false,
        })
    }

    fn rebind(&self, current: &Binding) -> Binding {
        self.newest_binding().unwrap_or_else(|| Binding {
            last: true,
            ..current.clone()
        })
    }
}

/// Per-connection context shared by every request on that connection.
struct ConnCtx {
    shared: Arc<Shared>,
    listener: Arc<ListenerInfo>,
    io_state: Arc<IoState>,
    peer_ip: IpAddr,
    scheme: Scheme,
    tls_selected_server: Option<usize>,
    last: bool,
}

impl ConnCtx {
    fn new(client: &Client, binding: Binding, io_state: Arc<IoState>) -> Arc<Self> {
        Arc::new(ConnCtx {
            shared: binding.shared,
            listener: binding.listener,
            io_state,
            peer_ip: client.peer_ip,
            scheme: client.scheme,
            tls_selected_server: binding.tls_server,
            last: binding.last,
        })
    }

    fn binding(&self) -> Binding {
        Binding {
            shared: self.shared.clone(),
            listener: self.listener.clone(),
            tls_server: self.tls_selected_server,
            last: self.last,
        }
    }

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
    upstream: Option<SocketAddr>,
    started: Instant,
}

/// Start NERO: bind all listeners, build TLS contexts, and spawn accept loops.
pub async fn start(config: Arc<Config>, logger: Arc<Logger>) -> Result<RunningServer, StartError> {
    let metrics = Metrics::new();
    let worker_threads = config.runtime.worker_threads.resolve();
    let workers = WorkerPool::start(worker_threads)
        .map_err(|e| StartError(format!("cannot start worker threads: {e}")))?;
    let shared = Shared::build(config.clone(), 0, metrics.clone(), logger.clone())?;

    // Bind every listener before spawning anything so a partial failure leaves
    // no background tasks behind.
    let mut bound = Vec::new();
    for (address, _) in group_listeners(&config) {
        bound.push((address, bind("data", address)?));
    }
    let admin = match config.admin.enabled {
        true => Some((config.admin.listen, bind("admin", config.admin.listen)?)),
        false => None,
    };

    let mut server = RunningServer {
        data_tasks: JoinSet::new(),
        listeners: Vec::new(),
        data_addrs: Vec::new(),
        admin: None,
        shutdown_tx: watch::Sender::new(false),
        metrics,
        logger,
        live: Arc::new(Live {
            latest: Mutex::new(shared),
            workers,
            connections: AtomicUsize::new(0),
        }),
    };
    for (address, listener) in bound {
        server.spawn_data_listener(address, listener);
    }
    server.data_addrs = server.listeners.iter().map(|l| l.local_addr).collect();
    if let Some((address, listener)) = admin {
        server.spawn_admin_listener(address, listener);
    }
    server.logger.log(
        LogLevel::Info,
        "server.started",
        vec![
            ("version", FieldValue::from(VERSION)),
            ("worker_threads", FieldValue::from(worker_threads)),
            ("listeners", FieldValue::from(server.data_addrs.len())),
        ],
    );
    Ok(server)
}

struct Bound {
    listener: TcpListener,
    local_addr: SocketAddr,
}

fn bind(kind: &str, address: SocketAddr) -> Result<Bound, StartError> {
    let bind = || {
        let listener = TcpListener::from_std(bind_listener(address)?)?;
        let local_addr = listener.local_addr()?;
        Ok(Bound {
            listener,
            local_addr,
        })
    };
    bind().map_err(|e: io::Error| StartError(format!("cannot bind {kind} listener {address}: {e}")))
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
    address: SocketAddr,
    live: Arc<Live>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut conns: JoinSet<()> = JoinSet::new();
    let logger = live.latest().logger.clone();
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
                log_join_result(joined, &logger);
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        let shared = live.latest();
                        let guard = ConnectionGuard::new(shared.metrics.clone());
                        match ConnectionPermit::acquire(&live, shared.config.limits.max_connections.max(1)) {
                            Some(permit) => {
                                let live_conn = live.clone();
                                let shutdown_conn = shutdown.clone();
                                // Move the socket to its worker's runtime.
                                let stream = match stream.into_std() {
                                    Ok(stream) => stream,
                                    Err(_) => continue,
                                };
                                let worker = live.workers.next();
                                conns.spawn_on(async move {
                                    let Ok(stream) = tokio::net::TcpStream::from_std(stream) else {
                                        return;
                                    };
                                    serve_accepted(stream, peer, address, live_conn, shutdown_conn, guard, permit).await;
                                }, worker);
                            }
                            None => {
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
                                logger.log(
                                    LogLevel::Error,
                                    "accept.fd_exhausted",
                                    vec![("error", FieldValue::from(e.to_string()))],
                                );
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            _ => {
                                logger.log(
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
    let shutdown_timeout = live.latest().config.runtime.shutdown_timeout;
    let deadline = tokio::time::Instant::now() + shutdown_timeout;
    while !conns.is_empty() {
        match tokio::time::timeout_at(deadline, conns.join_next()).await {
            Ok(Some(joined)) => log_join_result(joined, &logger),
            Ok(None) => break,
            Err(_) => {
                conns.abort_all();
                break;
            }
        }
    }
    while let Some(joined) = conns.join_next().await {
        log_join_result(joined, &logger);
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
    address: SocketAddr,
    live: Arc<Live>,
    shutdown: watch::Receiver<bool>,
    guard: ConnectionGuard,
    permit: ConnectionPermit,
) {
    let _guard = guard;
    let _permit = permit;
    let shared = live.latest();
    // The address may have been removed since the connection was accepted.
    let Some(listener) = shared.listeners.get(&address).cloned() else {
        return;
    };
    let mut client = Client {
        live,
        address,
        peer_ip: peer.ip(),
        scheme: Scheme::Http,
        sni: None,
    };
    let mut binding = Binding {
        shared,
        listener,
        tls_server: None,
        last: false,
    };
    let Some(tls_cfg) = binding.listener.tls.clone() else {
        return serve_requests(stream, client, binding, shutdown).await;
    };

    let shared = binding.shared.clone();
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
        Ok::<_, io::Error>((tls_stream, sni, config_server))
    };
    let handshake_timeout = shared.config.timeouts.tls_handshake;
    match tokio::time::timeout(handshake_timeout, handshake).await {
        Ok(Ok((tls_stream, sni, config_server))) => {
            // If the client sent no SNI, selection stays Host-based.
            binding.tls_server = sni.is_some().then_some(config_server);
            client.scheme = Scheme::Https;
            client.sni = sni;
            serve_requests(tls_stream, client, binding, shutdown).await;
        }
        Ok(Err(e)) => {
            shared.logger.log(
                LogLevel::Debug,
                "tls.handshake_failed",
                vec![
                    ("peer", FieldValue::from(client.peer_ip.to_string())),
                    ("error", FieldValue::from(e.to_string())),
                ],
            );
        }
        Err(_) => {
            shared.logger.log(
                LogLevel::Debug,
                "tls.handshake_timeout",
                vec![("peer", FieldValue::from(client.peer_ip.to_string()))],
            );
        }
    }
}

/// Serve a connection on the fast path for as long as it can, then on the
/// general path.
#[cfg(target_os = "linux")]
async fn serve_requests<S>(
    mut stream: S,
    client: Client,
    mut binding: Binding,
    shutdown: watch::Receiver<bool>,
) where
    S: crate::fast::Transport + Send + 'static,
{
    use crate::fast::{serve, Exit, Rewind};
    let (peer_ip, scheme) = (client.peer_ip, client.scheme);
    let mut read = Bytes::new();
    loop {
        match serve(stream, read, peer_ip, scheme, &binding, shutdown.clone()).await {
            Exit::Closed => return,
            Exit::HandOff(stream, read) => {
                let stream = Rewind::new(read, stream);
                return serve_connection(stream, client, binding, shutdown).await;
            }
            Exit::Superseded(same_stream, unserved) => {
                (stream, read) = (same_stream, unserved);
                binding = client.rebind(&binding);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn serve_requests<S>(
    stream: S,
    client: Client,
    binding: Binding,
    shutdown: watch::Receiver<bool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    serve_connection(stream, client, binding, shutdown).await;
}

async fn serve_connection<S>(
    stream: S,
    client: Client,
    binding: Binding,
    shutdown: watch::Receiver<bool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // Limits and timeouts of the connection itself stay as they are now, even
    // if the configuration is reloaded.
    let shared = binding.shared.clone();
    let peer_ip = client.peer_ip;
    let io_state = IoState::new(
        &shared.config.timeouts,
        shared.config.limits.max_header_bytes,
    );
    let io = TokioIo::new(TimeoutIo::new(stream, io_state.clone()));
    let latest_ctx = Mutex::new(ConnCtx::new(&client, binding, io_state.clone()));
    let service_ctx = move || {
        let mut ctx = latest_ctx.lock().unwrap_or_else(|err| err.into_inner());
        if ctx.shared.is_superseded() && !ctx.last {
            let binding = client.rebind(&ctx.binding());
            *ctx = ConnCtx::new(&client, binding, ctx.io_state.clone());
        }
        ctx.clone()
    };
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx = service_ctx();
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
    let mut upstream_target = None;
    // Requests that carry both Content-Length and Transfer-Encoding are
    // rejected (HTTP-08). Hyper strips one of the two headers, so the IO layer
    // inspects the raw bytes.
    let ambiguous_framing = ctx.io_state.has_ambiguous_framing();
    let compression = ctx.shared.config.compression.as_ref();
    let accepts_gzip = compression.is_some()
        && version == Version::HTTP_11
        && !req.headers().contains_key(RANGE)
        && AcceptEncoding::of(req.headers()).gzip();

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

        let mut meta = RequestMeta {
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

        if let Some(limiter) = &route.rate_limit {
            if let Err(retry_after) = limiter.check(client_ip, start) {
                break 'handle rate_limited_response(retry_after);
            }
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
                if accepts_gzip && method == Method::HEAD {
                    // The compressed length is only known from the content.
                    meta.method = Method::GET;
                }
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
                upstream_target = Some(upstream.target);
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
        if let Some(FullHeaders(full)) = resp.extensions_mut().get_mut() {
            if let Some(s) = server {
                s.headers.apply(full);
            }
            r.headers.apply(full);
        }
        if let Some(compression) = compression {
            let is_static = matches!(r.action, RouteAction::Static { .. });
            resp = compress_response(compression, accepts_gzip, is_static, resp).await;
        }
    }
    apply_server_header(resp.headers_mut(), ctx.shared.config.http.server_header);
    if method == Method::HEAD {
        strip_body_for_head(&mut resp);
    }

    if ambiguous_framing || ctx.last {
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
        upstream: upstream_target,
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
        self.logger.access(&AccessRecord {
            request_id: self.info.request_id,
            client_ip: self.info.client_ip,
            host: &self.info.host,
            method: self.info.method.as_str(),
            path: &self.info.path,
            status: self.status.as_u16(),
            bytes: self.bytes,
            duration: self.info.started.elapsed(),
            upstream: self.info.upstream,
        });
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
}

async fn admin_accept_loop(
    listener: TcpListener,
    live: Arc<Live>,
    shutdown: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
) {
    let mut conns: JoinSet<()> = JoinSet::new();
    let logger = live.latest().logger.clone();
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
                log_join_result(joined, &logger);
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nodelay(true);
                        let shared = live.latest();
                        let config = shared.config.clone();
                        let io_state = IoState::new(&config.timeouts, config.limits.max_header_bytes);
                        let admin_ctx = AdminConnCtx {
                            admin: AdminCtx {
                                config,
                                metrics: shared.metrics.clone(),
                                logger: logger.clone(),
                                shutdown: shutdown.clone(),
                            },
                            io_state,
                        };
                        conns.spawn(async move {
                            serve_admin_connection(stream, admin_ctx).await;
                        });
                    }
                    Err(e) => {
                        logger.log(
                            LogLevel::Debug,
                            "admin.accept.error",
                            vec![("error", FieldValue::from(e.to_string()))],
                        );
                    }
                }
            }
        }
    }
    let shutdown_timeout = live.latest().config.runtime.shutdown_timeout;
    let deadline = tokio::time::Instant::now() + shutdown_timeout.min(Duration::from_secs(2));
    while !conns.is_empty() {
        match tokio::time::timeout_at(deadline, conns.join_next()).await {
            Ok(Some(joined)) => log_join_result(joined, &logger),
            Ok(None) => break,
            Err(_) => {
                conns.abort_all();
                break;
            }
        }
    }
    while let Some(joined) = conns.join_next().await {
        log_join_result(joined, &logger);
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
