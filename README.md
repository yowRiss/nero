# NERO

[![CI](https://github.com/yowRiss/nero/actions/workflows/ci.yml/badge.svg)](https://github.com/yowRiss/nero/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](#building-from-source)
[![Version 0.1.0](https://img.shields.io/badge/version-0.1.0-success.svg)](Cargo.toml)

**A small, fast, predictable web server engine in Rust — static files, reverse
proxying, and TLS termination controlled by one TOML file.**

NERO is inspired by production servers such as NGINX, but it does not aim for
feature parity. It aims to do a small set of things efficiently and predictably,
for self-hosted and small-to-medium deployments. When goals conflict, NERO
prefers **security**, **protocol correctness**, **reliability**, **performance**,
**simplicity**, and then **feature breadth**.

> **Status:** 0.1.0 (MVP). All P0 requirements from the [PRD](NERO_PRD.md) are
> implemented and covered by 187 automated tests. P1 features belong to 0.2.0
> and are rejected by the validator with an explicit "not supported in 0.1.0"
> error — there is no silent fallback or partial support.

## Contents

- [Why NERO](#why-nero)
- [Feature overview](#feature-overview)
- [Quick start](#quick-start)
- [Configuration example](#configuration-example)
- [CLI](#cli)
- [Performance](#performance)
- [Architecture](#architecture)
- [Documentation](#documentation)
- [Building from source](#building-from-source)
- [Testing and CI](#testing-and-ci)
- [Deployment](#deployment)
- [Roadmap](#roadmap)
- [Security](#security)
- [License](#license)

## Why NERO

- **One file, fully validated.** Every behavior lives in `nero.toml`. Unknown
  keys, bad types, invalid CIDRs, blocked headers, missing roots, and
  certificate/key mismatches fail before startup, with the location, the
  problem, and a suggested fix. `nero check` validates without starting.
- **Bounded by design.** Connections, headers, bodies, retry counts, log queues,
  and the static-file metadata cache all have fixed limits. Bodies stream in
  both directions; nothing is buffered in full.
- **Correct before fast.** Ambiguous request framing is rejected with `400`,
  traversal and symlink escapes are denied, forwarded headers are trusted only
  from configured proxies, and `Authorization`/`Cookie` never reach the logs.
- **Quiet by default.** Monitoring lives on a separate admin listener on
  loopback; the `Server` header can be removed; error pages are generic.
- **Small footprint.** Idle RSS is ~5.5 MiB, startup is ~2.5 ms, and the
  release binary is a single self-contained Rust executable.

## Feature overview

| Area | What 0.1.0 does |
| --- | --- |
| **HTTP/1.1** | Keep-alive with idle timeout, HTTP/1.0, asynchronous concurrency, `HEAD`, `Expect: 100-continue`, configurable header-read / body-read / write / idle / TLS-handshake timeouts, graceful `SIGTERM`/`SIGINT` shutdown with a deadline, 408/413/421/431/400 handling, and rejection of `Content-Length` + `Transfer-Encoding` or conflicting lengths (connection closes). |
| **Routing & vhosts** | Multiple listeners (IPv4 and IPv6) and server blocks, host-based selection, longest path-prefix matching on segment boundaries (`/api` matches `/api` and `/api/users`, never `/apix`), one action per route (`root` or `proxy`), per-route body limit and timeouts, HTTP-to-HTTPS redirect per server block, `http.unknown_host = "default" | "reject"`. |
| **Response headers** | `headers.set` / `headers.remove` per server block and per route. Server headers apply to every response including errors; route values win for the same name. Framing and hop-by-hop headers are blocked in configuration. |
| **Static files** | Bounded 64 KiB streaming buffer, MIME detection plus `http.mime_types` overrides, index files, directory redirects, single byte ranges with `If-Range`, strong `ETag` + `Last-Modified` validators, `304` conditionals, dotfile denial except `/.well-known/`, `deny_paths`, CIDR `allow_ips`/`deny_ips`, SPA fallback for HTML navigations, traversal and symlink-escape prevention. |
| **Reverse proxy** | HTTP/1.1 upstreams with one target per upstream, streaming bodies both ways, pooled connection reuse, connect / response / idle timeouts, `X-Forwarded-For`/`-Proto`/`-Host` rebuilt from trusted values, original `Host` preserved, hop-by-hop headers removed, bounded retries only for idempotent requests with provably empty bodies, and `502`/`503`/`504`/`408`/`413` mapping. |
| **TLS** | TLS 1.2/1.3 only (configurable minimum), PEM certificate chains and keys, per-server certificates selected by SNI, ALPN advertising only `http/1.1`, certificate/key mismatch fails startup, handshake timeout. Unknown SNI follows `unknown_host`; a `Host` that disagrees with the SNI-selected block gets `421`. |
| **Config & CLI** | One TOML file, strict validation, `nero run`, `nero check`, `nero version`. |
| **Logging** | Structured JSON or text to stdout through a bounded queue and dedicated writer thread; drops are counted; access log includes time, request ID, client IP, host, method, path, status, bytes, duration, upstream; access log can be disabled; secrets are never logged. |
| **Monitoring** | Separate admin listener (default `127.0.0.1:9090`, can be disabled) serving `GET /__internal/health` (200 running, 503 while draining) and `GET /__internal/stats`. Admin requests are not counted. Metrics: `requests_received`, `responses_sent`, `active_connections`, `accepted_connections`, `failed_requests`. |

**Deferred to 0.2.0 (P1) and later:** configuration reload (`SIGHUP`), HTTP/2,
Gzip compression, WebSocket/Upgrade forwarding, rate limiting, load balancing
and health checks, upstream TLS, redirect route actions, prefix stripping,
proxy header overrides, precompressed files, custom error pages, wildcard hosts,
response caching (P2), and multi-range responses (P2). P1 options are rejected
at validation time — see
[docs/configuration.md](docs/configuration.md#what-010-rejects).

## Quick start

Requirements: Linux and Rust **1.85 or newer** (the MSRV declared in
`Cargo.toml` and checked by CI). No configuration file is needed to build.

```bash
# 1. Build the release binary (a few minutes the first time).
cargo build --release

# 2. Create a document root and a page.
mkdir -p site && echo '<h1>Hello from NERO</h1>' > site/index.html

# 3. Save this as nero.toml next to the site/ directory.
cat > nero.toml <<'EOF'
config_version = 1
[[servers]]
listen = ["0.0.0.0:8080"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "site"
EOF

# 4. Validate, then run.
./target/release/nero check -c nero.toml
./target/release/nero run -c nero.toml

# 5. From another terminal:
curl http://localhost:8080/
```

That is a working static site in **9 lines of TOML**. `root = "site"` is
resolved relative to the directory containing `nero.toml`, not the current
directory, so the server can be started from anywhere. `Ctrl-C` or `SIGTERM`
triggers a graceful drain.

Want HTTPS, a reverse proxy, or systemd? Follow the
[quick start guide](docs/quickstart.md).

## Configuration example

A fuller 0.1.0 configuration: HTTP-to-HTTPS redirect, TLS with SNI, security
headers, a reverse-proxied API with an upload route, and an SPA site with access
rules.

```toml
config_version = 1

[runtime]
worker_threads = "auto"
shutdown_timeout = "30s"

[http]
unknown_host = "reject"
trusted_proxies = ["10.0.0.0/8"]
server_header = false

[limits]
max_connections = 10000
max_header_bytes = "16KiB"
max_headers = 100
max_body_size = "1MiB"

[timeouts]
header_read = "10s"
body_read = "30s"
write = "30s"
keep_alive_idle = "60s"
tls_handshake = "10s"

[admin]
enabled = true
listen = "127.0.0.1:9090"

[[upstreams]]
name = "api"
targets = ["127.0.0.1:3000"]
connect_timeout = "3s"
response_timeout = "30s"
max_retries = 1

[[servers]]
listen = ["0.0.0.0:80", "[::]:80"]
server_names = ["example.com"]
redirect_to_https = true

[[servers]]
listen = ["0.0.0.0:443", "[::]:443"]
server_names = ["example.com"]

[servers.tls]
cert = "/etc/nero/certs/example.com.pem"
key = "/etc/nero/certs/example.com.key"

[servers.headers]
set = { "Strict-Transport-Security" = "max-age=31536000", "X-Content-Type-Options" = "nosniff" }

[[servers.routes]]
path_prefix = "/api"
proxy = "api"

[[servers.routes]]
path_prefix = "/api/upload"
proxy = "api"
max_body_size = "50MiB"
body_read_timeout = "120s"

[[servers.routes]]
path_prefix = "/"
root = "/var/www/example"
fallback = "/index.html"
deny_paths = ["*.bak", "*.env"]
```

Every option, default, and validation rule is documented in
[NERO_Config_Reference.md](NERO_Config_Reference.md); implementation
clarifications are in [docs/configuration.md](docs/configuration.md).
Run `nero check -c nero.toml` before every deploy.

## CLI

```text
nero run    [-c, --config <PATH>]   Start the server (default: nero.toml)
nero check  [-c, --config <PATH>]   Validate the configuration and exit 0/1
nero version                        Print "nero 0.1.0"
```

- `nero check` prints `configuration OK: <path>` on stdout and exits 0, or writes
  `error: <location>: <problem>` plus `  fix: <suggestion>` to stderr and exits 1.
  Warnings (non-loopback admin address, private key readable by group/others)
  are printed on stderr and do not fail the check.
- `nero run` logs structured JSON (or text) to stdout and exits non-zero if the
  configuration is invalid or a listener cannot bind.

## Performance

Measured on a dedicated **instabox Linux VM** (AMD EPYC, 4 vCPU, 8 GiB RAM,
kernel `6.18.60`) with one identical keep-alive HTTP/1.1 load generator
(`nero-bench`, 64 connections, 5 × 5 s after 1 s warm-up, logging off). All
engines used loopback; median of 5 runs.

| Scenario | NERO | NGINX 1.31.11 | Caddy 2.11.9 | NERO vs NGINX | NERO vs Caddy |
| --- | --- | --- | --- | --- | --- |
| Small static, 1 KiB | **55.1k RPS** (p99 2.79 ms) | 242.7k (p99 1.12 ms) | 55.5k (p99 6.81 ms) | 22.7% | **99.3%** |
| Medium file, 64 KiB | **36.1k RPS** (p99 4.90 ms) | 130.0k (p99 2.40 ms) | 36.0k (p99 9.97 ms) | 27.7% | **100.1%** |
| Large file, 8 MiB | **672 RPS** (p99 124 ms) | 4,702 (p99 33.9 ms) | 720 (p99 325 ms) | 14.3% | **93.3%** |
| Reverse proxy, 1 KiB | **41.8k RPS** (p99 3.24 ms) | 15.0k (p99 45.5 ms) | 22.2k (p99 9.90 ms) | **278%** | **189%** |

Zero transport errors and zero non-2xx responses across all 60 measured runs.

Other measured numbers on the same VM:

- **10,000 concurrent connections** (keep-alive, 1 KiB static): 33,356 RPS,
  **0 errors**, p50 366 ms, p99 851 ms; server RSS ~570 MiB under load.
- **Startup** (spawn → first TCP accept, 10 iterations): median **2.5 ms**.
- **Idle RSS**: **5.5 MiB** (admin disabled, 6 threads).
- **Soak smoke** (20 s, 64 connections): 737,723 requests, 0 errors, RSS
  +7.2%, PASS — not the 72-hour soak.

**Honest read:** on static files NERO matches Caddy and is roughly 4× behind
NGINX, which uses `sendfile`/`tcp_nopush` while NERO streams through a 64 KiB
userspace buffer; it beats both on the small keep-alive proxy workload. The PRD
static target ("≥70% of NGINX") is not met yet; `sendfile`/`io_uring` is a later
phase. Methodology, full tables, and caveats are in
[bench/RESULTS.md](bench/RESULTS.md); reproduce with `bench/run.sh` (the
NGINX/Caddy configs are in `bench/nginx.conf` and `bench/Caddyfile`). Local-host
single-machine baseline numbers are recorded there too.

## Architecture

```mermaid
flowchart LR
    A[Accept] --> B{TLS?}
    B -- yes --> C["Handshake, SNI, ALPN"]
    B -- no --> D["Parse and apply limits"]
    C --> D
    D --> E["Resolve client IP"]
    E --> F["Select server and route"]
    F --> G["Access rules"]
    G --> H{Action}
    H --> I[Static]
    H --> J[Proxy]
    I --> L["Headers + Server header"]
    J --> L
    L --> M["Counters and access log"]
```

One crate, no `unsafe` (`#![forbid(unsafe_code)]`), split into small modules:

```text
src/
├── cli.rs       commands and signal handling
├── config.rs    strict TOML parser, validator, defaults
├── model.rs     immutable runtime configuration snapshot
├── server.rs    listeners, connection manager, request dispatch, admin API, shutdown
├── timeout_io.rs header/body/write timeouts and ambiguous-framing detection
├── http_util.rs path normalization, headers, MIME, ETag, ranges, error pages
├── static.rs    files, conditionals, single ranges, SPA fallback
├── proxy.rs     pooled HTTP/1.1 upstreams, retries, timeouts
├── tls.rs       certificate loading, cert/key validation, SNI selection
├── logger.rs    bounded-queue JSON/text logging
└── metrics.rs   lock-free counters
```

Key design decisions (full rationale in
[NERO_Technical_Design.md](NERO_Technical_Design.md)):

- The validated configuration is an **immutable snapshot** shared by reference;
  request processing never reads the TOML file.
- **Bodies are streamed**, never collected; every queue, pool, and cache has a
  fixed bound.
- The **connection limit is enforced at accept time** (over the limit → `503`).
- The request path is **normalized once**, so routing, access rules, and file
  access all see the same value.
- A **panic is contained** to its connection; logging never blocks the request
  path; file descriptors exhaustion triggers a short accept backoff.

See [docs/architecture.md](docs/architecture.md) for the request lifecycle and
module map.

## Documentation

| Document | What it covers |
| --- | --- |
| [docs/quickstart.md](docs/quickstart.md) | Static site, reverse proxy, HTTPS (with test fixtures or OpenSSL), CLI, systemd hint, troubleshooting. |
| [docs/configuration.md](docs/configuration.md) | Implementation-accurate configuration guide: path resolution, validation, access rules, header semantics, upstream restrictions, static mapping, logging/monitoring behavior, 0.1.0 clarifications. |
| [NERO_Config_Reference.md](NERO_Config_Reference.md) | Authoritative table of every option, type, default, and priority. |
| [NERO_PRD.md](NERO_PRD.md) | Requirements, priorities, acceptance criteria, release criteria, roadmap. |
| [NERO_Technical_Design.md](NERO_Technical_Design.md) | Stack, design decisions, processing rules, status codes, testing, benchmarking. |
| [docs/deployment.md](docs/deployment.md) | systemd and container deployment, hardening, upgrade notes. |
| [docs/architecture.md](docs/architecture.md) | Module map, startup, request lifecycle, timeouts, shutdown. |
| [bench/README.md](bench/README.md), [bench/RESULTS.md](bench/RESULTS.md) | Benchmark methodology, harness usage, NGINX/Caddy comparison, caveats. |
| [SECURITY.md](SECURITY.md) | Vulnerability reporting, disclosure process, hardening recommendations. |

## Building from source

```bash
cargo build --release        # binaries in target/release/
sudo install -Dm755 target/release/nero /usr/local/bin/nero
```

- **MSRV:** Rust 1.85 (checked in CI; all locked dependencies declare
  `rust-version ≤ 1.85.0`).
- **Toolchain components used in CI:** `rustfmt` and `clippy`.
- The build produces `nero` (server) and `nero-bench` (the in-repo load
  generator used by `bench/`).
- Dependencies are pinned in `Cargo.lock`; license policy is in
  [deny.toml](deny.toml).

## Testing and CI

```bash
cargo test                       # 187 tests: unit + CLI/HTTP/proxy/static/TLS/observability
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

The suite covers 120 library unit tests plus integration tests against the real
server: CLI (5), HTTP protocol/timeouts/shutdown (11), TLS/SNI/ALPN (13),
static serving and routing (19), proxy (11), and observability/logging/headers
(8). Integration tests live in [tests/](tests/) and use the shared harness in
`tests/common/mod.rs`.

CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) runs on every push and
pull request:

- `fmt` + `clippy -D warnings` + `tests` + release build on **x86_64 and ARM64**
  (`ubuntu-24.04` and `ubuntu-24.04-arm`),
- an **MSRV** job on Rust 1.85.0,
- a **security/license** job running `cargo deny check` and `cargo audit`
  (policy in [deny.toml](deny.toml)).

## Deployment

Sample files are included:

- [deploy/nero.service](deploy/nero.service) — hardened systemd unit (non-root
  user, `NoNewPrivileges`, `ProtectSystem=strict`, `LimitNOFILE=65536`,
  `SIGTERM` with a stop timeout above `runtime.shutdown_timeout`).
- [deploy/Dockerfile](deploy/Dockerfile) — multi-stage build (pinned Rust 1.85
  builder, Debian slim runtime, unprivileged UID 10001, CA certificates).
- [docs/deployment.md](docs/deployment.md) — full walkthrough and hardening
  checklist.

There is no configuration reload in 0.1.0: validate with `nero check`, then
restart. Keep the admin listener on loopback (or disable it).

## Roadmap

| Release | Scope |
| --- | --- |
| **0.1.0 (done)** | HTTP/1.1 server, validated config + CLI, routing/vhosts, response headers, static files, reverse proxy, TLS, logging, monitoring, benchmarks. |
| **0.2.0** | Configuration reload on `SIGHUP`, load balancing + health checks, redirect route actions, rate limiting, HTTP/2, WebSocket/Upgrade forwarding, upstream TLS, Gzip, precompressed files. |
| **Later (P2)** | Response caching, Brotli, weighted/least-connections balancing, multi-range responses, `sendfile`/`io_uring`, `openat2` path resolution. |

See [NERO_PRD.md](NERO_PRD.md) §8 for phases and exit criteria.

## Security

NERO treats the request path as untrusted input and bounds every client input.
Report vulnerabilities privately rather than in a public issue — see
[SECURITY.md](SECURITY.md) for the process and hardening recommendations.
Highlights: path traversal and request smuggling are blocked, forwarded headers
are trusted only from `http.trusted_proxies`, TLS defaults are TLS 1.2+ with
rustls/ring, monitoring endpoints default to loopback, and the crate contains no
`unsafe` code.

## License

NERO is released under the **MIT License** — see [LICENSE](LICENSE). Copyright
(c) 2026 NERO contributors. `Cargo.toml` declares `license = "MIT"`. Contributions
are accepted under the same license.
