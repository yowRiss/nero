# NERO — Technical Design

Version 0.3.0 · Draft · License: MIT

This document describes how NERO meets the requirements in `NERO_PRD.md`. Configuration options are defined in `NERO_Config_Reference.md`.

## 1. Technology Stack

| Component | Technology |
| --- | --- |
| Language | Rust |
| Async runtime | Tokio |
| HTTP protocol | Hyper (1.x) with hyper-util |
| TLS | Rustls with tokio-rustls |
| Buffers | Bytes |
| Configuration | TOML with Serde |
| Logging | Tracing |
| Command line | Clap (proposed) |

These choices may change when implementation or benchmarks justify it. Dependency licenses must be compatible with distributing NERO under MIT.

## 2. Request Lifecycle

```mermaid
flowchart LR
    A[Accept] --> B{TLS?}
    B -- yes --> C[Handshake, SNI, ALPN]
    B -- no --> D[Parse and apply limits]
    C --> D
    D --> E[Resolve client IP]
    E --> F[Select server and route]
    F --> G[Access rules and rate limit]
    G --> H{Action}
    H --> I[Static]
    H --> J[Proxy]
    H --> K[Redirect]
    I --> L[Response headers]
    J --> L
    K --> L
    L --> M[Counters and access log]
```

## 3. Modules

```text
nero/
├── core/        runtime, listeners, connection manager, shutdown
├── http/        requests, responses, router, limits, headers, client IP
├── static/      files, MIME, conditional and range requests, fallback
├── proxy/       upstreams, connection pool, load balancer, health
├── limit/       rate limiting
├── tls/         certificate manager, TLS configuration
├── config/      parser, validator, immutable runtime snapshot
├── monitoring/  atomic counters, admin API
└── cli/         commands and signal handling
```

Start as one crate. Split into a Cargo workspace only when there is a clear benefit.

## 4. Design Decisions

- The validated configuration is an immutable snapshot shared by reference. Reload swaps the reference.
- Each client connection is served by its own Tokio task.
- Bodies are streamed, not collected in memory.
- Every queue, buffer, pool, and tracking table has a fixed bound.
- The connection limit is enforced at accept time.
- The request path is normalized once, so routing, access rules, and file access see the same value.

## 5. Processing Rules

### 5.1 Client IP

The client IP is the TCP peer address. If the peer is listed in `trusted_proxies`, NERO reads `X-Forwarded-For` from right to left and uses the first untrusted address. This value is used for access rules, rate limits, and logs.

### 5.2 Static Files

- Only `GET` and `HEAD` are allowed; other methods get `405` with `Allow`.
- Files are resolved beneath the document root. Symlinks that escape it are denied.
- A directory without a trailing slash is redirected (`301`) to the path with one.
- `If-None-Match` takes precedence over `If-Modified-Since`.
- A multi-range request may receive the full file until multiple ranges are supported.
- SPA fallback applies only to `GET` or `HEAD` requests that accept `text/html` and match no file. Denied paths stay denied.

### 5.3 Proxy

- Hop-by-hop headers are removed: `Connection`, `Keep-Alive`, `Proxy-Connection`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`, and headers named in `Connection`. Upgrade forwarding (0.2.0) handles `Upgrade` explicitly.
- Forwarded headers from untrusted peers are replaced.
- The original `Host` is preserved by default.
- Retries require an idempotent method, no response bytes sent to the client, and a replayable body.
- A retry uses a different healthy target when one exists.

### 5.4 Rate Limiting (0.2.0)

Use a token bucket per client IP and route. The tracking table has a maximum size, and idle entries are removed first. IPv6 clients are grouped by /64.

### 5.5 HTTP/2 (0.2.0)

Offer `h2` and `http/1.1` through ALPN on TLS listeners. Limit concurrent streams, header list size, and stream resets. Upstream connections remain HTTP/1.1, so headers must be validated during translation.

### 5.6 Compression (0.2.0)

Send `Vary: Accept-Encoding`. Do not reuse the strong `ETag` of the uncompressed file. Document the risk of compression side-channel attacks (BREACH) for responses containing secrets.

### 5.7 Logging

Logs go to standard output and error. A bounded queue keeps logging off the request path. If it fills, entries are dropped and the drop count is recorded.

## 6. Status Codes

| Status | Condition |
| --- | --- |
| 301 | Directory trailing-slash redirect |
| 308 | HTTP to HTTPS, and the default for redirect routes |
| 400 | Malformed request or ambiguous framing |
| 403 | Denied by access rule or file permission |
| 404 | File or route not found |
| 405 | Method not allowed |
| 408 | Client too slow sending the request |
| 413 | Request body too large |
| 416 | Unsatisfiable range |
| 421 | Unknown host rejected, or host does not match the TLS server block |
| 429 | Rate limit exceeded |
| 431 | Request headers too large |
| 500 | Internal error |
| 502 | Upstream connection failed or response invalid |
| 503 | No healthy upstream, or server overloaded |
| 504 | Upstream timeout |

## 7. Monitoring

Endpoints are served only on the admin listener. Health returns `200` while running and `503` while shutting down.

```json
{
  "status": "running",
  "version": "0.1.0",
  "uptime_seconds": 86400,
  "requests_received": 125000,
  "responses_sent": 124850,
  "active_connections": 42,
  "accepted_connections": 126000,
  "failed_requests": 150
}
```

| Metric | Type | Definition |
| --- | --- | --- |
| `requests_received` | counter | Requests with successfully parsed headers |
| `responses_sent` | counter | Responses fully written |
| `active_connections` | gauge | Open client connections |
| `accepted_connections` | counter | Connections accepted since start |
| `failed_requests` | counter | Requests ending in 5xx or aborted by a server or upstream error |

Counters persist across reload and reset on restart. Admin requests are not counted. Use atomic counters without global locks; shard them per worker if profiles show contention.

## 8. Performance and Reliability

- Minimize allocations and copies in hot paths.
- Never block async workers; isolate blocking file I/O.
- Reuse upstream connections and buffers.
- Contain a panic to its request or connection.
- Prevent a failing upstream from exhausting resources used by other routes.
- Back off when file descriptors run out.
- Warn at startup if the descriptor limit is too low.

## 9. Security Controls

| Threat | Control |
| --- | --- |
| Path traversal and symlink escape | Single normalization; resolution beneath the root |
| Request smuggling | Reject ambiguous framing; rebuild forwarded framing headers |
| Slow clients | Read, write, and idle timeouts |
| Resource exhaustion | Size limits and bounded structures |
| Spoofed client identity | Trusted proxy list |
| HTTP/2 abuse | Stream and reset limits |
| Weak TLS | TLS 1.2+ with Rustls defaults |
| Information disclosure | Generic errors; removable `Server` header |
| Excess privilege | Non-root; `CAP_NET_BIND_SERVICE` for low ports |
| Vulnerable dependencies | Dependency audit in CI |

## 10. Testing

| Level | Coverage |
| --- | --- |
| Unit | Config, routing, path normalization, client IP, range and ETag logic |
| Integration | Real server, test upstreams, TLS, timeouts, reload, shutdown |
| Conformance | Malformed requests, framing edge cases, HTTP/2 |
| Fuzzing | Paths, headers, config parser |
| Failure injection | Upstream down, slow, or resetting; descriptor exhaustion |
| Load and soak | High concurrency; 72 hours sustained |
| Security | Traversal suite, dependency audit, TLS scan |

CI requires `cargo fmt`, `cargo clippy` with warnings denied, tests, and dependency audit and license checks, on x86_64 and ARM64. A minimum supported Rust version is declared and tested.

## 11. Benchmarking

**Baselines:** NGINX and Caddy, compared with NERO.

| Scenario | Workload |
| --- | --- |
| Small response | 1 KiB file, Keep-Alive |
| Medium file | 64 KiB |
| Large transfer | 100 MiB |
| Reverse proxy | 1 KiB from a local test upstream |
| Concurrency | 100, 1,000, and 10,000 connections |
| New connections | Keep-Alive off, with and without TLS |
| Sustained | 30 minutes, measuring CPU and memory |

**Metrics:** RPS; average, p50, p95, and p99 latency; peak memory; CPU; network throughput; failure percentage.

**Rules:** use a separate load generator machine; match TLS, logging, compression, and worker settings; record hardware and versions; use a constant-rate tool such as `wrk2` or `oha` for latency; run each test at least five times and report median and spread; publish the scripts.

## 12. Open Technical Decisions

| Decision | Options | Recommendation | Decide by |
| --- | --- | --- | --- |
| Worker model | Multi-thread; per-core with `SO_REUSEPORT` | Start multi-thread and benchmark | Phase 1 |
| Static transfer | Buffered; `sendfile`; `io_uring` | Buffered first | Phase 2 |
| Path resolution | `openat2` with `RESOLVE_BENEATH`; canonicalize and check | `openat2` (Linux 5.6+) | Phase 2 |
| Upstream pool | hyper-util client; custom | hyper-util | Phase 3 |
| Reload swap | `arc-swap`; channels | `arc-swap` | Phase 6a |
| Versioning | SemVer | Breaking config changes raise `config_version` | Phase 1 |
| Benchmark hardware | To be selected | One x86_64 and one ARM64 profile | Phase 1 |
