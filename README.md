<div align="center">

# NERO

**A small, fast web server in Rust.**<br>
Static files, reverse proxy, and TLS, controlled by one TOML file.

[![CI](https://github.com/yowRiss/nero/actions/workflows/ci.yml/badge.svg)](https://github.com/yowRiss/nero/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](#build-and-test)
[![Version 0.1.0](https://img.shields.io/badge/version-0.1.0-success.svg)](Cargo.toml)

[Quick start](#quick-start) ·
[Features](#features) ·
[Performance](#performance) ·
[Configuration](#configuration) ·
[Documentation](#documentation) ·
[Roadmap](#roadmap)

</div>

---

NERO is for self-hosted and small-to-medium deployments that need a few things
done well rather than every feature of NGINX.

- **Fast.** 111–148% of NGINX's throughput in six of seven measured scenarios,
  and level in the seventh. See [the numbers and their limits](#performance).
- **Safe by default.** No `unsafe` code. Ambiguous requests, path traversal, and
  symlink escapes are rejected.
- **Hard to misconfigure.** `nero check` finds unknown keys, bad values, missing
  files, and mismatched certificates before startup, and suggests a fix.
- **Light.** About 6 MiB of memory when idle, and a single executable.

> [!NOTE]
> NERO is at version 0.1.0. It has 273 automated tests. Its parsers were
> fuzzed for 15 minutes each and a 30-minute soak test passed, but the 72-hour
> soak test has not been run. Run it, and fuzz for longer, before exposing NERO
> to the open internet in production.

## Quick start

You need Linux and Rust 1.85 or newer.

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

`root` is relative to the directory that contains `nero.toml`. `Ctrl-C` or
`SIGTERM` stops the server after active requests finish.

For HTTPS, a reverse proxy, or systemd, follow the
[quick start guide](docs/quickstart.md).

## Features

| Area | Included in 0.1.0 |
| --- | --- |
| **Static files** | `sendfile` and an open-file cache on Linux, `ETag` and `304`, byte ranges, index files, SPA fallback, dotfiles denied by default |
| **Reverse proxy** | Connection reuse, streaming in both directions, safe retries, connect / response / idle timeouts, trusted `X-Forwarded-*` headers |
| **Compression** | gzip for text, for static files and proxied responses, with cached results for static files |
| **TLS** | TLS 1.2 and 1.3, certificate per host name (SNI), HTTP-to-HTTPS redirect |
| **Routing** | Virtual hosts, longest path prefix, IP allow and deny lists, rate limits per client, limits, timeouts, and response headers per route |
| **HTTP/1.1** | Keep-alive, limits on connections, headers, and bodies, graceful shutdown |
| **Operations** | Reload on `SIGHUP` without closing connections, JSON or text logs, health and stats endpoints on a separate loopback listener |

**Not in 0.1.0:** HTTP/2, WebSocket, and load balancing. Options for them are rejected with a clear error, never
silently ignored. See the [roadmap](#roadmap).

## Performance

Requests per second, compared with the faster of two NGINX setups (with and
without `open_file_cache`; upstream `keepalive` on for the proxy):

| Scenario | NERO | NGINX | NERO vs NGINX |
| --- | ---: | ---: | ---: |
| Static, 1 KiB | 353,226 | 287,268 | **123%** |
| Static, 64 KiB | 150,589 | 135,778 | **111%** |
| Static, 8 MiB | 1,986 | 1,872 | 106% (tie) |
| Reverse proxy, 1 KiB | 132,611 | 106,749 | **124%** |
| HTTPS, 1 KiB | 245,126 | 219,692 | **112%** |
| HTTPS, 64 KiB | 74,794 | 50,578 | **148%** |
| HTTPS, 8 MiB | 868 | 728 | **119%** |

With 10,000 open connections, NERO served 193,425 requests per second with no
errors and a peak of 126 MiB of memory.

**Read these numbers with care:**

- **Client and server shared 4 vCPUs,** so single runs vary by tens of percent.
  Treat differences below about 10% as a tie.
- **The load generator matters.** With `nero-bench` instead of `wrk`, 1 KiB static
  was level (101%) and 8 MiB static was behind NGINX (88%).
- **The lead comes from a fast path** on Linux for `GET` and `HEAD`, and for proxied
  requests with a `Content-Length` body. Chunked bodies, byte ranges, and other
  platforms take the general path, which uses more CPU than NGINX.

**CPU time for a web application.** 300 keep-alive connections, 70% small JSON `POST`
and 30% `GET` through the reverse proxy, access log on, CPU milliseconds per 1,000
requests:

| Load | NERO | NGINX | NGINX, buffered log |
| --- | ---: | ---: | ---: |
| 5,000 requests/s | **32.2** | 40.6 | 38.1 |
| 1,100 requests/s, application takes 240 ms | **71.4** | 80.2 | 78.4 |

NERO used 10–12 MiB of memory. Measured on a laptop CPU with client and server on
separate cores; see [bench/RESULTS.md](bench/RESULTS.md).

<details>
<summary><b>Full results with p99 latency and Caddy</b></summary>

<br>

NGINX 1.31.11, Caddy 2.11.9, `wrk` with 64 keep-alive connections, median of 5
runs of 2 seconds, logging off, files on ext4. AMD EPYC VM, 4 vCPU, 8 GiB RAM,
Linux 6.18.60. No run had an error or a non-2xx response.

| Scenario | NERO | NGINX | NGINX + `open_file_cache` | Caddy | NERO vs best NGINX |
| --- | --- | --- | --- | --- | --- |
| Static, 1 KiB | 353,226 (1.57 ms) | 287,268 (3.91 ms) | 265,681 (3.82 ms) | 65,638 (10.71 ms) | **123%** |
| Static, 64 KiB | 150,589 (3.78 ms) | 129,017 (41.75 ms) | 135,778 (42.05 ms) | 32,089 (12.72 ms) | **111%** |
| Static, 8 MiB | 1,986 (54.91 ms) | 1,846 (62.94 ms) | 1,872 (99.04 ms) | 467 (444.47 ms) | **106%** |
| Reverse proxy, 1 KiB | 132,611 (3.73 ms) | – | 106,749 (3.50 ms) | 29,908 (10.23 ms) | **124%** |
| HTTPS static, 1 KiB | 245,126 (3.71 ms) | 182,189 (3.87 ms) | 219,692 (4.15 ms) | – | **112%** |
| HTTPS static, 64 KiB | 74,794 (4.44 ms) | 50,034 (5.72 ms) | 50,578 (5.68 ms) | – | **148%** |
| HTTPS static, 8 MiB | 868 (130.72 ms) | 728 (220.85 ms) | 709 (252.64 ms) | – | **119%** |

</details>

Method, more tables, and caveats: [bench/RESULTS.md](bench/RESULTS.md).

## Configuration

A site with an API behind it:

```toml
config_version = 1

[[upstreams]]
name = "api"
targets = ["127.0.0.1:3000"]

[[servers]]
listen = ["0.0.0.0:80"]
server_names = ["example.com"]
redirect_to_https = true

[[servers]]
listen = ["0.0.0.0:443"]
server_names = ["example.com"]

[servers.tls]
cert = "/etc/nero/certs/example.com.pem"
key = "/etc/nero/certs/example.com.key"

[[servers.routes]]
path_prefix = "/"
root = "/var/www/example"

[[servers.routes]]
path_prefix = "/api"
proxy = "api"
```

<details>
<summary><b>Larger example: limits, timeouts, headers, uploads, and an SPA</b></summary>

<br>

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

</details>

Every option and default is listed in the
[configuration reference](NERO_Config_Reference.md).

### Commands

| Command | What it does |
| --- | --- |
| `nero run -c nero.toml` | Start the server |
| `nero check -c nero.toml` | Validate the configuration; exits 1 and suggests a fix on error |
| `nero version` | Print the version |

## Architecture

```mermaid
flowchart LR
    A[Accept] --> W[Worker thread]
    W --> T{TLS?}
    T -- yes --> H["Handshake, SNI"]
    T -- no --> P[Parse request]
    H --> P
    P --> Q{"Common request?"}
    Q -- yes --> F["Fast path"]
    Q -- no --> G["General path (hyper)"]
    F --> R["Routing and access rules"]
    G --> R
    R --> S["Static file"]
    R --> U["Reverse proxy"]
```

- **One event loop per worker thread.** A connection stays on its worker.
- **Two paths, one set of rules.** Simple requests are answered by NERO's own
  HTTP loop. All others are handed to [hyper](https://hyper.rs) before anything
  is done with them. Both use the same routing and access checks.
- **Fixed limits.** Every queue, pool, and cache is bounded.
- **Fixed configuration.** It is read once at startup and never changes.

<details>
<summary><b>Source layout</b></summary>

<br>

```text
src/
├── cli.rs         commands and signal handling
├── config.rs      strict TOML parser, validator, defaults
├── model.rs       immutable runtime configuration snapshot
├── server.rs      listeners, connection manager, request dispatch, admin API, shutdown
├── timeout_io.rs  header/body/write timeouts
├── framing.rs     ambiguous-framing detection, including pipelined requests
├── http_util.rs   path normalization, headers, MIME, ETag, ranges, error pages
├── worker.rs      one single-threaded runtime per worker thread
├── fast.rs        Linux fast path: own HTTP/1.1 loop, sendfile
├── fast_proxy.rs  fast path to upstreams, per-worker connection pool
├── file_cache.rs  open files and prebuilt response heads
├── static.rs      files, conditionals, single ranges, SPA fallback
├── proxy.rs       pooled HTTP/1.1 upstreams, retries, timeouts
├── tls.rs         certificate loading, cert/key validation, SNI selection
├── logger.rs      bounded-queue JSON/text logging
└── metrics.rs     lock-free counters
```

</details>

More detail: [docs/architecture.md](docs/architecture.md).

## Documentation

| Guide | Contents |
| --- | --- |
| [Quick start](docs/quickstart.md) | Static site, proxy, HTTPS, troubleshooting |
| [Configuration guide](docs/configuration.md) | How each setting behaves |
| [Configuration reference](NERO_Config_Reference.md) | Every option, type, and default |
| [Deployment](docs/deployment.md) | systemd, containers, hardening |
| [Architecture](docs/architecture.md) | Modules and request lifecycle |
| [Benchmarks](bench/README.md) | Method and how to reproduce |
| [Product requirements](NERO_PRD.md) and [technical design](NERO_Technical_Design.md) | Goals and design decisions |

## Build and test

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

[CI](.github/workflows/ci.yml) runs these on x86_64 and ARM64, and also checks
Rust 1.85, licenses, and known vulnerabilities.

To install the server:

```bash
sudo install -Dm755 target/release/nero /usr/local/bin/nero
```

A hardened [systemd unit](deploy/nero.service) and a
[Dockerfile](deploy/Dockerfile) are included. After editing the
configuration, run `nero check` and then `systemctl reload nero`.

## Roadmap

| Version | Scope |
| --- | --- |
| **0.1.0** | HTTP/1.1, static files, reverse proxy, TLS, gzip, rate limiting, reload on `SIGHUP`, logging, monitoring |
| **0.2.0** | Load balancing and health checks, HTTP/2, WebSocket, upstream TLS |
| **Later** | Response caching, Brotli, multi-range responses, `io_uring`, `openat2` |

## Security

Please report vulnerabilities privately, as described in
[SECURITY.md](SECURITY.md), not in a public issue.

## License

[MIT](LICENSE)
