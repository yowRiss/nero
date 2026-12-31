# NERO architecture (0.1.0)

This is a contributor-oriented map of the implementation. The [Technical Design](../NERO_Technical_Design.md) remains the design document; this page describes how the current single-crate code is organized and where a request goes.

## Crate layout

NERO is one library crate (`nero`) with thin binaries:

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | Calls `cli::main_entry()`; the `nero` binary. |
| `src/cli.rs` | `run`, `check`, `version` subcommands, logger setup, Tokio runtime, `SIGTERM`/`SIGINT` wait, exit codes. |
| `src/config.rs` | Raw TOML shapes (unknown keys denied), P1 rejection, defaults, semantic validation, path resolution/canonicalization, TLS file validation, warnings. Produces a `Config`. |
| `src/model.rs` | Immutable runtime snapshot types (`Config`, `ServerConfig`, `RouteConfig`, `UpstreamConfig`, `Limits`, `Timeouts`, ...), routing prefix matching, request metadata. |
| `src/server.rs` | Listener grouping and binding, accept loops, connection semaphore, TLS handshake, HTTP/1 server integration, request dispatch, access rules, header application, metrics/access-log wrappers, admin endpoints, graceful shutdown. |
| `src/worker.rs` | Worker pool: one single-threaded Tokio runtime per worker thread, round-robin assignment. |
| `src/fast.rs` | Linux fast path: own HTTP/1.1 loop for static `GET`/`HEAD` and proxied requests on plain and TLS connections, `sendfile`, hand-over to hyper. |
| `src/compress.rs` | Gzip: negotiation and headers for both paths, reused compressors, streaming body for the general path. |
| `src/limit.rs` | Token buckets per client and route, in a table of fixed size shared by all workers. |
| `src/fast_proxy.rs` | Linux fast path for proxy routes: per-worker upstream pool, request upload, response framing, body relay. |
| `src/file_cache.rs` | Linux per-worker cache of open files and prebuilt response heads. |
| `src/http_util.rs` | Shared helpers: error/JSON responses, path normalization and percent-decoding, MIME table, host-header checks, CIDR rules, blocked/hop-by-hop header helpers, ETag/conditional/range parsing. |
| `src/static.rs` | Static route handler: path resolution beneath the root, indexes, directory redirects, SPA fallback, validators, single range, streaming file body. |
| `src/proxy.rs` | Reverse proxy: per-upstream pooled HTTP/1.1 clients, request/response header rewriting, bounded body wrapper, retries, timeout/error mapping. |
| `src/tls.rs` | Certificate chain/key loading and validation, rustls server configs per server block, SNI selection, listener TLS config. |
| `src/timeout_io.rs` | `TimeoutIo` wrapper implementing header-read/body-read/write/idle deadlines, `408` writing. |
| `src/framing.rs` | Message-boundary scanner that finds ambiguous framing in the raw bytes, including pipelined requests. |
| `src/metrics.rs` | Atomic counters, connection guard, request IDs, uptime. |
| `src/logger.rs` | JSON/text formatting, bounded log queue, writer thread, access-log gating. |
| `src/bin/nero-bench.rs` | Standalone keep-alive HTTP/1.1 load generator used by `bench/run.sh`; not part of the server. |
| `tests/` | Integration tests (CLI, HTTP behavior, observability, proxy, static routes, TLS) with helpers and TLS fixtures. |
| `bench/` | `run.sh`, `soak.sh`, results, and comparison configs. |
| `deploy/` | systemd unit and Dockerfile. |

The module boundaries are close to the Technical Design's logical modules (core, http, static, proxy, tls, config, monitoring, cli), but 0.1.0 keeps them as modules in one crate. Rate limiting is `src/limit.rs`.

## Startup

```text
cli::main_entry
  └─ load_config(path)                     config.rs: TOML → validated Config (+ warnings)
       └─ build_* validation, root canonicalization, validate_tls
  └─ Logger::new(logging)                  bounded queue + writer thread (stdout)
  └─ Tokio runtime with one thread          accept loops, admin listener, signals
  └─ server::start(config, logger)
       ├─ WorkerPool::start(N)             worker_threads: auto | N
       ├─ ProxySet::new(config)            one pooled HTTP/1.1 client per upstream
       ├─ Metrics::new(), Semaphore(max_connections), shutdown watch channel
       ├─ group_listeners(config)          group servers by listen address, config order
       ├─ bind every data listener         SO_REUSEADDR, IPv6-only for [::], backlog 1024
       │    └─ build_listener_tls(...)     TLS server configs + SNI map per listener
       ├─ bind admin listener (if enabled)
       ├─ spawn data accept loops, admin accept loop
       └─ log server.ready (CLI)
  └─ wait SIGTERM/SIGINT → RunningServer::shutdown()
```

A partial bind failure aborts startup before any task is spawned, so no half-bound process keeps running. The admin listener is bound after all data listeners and kept alive during the data drain.

The runtime snapshot is shared via `Arc<Config>`. Nothing in request handling rereads the configuration file.

## Reload

`Shared` in `src/server.rs` is one configuration with everything built from it: TLS contexts, upstream pools of the general path, and listener tables. It is never changed. `RunningServer::reload` builds a new one, binds new addresses, and only then swaps it into `Live`, which holds what outlives a configuration: the workers, the connection count, and the newest `Shared`. The replaced one is marked as superseded.

Each connection holds a `Binding` to one `Shared` and checks the mark, a single relaxed load, before it serves a request. On the fast path a superseded connection leaves the loop with the unserved bytes and enters it again with a new binding, which also drops everything derived from the old configuration. On the general path the service function switches the context. The file cache is tagged with the generation of the configuration.

## Request lifecycle

```text
accept
  ├─ TCP_NODELAY; ConnectionGuard (accepted/active)
  ├─ try_acquire semaphore permit; if full: write 503, close, count failed
  └─ serve_accepted
       ├─ if TLS listener: handshake with timeout, SNI → server index
       ├─ fast::serve (Linux)              until a request it does not support
       └─ hyper http1 serve_connection over TimeoutIo(TcpStream/TlsStream)
       │    limits: max_headers, max_header_size; keep_alive; timer
       └─ per request: handle_data_request (see below)
            └─ response body wrapped by CountingBody:
                 counts bytes, records responses_sent / failed_requests,
                 writes access log, releases IO state, then ends
```

Every connection is assigned to one worker and stays there.

### Fast path (Linux)

`fast::serve` parses requests with `httparse` and answers them directly on the socket. It only accepts HTTP/1.1 with exactly one `Host`, no `Transfer-Encoding`, `Upgrade`, or `Expect`, and a target of plain URL characters. `GET` and `HEAD` must not declare a body; `POST`, `PUT`, and `PATCH` must have one valid `Content-Length`, which is optional for `DELETE`. For static routes the request must also resolve to an existing file and have no `Range`; proxy routes are handled by `fast_proxy`.

Everything else (including every `4xx`, redirect, and SPA fallback) is handed to hyper **before the request is acted on or counted**: `Rewind` replays the bytes that were already read. The connection then stays on the general path. Access rules are not duplicated: both paths use `static_files::locate`, `ServerConfig::select_route`, `ip_denied`, `resolve_client_ip`, and `resolve_scheme`.

- **File cache.** Entries hold the open file (or its bytes up to 32 KiB) and prebuilt `200`/`304` heads. The path is checked with `stat` at most once per millisecond; device, inode, size, mtime, and ctime must match. Full resolution and containment is repeated every second. Files changed within the last 2 seconds are not cached. Entries unused for 15 seconds are closed. Limits: 2048 files and 64 MiB of bodies in total.
- **Bodies.** Plain connections use `sendfile`. TLS reads 64 KiB at a time from the page cache with `preadv2(RWF_NOWAIT)` and falls back to the blocking pool when the data is not cached or the file system does not support it (for example tmpfs).
- **Request bodies.** Only for proxy routes and up to `max_body_size`; anything else is handed over. The part that arrived with the head is sent with it, the rest is streamed through a 32 KiB buffer. The upstream is watched meanwhile, so an answer that comes before the end of the body is relayed at once and both directions keep moving. If the answer ends first, both connections are closed: neither can carry another request.
- **No repeats.** `POST`, `PATCH`, and every request with a body are sent once. Before such a request the kernel is asked whether the pooled connection is still open; if the upstream closes it at that very moment, the client gets `502`.
- **Upstream pool.** Idle connections belong to one worker; `max_idle_connections` still bounds the sum over all workers. A pooled connection is checked for closure before use.

### General path

`handle_data_request` (in `server.rs`) is the core:

1. Record the request ID and metrics; resolve the client IP from the peer and, only for peers in `http.trusted_proxies`, the `X-Forwarded-For` chain; parse `Host`.
2. Select the server block (`choose_server`): `Host` matching, unknown-host policy, and SNI/server consistency. Missing/invalid `Host` for HTTP/1.1 is `400`; an unknown host under `reject` or a host that differs from the SNI-selected block is `421`.
3. If the IO layer saw ambiguous framing in the raw head, return `400` (the connection closes).
4. Normalize the path once (`http_util::normalize_path`). Traversal is `403`; malformed encoding/NUL/non-absolute targets are `400`.
5. Apply `redirect_to_https` (`308`) when applicable.
6. Select the longest matching route (`ServerConfig::select_route`); no route is `404`.
7. Check `deny_ips`/`allow_ips` (`403`), then a declared `Content-Length` against `route.max_body_size` (`413`).
8. Run the action:
   - `static_files::handle_static` for `root` routes: deny patterns, dotfiles, canonicalized lookup beneath the root, index/directory handling, fallback, validators/range, and a 64 KiB-chunk `FileBody`.
   - `ProxySet::forward` for `proxy` routes: rebuild headers and URI, wrap the body with a bounded `LimitedBody`, call the pooled upstream client with the response timeout, retry only when safe, map failures to `502`/`504`/`408`/`413`.
9. Apply response headers: server headers, then route headers, then the `Server` header from `http.server_header`. `HEAD` responses are stripped of their body.
10. Wrap the body in `CountingBody`, which records bytes, metrics, and the access log when the body finishes or is dropped.

Errors are plain responses produced by `http_util::error_response`; server/route headers are applied afterwards exactly as for successful responses (route headers only when a route was selected). Access records are written when the response body completes, so streaming responses are logged with their final byte count and duration.

### Timeouts and framing

`timeout_io::TimeoutIo` wraps the accepted stream:

- **Header read** — a single deadline from the first byte of a request to the end of its headers. On expiry it writes `408 Request Timeout` and closes.
- **Body read** — per-read deadline, armed only while a request body is actually polled (tracked by `WatchBody`). Route `body_read_timeout` overrides the global value. A timed-out read maps to `408`.
- **Keep-alive idle** — enforced by the connection task using `IoState` notifications; resets when a request starts and when its response finishes.
- **Write** — each write/flush uses `timeouts.write`.

Hyper's server enforces `limits.max_headers` and `limits.max_header_bytes` on the request head (`431` on overflow). The raw head is inspected by the IO layer before hyper consumes it, which is how `Content-Length` + `Transfer-Encoding` (and differing duplicate lengths) are detected and rejected with `400` even though hyper would normalize the headers.

### Static files

`relative_path` removes the route prefix; the result is joined beneath the canonical root. `resolve_under_root` canonicalizes the candidate and checks that it stays inside the root, so symlink escapes are rejected while symlinks that remain inside work. Directories redirect to a trailing slash and try `index` entries; there is no directory listing. A missing file (or index-less directory) may use `fallback` only for `GET`/`HEAD` requests that accept `text/html`. On the general path, files up to 64 KiB are read in one blocking operation and larger ones are streamed with a reusable 64 KiB buffer; range requests seek to the start and reuse the same bounded body. The fast path uses `sendfile`; there is no `io_uring` path.

### Proxy

Each upstream gets one `hyper_util` legacy client with its own pool, connect timeout, idle timeout, and idle-connection cap. `forward`:

- preserves the original encoded path and query (no prefix stripping in 0.1.0);
- clones request headers, removes hop-by-hop/framing/forwarded headers, and rebuilds `Forwarded`-family headers from the resolved peer and scheme, preserving `Host`;
- wraps the request body to enforce `max_body_size` while streaming;
- calls the client with `response_timeout` (route override, else upstream value) and wraps the upstream response body in an idle-timeout body using `idle_timeout`;
- retries only for idempotent methods with a provably empty body and no response bytes, up to `max_retries`, on the same target;
- maps upstream errors to `502`, timeouts to `504`, a slow request body to `408`, and an exceeded body limit to `413`; a `101` response is `502` (Upgrade is P1);
- streams the response back after removing hop-by-hop headers.

### Monitoring and logging

The admin listener is a separate plain-HTTP/1.1 accept loop. It serves only `GET /__internal/health` and `GET /__internal/stats`; any other method is `405` with `Allow: GET`, other paths are `404`. Admin requests use the same header limits/timeouts and `Server` header rule, but they are not counted in the data metrics and produce no access records. Health reads the shared shutdown watch channel: `503` with `"status":"shutting_down"` during the drain.

`Metrics` contains atomics (`requests_received`, `responses_sent`, `active_connections`, `accepted_connections`, `failed_requests`) and an atomic request-ID counter; `ConnectionGuard` updates accepted/active counts. Logging is fire-and-forget: the calling thread formats the line and copies it to a bounded queue (1 MiB); the writer thread wakes at most every 10 ms, or when 64 KiB are waiting, and writes everything to stdout at once. Access records are not filtered by `logging.level`; diagnostic records are.

## Shutdown

`RunningServer::shutdown` signals the watch channel. Data accept loops stop accepting, then each waits for its connection `JoinSet` to drain, up to `runtime.shutdown_timeout`; remaining tasks are aborted. Only after the data connections drain does the admin listener stop (with its own short grace), so health can report `shutting_down` while requests finish. The logger is flushed at the end. The CLI's runtime has a 1-second shutdown timeout after that.

## Testing layout

- `tests/http.rs` — framing, header/body limits, timeouts, `Expect`, keep-alive, client IP, error codes.
- `tests/static_routes.rs` — MIME, indexes, redirects, validators, ranges, traversal/symlink escape, SPA fallback, deny/dotfile/access rules, per-route limits.
- `tests/proxy.rs` — forwarding headers, hop-by-hop removal, streaming, retry behavior, upstream failures.
- `tests/tls_https.rs` — HTTPS serving, SNI selection, 421 on Host/SNI mismatch, ALPN, TLS minimum versions, cert/key mismatch validation.
- `tests/observability.rs` — logging and metrics/admin behavior.
- `tests/compression.rs` — gzip on both paths, compared with each other.
- `tests/reload.rs` — reload on both paths, also under load.
- `tests/rate_limit.rs` — rate limits on both paths.
- `tests/fast_body.rs` — requests with a body on the fast and the general path, compared with each other: forwarding, limits, early answers, no repeats.
- `tests/fast_path.rs` — cache freshness, mixing both paths on one connection, upstream framings, stale pooled connections, shutdown.
- `tests/hostile.rs` — request smuggling, pipelining after a `POST`, slow and vanishing clients, upstreams that go away in the middle of a response.
- `tests/many_connections.rs` — 10,000 open connections. Needs a hard limit of 23,000 open files (`ulimit -Hn`).
- `tests/cli.rs` — `version`, `check` output/exit codes, `run` + `SIGTERM`.

`fuzz/` has [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for the request parser (`request`), the upstream response parser (`response`), message boundaries (`framing`), and `normalize_path` (`path`). The checks are in `src/fuzzing.rs`; for example, the request parser must find the same message boundary as the scanner that guards the general path. `cargo test` runs them on `fuzz/seeds`, unchanged and with random changes. To fuzz one target:

```bash
cargo install cargo-fuzz
cd fuzz && mkdir -p corpus/request
cargo +nightly fuzz run request corpus/request seeds/request -- -max_len=4096 -max_total_time=900
```

Copy every finding from `fuzz/artifacts` to `fuzz/seeds/<target>/regression-<what>`, so that it stays fixed.

`src/*.rs` unit tests cover config parsing/validation, path normalization, header globs/rules, range/ETag parsing, TLS selection, and timeout/IO behavior. CI runs fmt, clippy with `-D warnings`, all-target tests, release build, the MSRV check, `cargo deny`, and `cargo audit` (see `.github/workflows/ci.yml`).
