# NERO

**A small, fast, predictable web server engine: static files, reverse proxying, and TLS termination controlled by one TOML file.**

NERO is written in Rust and inspired by production servers such as NGINX, but it does not aim for feature parity. It aims to do a small set of things efficiently and predictably, for self-hosted and small-to-medium deployments. When goals conflict, NERO prefers security, protocol correctness, reliability, performance, simplicity, and then feature breadth.

This is **version 0.1.0**, the MVP. All P0 requirements from the [Product Requirements Document](NERO_PRD.md) are implemented and covered by tests. P1 features belong to 0.2.0 and are not available yet; the configuration validator rejects them with an explicit "not supported in 0.1.0" error.

## Features in 0.1.0

- **HTTP/1.1 server** — persistent connections with an idle timeout, asynchronous concurrent connections, graceful shutdown on `SIGTERM`/`SIGINT`, per-connection and per-route limits, configurable header-read, body-read, write, keep-alive, and TLS-handshake timeouts. `HEAD` and `Expect: 100-continue` are supported. Ambiguous request framing (for example `Content-Length` together with `Transfer-Encoding`) is rejected with `400` and the connection closes.
- **Routing and virtual hosts** — multiple server blocks and listeners (IPv4 and IPv6), host-based selection, longest path-prefix routing on segment boundaries, one action per route (`root` or `proxy`), per-route body limit and timeouts, HTTP-to-HTTPS redirect per server block, and `http.unknown_host = "default" | "reject"`.
- **Response headers** — set and remove headers per server block and per route. Server headers apply to every response including errors; route headers override server headers for the same name. Framing and hop-by-hop headers cannot be changed.
- **Static files** — bounded-buffer streaming (64 KiB chunks), MIME detection with overrides, index files, single byte ranges with `If-Range`, `ETag`/`Last-Modified` and conditional requests, path traversal and symlink-escape prevention, dotfile denial (except `/.well-known/`), `deny_paths`, CIDR allow/deny rules, and SPA fallback for HTML navigations.
- **Reverse proxy** — HTTP/1.1 upstreams with streaming bodies in both directions, connection reuse, connect/response/idle timeouts, `X-Forwarded-For`/`-Proto`/`-Host` rebuilt from trusted values, original `Host` preserved, hop-by-hop headers removed, and bounded retries of idempotent requests with provably empty bodies. One target per upstream in 0.1.0.
- **TLS** — TLS 1.2 and 1.3 only (configurable minimum), PEM certificate chains and private keys, per-server-block certificates selected by SNI, ALPN advertising only `http/1.1`, certificate/key mismatch fails startup, and a handshake timeout. Unknown SNI follows `http.unknown_host`; a `Host` header that does not match the SNI-selected server block returns `421`.
- **Configuration and CLI** — one TOML file, full validation before startup, unknown keys are errors, and every error reports a location, the problem, and a suggested fix. Commands: `nero run`, `nero check`, `nero version`. There is no reload in 0.1.0.
- **Logging** — structured JSON (default) or text to stdout through a bounded queue (4096 records) and a dedicated writer thread; records are dropped and counted if the queue fills. Access logs can be disabled; `Authorization` and `Cookie` are never logged.
- **Monitoring** — a separate admin listener (default `127.0.0.1:9090`, can be disabled) serving `GET /__internal/health` and `GET /__internal/stats`. Admin requests are not counted in the metrics.

### Deferred to 0.2.0 (P1) and later

There is **no** configuration reload (`SIGHUP` is not handled and terminates the process by default), **no** HTTP/2, **no** compression, **no** WebSocket/Upgrade forwarding, **no** rate limiting, **no** load balancing or health checks (one target per upstream), **no** response caching, and **no** redirect route action, prefix stripping, proxy request-header overrides, precompressed files, custom error pages, or wildcard/exact host matching. See the [configuration guide](docs/configuration.md#what-010-rejects) for the exact set of options that are rejected and the [PRD](NERO_PRD.md) for the full roadmap.

## Quick start

Requirements: Linux and Rust **1.85 or newer** (the MSRV declared in `Cargo.toml` and checked by the CI MSRV job).

```bash
# 1. Build the server (a few minutes the first time).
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

`root = "site"` is resolved relative to the directory containing `nero.toml`, not the current directory, so the server can be started from anywhere. The config above is 9 lines; adapt `listen` and `root` for your machine.

## CLI

```text
nero run    [-c, --config <PATH>]   Start the server (default: nero.toml)
nero check  [-c, --config <PATH>]   Validate the configuration and exit 0/1
nero version                        Print "nero 0.1.0"
```

`nero check` prints `configuration OK: <path>` on stdout and exits 0, or writes the error (and its `fix:`) to stderr and exits 1. Warnings (for example a non-loopback admin address or a private key readable by group/others) are printed on stderr and do not fail the check. `nero run` logs to stdout and exits non-zero if the configuration is invalid or a listener cannot bind.

## Documentation

- [docs/quickstart.md](docs/quickstart.md) — static site, reverse proxy, HTTPS (with test fixtures or generated certificates), CLI, troubleshooting, systemd hint.
- [docs/configuration.md](docs/configuration.md) — implementation-accurate configuration guide: path resolution, validation, access rules, header semantics, upstream restrictions, static mapping, logging/monitoring behavior, and 0.1.0 clarifications.
- [NERO_Config_Reference.md](NERO_Config_Reference.md) — the full option reference (authoritative table of keys, defaults, and priorities).
- [docs/deployment.md](docs/deployment.md) — running NERO under systemd and in a container, with the sample [deploy/nero.service](deploy/nero.service) and [deploy/Dockerfile](deploy/Dockerfile).
- [docs/architecture.md](docs/architecture.md) — module map and request lifecycle for contributors.
- [bench/README.md](bench/README.md) and [bench/RESULTS.md](bench/RESULTS.md) — benchmark methodology, the local baseline, and the instabox run comparing NERO with NGINX and Caddy.
- Specification: [NERO_PRD.md](NERO_PRD.md), [NERO_Technical_Design.md](NERO_Technical_Design.md), [NERO_Config_Reference.md](NERO_Config_Reference.md).

## Testing

```bash
cargo test                  # unit tests + integration tests (CLI, HTTP, proxy, static, TLS, observability)
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

The suite currently contains 120 library unit tests and integration tests for CLI (5), HTTP (11), observability (8), proxy (11), static routes (19), and TLS/HTTPS (13), for 187 tests in total. Add `--offline` to cargo commands when the dependency cache is already populated. CI runs the same checks on x86_64 and ARM64, checks the 1.85 MSRV, and runs `cargo deny` and `cargo audit` (see [.github/workflows/ci.yml](.github/workflows/ci.yml) and [deny.toml](deny.toml)).

## Benchmarks

```bash
bench/run.sh                    # small/medium/large static + reverse proxy, 5 runs x 5 s, 64 connections
OFFLINE=1 bench/run.sh          # same, using the local crate cache (no network)
SOAK_DURATION=60s bench/soak.sh # short smoke of the soak harness
bench/soak.sh                   # full 72-hour soak (not yet run; see bench/RESULTS.md)
```

`bench/run.sh` builds the release binaries, starts NERO and a second NERO instance as the proxy upstream, and measures with the in-repo [nero-bench](src/bin/nero-bench.rs) load generator. It writes raw JSON, `summary.json`/`summary.tsv`, system information, startup time, and RSS into `bench/results/<timestamp>/` (with `bench/results/latest` pointing at the newest run; raw results are ignored by Git). The numbers in [bench/RESULTS.md](bench/RESULTS.md) are from one machine running both client and server, with logging disabled; read the caveats there before quoting them.

## Repository layout

```text
src/                     library modules: cli, config, model, server, http_util,
                         static, proxy, tls, timeout_io, logger, metrics
src/main.rs              nero binary entry point
src/bin/nero-bench.rs    in-repo keep-alive HTTP/1.1 load generator
tests/                   integration tests and TLS fixtures
bench/                   run.sh, soak.sh, README.md, RESULTS.md, nginx.conf, Caddyfile
deploy/                  systemd unit and multi-stage Dockerfile
docs/                    quickstart, configuration, deployment, architecture
.github/workflows/       CI (test matrix, MSRV, dependency audit/licenses)
NERO_*.md                PRD, technical design, and configuration reference
Cargo.toml, Cargo.lock   package metadata, dependencies (version 0.1.0, MIT)
deny.toml                cargo-deny policy (licenses, sources, advisories)
```

## License

NERO is released under the **MIT License**; see [LICENSE](LICENSE). `Cargo.toml` declares `license = "MIT"` and version `0.1.0`. Copyright (c) 2026 NERO contributors. Contributions are accepted under the same license.

## Status and known limitations of 0.1.0

- Only P0 features are implemented. P1 options are rejected at validation time; there is no silent fallback or partial support. See [docs/configuration.md](docs/configuration.md#what-010-rejects).
- Static files are streamed through a 64 KiB buffer. There is no `sendfile` or `io_uring` path yet, and TLS writes are userspace TLS.
- Path containment uses canonicalization (`fs::canonicalize`) at lookup time; an `openat2`/`RESOLVE_BENEATH`-based design is planned. Traversal and symlink-escape tests pass against the current implementation.
- Upstream targets must be literal `IP:port` (`SocketAddr`), not host names. Exactly one target per upstream is allowed.
- The admin listener defaults to loopback. Binding it to a non-loopback address succeeds with a warning and exposes unauthenticated metrics; use a firewall or keep it on loopback.
- The 72-hour soak test has **not** been run yet. A reproducible soak harness is included (`bench/soak.sh`); a 20 s smoke run PASSed on both the local host and the instabox VM, and the results are recorded in [bench/RESULTS.md](bench/RESULTS.md).
- NGINX/Caddy comparison and a 10,000-connection run were done on a dedicated instabox Linux VM (4 vCPU AMD EPYC, 8 GiB): NERO reached **99-100% of Caddy** and **23-28% of NGINX** on static files (buffered 64 KiB streaming vs NGINX sendfile), and **1.9-2.8x** NGINX/Caddy on the 1 KiB keep-alive proxy; 10,000 concurrent connections had **0 errors**. The full table is in [bench/RESULTS.md](bench/RESULTS.md).
- ARM64 is built and tested in CI only; all benchmark numbers above were measured on x86_64.
