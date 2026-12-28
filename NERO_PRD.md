# NERO — Product Requirements Document

| Field | Value |
| --- | --- |
| Project Name | NERO |
| Product Type | High-Performance Web Server Engine |
| PRD Version | 0.3.0 |
| Status | Draft, pending review |
| Primary Language | Rust |
| Target Platforms | Linux (x86_64, ARM64) |
| License | MIT |

## Document Set

| Document | Answers |
| --- | --- |
| `NERO_PRD.md` (this file) | What NERO does, for whom, and when it is ready |
| `NERO_Technical_Design.md` | How NERO is built, tested, and benchmarked |
| `NERO_Config_Reference.md` | Every `nero.toml` option, default, and validation rule |

> Numeric targets and defaults are **proposals** until confirmed by the project owner and validated by benchmarks.

## Version History

| Version | Changes |
| --- | --- |
| 0.1.0 | Initial specification |
| 0.2.0 | Requirement IDs, priorities, targets, security, testing, and release criteria |
| 0.3.0 | MIT license; split into three documents; added response headers, SPA fallback, per-route limits, client IP handling, unknown-host rejection; added redirects, rate limiting, and HTTP/2 for 0.2.0 |

---

## 1. Product Overview

NERO is a high-performance web server engine written in Rust. It serves static files, acts as a reverse proxy, and terminates TLS, all controlled by one central configuration file.

It is inspired by production-grade servers such as NGINX but does not aim for feature parity. It aims to do a small set of things efficiently and predictably.

**Positioning:** a small, safe, easy-to-configure server for self-hosted and small-to-medium production deployments.

### 1.1 Core Principles

- **Performance first:** minimize per-request overhead and maximize throughput.
- **Low resource consumption:** keep memory and CPU usage low and bounded.
- **Centralized configuration:** one configuration system controls all behavior.
- **Simplicity:** avoid unnecessary complexity and dependencies.
- **Modularity:** let components evolve and be tested separately.
- **Reliability:** behave predictably under concurrency, overload, and failure.

When principles conflict, decide in this order: security, protocol correctness, reliability, performance, simplicity, feature breadth.

## 2. Goals and Non-Goals

### 2.1 Goals

| ID | Goal | How it is measured |
| --- | --- | --- |
| G1 | High throughput with low latency | RPS and p99 against NGINX and Caddy |
| G2 | Low and bounded memory | Idle RSS, memory per connection, soak test |
| G3 | Efficient concurrency | 10,000 concurrent connections without errors |
| G4 | Optimized static serving | Static file benchmarks |
| G5 | Reliable reverse proxying | Proxy benchmarks and failure tests |
| G6 | Simple configuration | A working static site in 10 lines of TOML or fewer |
| G7 | Lightweight statistics | Less than 2% throughput difference with monitoring on or off |
| G8 | Maintainable codebase | CI gates, module boundaries, documentation |
| G9 | Long-running production use | 72-hour soak test with stable memory |

### 2.2 Non-Goals

- Web Application Firewall (WAF).
- Response caching in releases 0.1.0 and 0.2.0, and distributed caching at any stage.
- Distributed tracing and advanced observability.
- Graphical management dashboard.
- Dynamic scripting engines and third-party plugins.
- HTTP/3 and QUIC.
- Custom HTTP protocol implementation.
- Web application runtime features, including FastCGI and PHP.
- Automatic certificate issuance (ACME).
- Regular-expression routing and directory listing.
- Non-Linux platforms.

## 3. Users and Use Cases

**Target users:** backend developers, DevOps engineers, system administrators, infrastructure developers, self-hosting enthusiasts, and developers building lightweight hosting environments.

| ID | As a… | I want to… | So that… |
| --- | --- | --- | --- |
| UC1 | self-hoster | serve a static website over HTTPS | I can publish it with minimal setup |
| UC2 | frontend developer | deploy a single-page application | deep links work after a page refresh |
| UC3 | backend developer | put NERO in front of my API | TLS and timeouts are handled outside my app |
| UC4 | DevOps engineer | balance traffic across instances | one failed instance does not cause an outage |
| UC5 | system administrator | validate configuration before applying it | a typo never takes the server down |
| UC6 | operator | check health and basic counters | I can monitor without extra services |
| UC7 | hosting builder | run several domains on one server | each has its own root and certificate |

## 4. Priorities

- **P0:** MVP, release 0.1.0.
- **P1:** release 0.2.0.
- **P2:** future, not scheduled.

A requirement is complete only when it has automated tests and user documentation.

## 5. Functional Requirements

### 5.1 HTTP Server

| ID | Requirement | Priority |
| --- | --- | --- |
| HTTP-01 | Serve HTTP/1.1 and accept HTTP/1.0 requests | P0 |
| HTTP-02 | Persistent connections with an idle timeout | P0 |
| HTTP-03 | Asynchronous processing of concurrent connections | P0 |
| HTTP-04 | Configurable header-read, body-read, write, and idle timeouts | P0 |
| HTTP-05 | Limits on body size, header size, header count, and connections | P0 |
| HTTP-06 | Graceful shutdown with a deadline | P0 |
| HTTP-07 | Correct status codes and safe error pages | P0 |
| HTTP-08 | Reject ambiguous message framing | P0 |
| HTTP-09 | Support `HEAD` and `Expect: 100-continue` | P0 |
| HTTP-10 | Determine the real client IP from trusted proxies only | P0 |
| HTTP-11 | HTTP/2 over TLS, negotiated by ALPN | P1 |

**Acceptance criteria**

- On `SIGTERM` or `SIGINT`, NERO stops accepting connections, finishes in-flight requests, and exits by the deadline.
- A client that sends headers too slowly is disconnected.
- A request with both `Content-Length` and `Transfer-Encoding`, or conflicting lengths, gets `400` and the connection closes.
- An oversized body gets `413` without being buffered in full.
- A forged `X-Forwarded-For` from an untrusted client does not change its logged or filtered IP.
- HTTP/2 enforces stream limits and withstands rapid stream reset abuse.

### 5.2 Routing and Virtual Hosts

| ID | Requirement | Priority |
| --- | --- | --- |
| RT-01 | Multiple server blocks and listen addresses, IPv4 and IPv6 | P0 |
| RT-02 | Select a server block by host name, and by SNI for TLS | P0 |
| RT-03 | Match routes by path prefix; the longest match wins | P0 |
| RT-04 | Each route has exactly one action | P0 |
| RT-05 | Redirect HTTP to HTTPS per server block | P0 |
| RT-06 | Use a default server or reject unknown hosts | P0 |
| RT-07 | Per-route body limit and timeouts | P0 |
| RT-08 | Redirect action, for example `www` to the apex domain | P1 |
| RT-09 | Exact-path and wildcard-host matching | P1 |

**Acceptance criteria**

- `/api` matches `/api` and `/api/users`, but not `/apix`.
- An upload route can allow 50 MiB while other routes stay at 1 MiB.
- With rejection enabled, a request for an unknown host never reaches any route.

### 5.3 Response Headers

| ID | Requirement | Priority |
| --- | --- | --- |
| HDR-01 | Set or remove response headers per server block and per route | P0 |
| HDR-02 | Block changes to framing and hop-by-hop headers | P0 |

Typical uses are `Cache-Control`, `Strict-Transport-Security`, and other security headers. Route settings override server settings for the same header.

### 5.4 Static File Serving

| ID | Requirement | Priority |
| --- | --- | --- |
| ST-01 | Serve files from a document root per route | P0 |
| ST-02 | MIME detection with configurable overrides | P0 |
| ST-03 | Directory index files | P0 |
| ST-04 | Single byte ranges and `If-Range` | P0 |
| ST-05 | Conditional requests with `ETag` and `Last-Modified` | P0 |
| ST-06 | Prevent path traversal, including encoded and symlink escapes | P0 |
| ST-07 | Access rules by path pattern and client IP | P0 |
| ST-08 | Stream large files with bounded buffers | P0 |
| ST-09 | SPA fallback file for unknown paths | P0 |
| ST-10 | Serve precompressed `.gz` files | P1 |
| ST-11 | Custom error pages | P1 |
| ST-12 | Multiple byte ranges in one response | P2 |

**Acceptance criteria**

- Traversal attempts (`/../`, encoded and double-encoded forms, NUL bytes) never expose files outside the root.
- With SPA fallback on, a browser request for `/dashboard` returns `index.html`, while a missing script or image returns `404`.
- Serving a 1 GB file does not increase memory in proportion to its size.
- Dotfiles are denied by default, except under `/.well-known/`.

### 5.5 Reverse Proxy

| ID | Requirement | Priority |
| --- | --- | --- |
| PX-01 | Forward requests to HTTP/1.1 upstreams | P0 |
| PX-02 | Named upstreams referenced by routes | P0 |
| PX-03 | Stream bodies in both directions with backpressure | P0 |
| PX-04 | Connect, response, and idle timeouts | P0 |
| PX-05 | Send `X-Forwarded-For`, `-Proto`, and `-Host` | P0 |
| PX-06 | Remove hop-by-hop headers in both directions | P0 |
| PX-07 | Reuse upstream connections | P0 |
| PX-08 | Bounded, safe retries | P0 |
| PX-09 | Path-prefix stripping and request header overrides | P1 |
| PX-10 | WebSocket and Upgrade forwarding | P1 |
| PX-11 | TLS to upstreams | P1 |

**Acceptance criteria:** connection failures return `502`, no healthy target returns `503`, and upstream timeouts return `504`. Non-idempotent requests are never retried.

### 5.6 Load Balancing and Health Checks

The MVP supports one target per upstream.

| ID | Requirement | Priority |
| --- | --- | --- |
| LB-01 | Round Robin across targets | P1 |
| LB-02 | Passive health checks | P1 |
| LB-03 | Active health checks | P1 |
| LB-04 | Per-target connection limits | P1 |
| LB-05 | Weighted Round Robin | P2 |
| LB-06 | Least Connections | P2 |

**Acceptance criteria:** when one of two targets stops, traffic moves to the healthy target. The stopped target returns after it recovers.

### 5.7 Rate Limiting

| ID | Requirement | Priority |
| --- | --- | --- |
| RL-01 | Per-client-IP request rate limit on a route | P1 |
| RL-02 | Reply `429` with `Retry-After` when exceeded | P1 |
| RL-03 | Bounded memory for client tracking | P1 |

Limits apply to one NERO instance; they are not shared between instances.

### 5.8 TLS / HTTPS

| ID | Requirement | Priority |
| --- | --- | --- |
| TLS-01 | TLS 1.2 and 1.3 only | P0 |
| TLS-02 | PEM certificate chains and private keys | P0 |
| TLS-03 | Separate certificates per server block, selected by SNI | P0 |
| TLS-04 | Secure default cipher and protocol settings | P0 |
| TLS-05 | Configurable minimum version and handshake timeout | P0 |
| TLS-06 | Fail startup on a certificate and key mismatch | P0 |
| TLS-07 | Reload certificates without restart | P1 |
| TLS-08 | Warn before certificate expiry | P1 |

### 5.9 Compression

| ID | Requirement | Priority |
| --- | --- | --- |
| CMP-01 | Gzip when the client accepts it | P1 |
| CMP-02 | Configurable minimum size, level, and content types | P1 |
| CMP-03 | Skip compressed formats, range responses, and encoded responses | P1 |
| CMP-04 | Brotli | P2 |

### 5.10 Configuration and Operations

| ID | Requirement | Priority |
| --- | --- | --- |
| CFG-01 | One central TOML file controls all behavior | P0 |
| CFG-02 | Validate everything before startup | P0 |
| CFG-03 | Errors state the location, problem, and suggested fix | P0 |
| CFG-04 | Unknown keys are errors | P0 |
| CFG-05 | No configuration reads during request processing | P0 |
| CFG-06 | Reload on `SIGHUP` without dropping active connections | P1 |
| OPS-01 | Commands `nero run`, `nero check`, and `nero version` | P0 |
| OPS-02 | Sample systemd unit and container image | P1 |

**Acceptance criteria:** an invalid reload is rejected and the running configuration keeps serving.

### 5.11 Logging

| ID | Requirement | Priority |
| --- | --- | --- |
| LOG-01 | Structured text or JSON logs | P0 |
| LOG-02 | Configurable level; access log can be disabled | P0 |
| LOG-03 | Access log includes time, request ID, client IP, host, method, path, status, bytes, duration, and upstream | P0 |
| LOG-04 | Logging never blocks request processing | P0 |
| LOG-05 | Never log `Authorization`, `Cookie`, or private keys | P0 |

### 5.12 Monitoring

| ID | Requirement | Priority |
| --- | --- | --- |
| MON-01 | `GET /__internal/health` | P0 |
| MON-02 | `GET /__internal/stats` | P0 |
| MON-03 | Separate admin listener, on localhost by default, can be disabled | P0 |
| MON-04 | `GET /__internal/ready` | P1 |

Required metrics: requests received, responses sent, active connections, accepted connections, and failed requests.

### 5.13 Response Caching

A lightweight in-memory cache is **P2**. A future design must cover size limits, expiry, cache keys, bypass rules, and `Cache-Control`.

## 6. Performance Targets

Compared on identical hardware, configuration, and workload.

| Area | MVP target | Stretch target |
| --- | --- | --- |
| Small static file RPS | at least 70% of NGINX | at least 100% of NGINX |
| Proxy RPS | at least 70% of NGINX | at least 90% of NGINX |
| p99 latency at 70% of peak load | at most 1.5× NGINX | at most 1.1× NGINX |
| Idle memory (RSS) | at most 20 MB | at most 10 MB |
| Memory per idle plain Keep-Alive connection | at most 32 KiB | at most 16 KiB |
| Errors at 10,000 connections | 0 | 0 |
| Startup time | under 200 ms | under 50 ms |

Public performance claims must come from reproducible benchmarks.

## 7. Security Requirements

- Prevent directory traversal and request smuggling.
- Apply limits and timeouts to all client input.
- Use secure TLS defaults.
- Trust forwarded headers only from configured proxies.
- Never expose internal paths, addresses, or stack traces in errors.
- Keep monitoring endpoints private by default.
- Run as a non-root user.
- Avoid `unsafe` Rust unless necessary, documented, and reviewed.
- Audit dependencies and publish a vulnerability disclosure process.

## 8. Roadmap

| Phase | Scope | Exit criteria |
| --- | --- | --- |
| 1. Core | Project setup, CI, HTTP server, configuration, `nero check`, routing, limits, logging, shutdown, benchmark harness | Serves requests, shuts down cleanly, has baseline results |
| 2. Static | Files, MIME, index, conditional and range requests, SPA fallback, access rules, response headers | Traversal tests pass; large-file memory is bounded |
| 3. Proxy | Streaming proxy, connection reuse, timeouts, forwarding headers, client IP, retries | Failure tests return correct status codes |
| 4. TLS and monitoring | HTTPS, SNI, redirect, counters, admin endpoints | TLS tests pass; monitoring overhead below 2% |
| 5. MVP release | Profiling, load, soak, fuzz and security tests, documentation | All release criteria pass |
| 6a. Release 0.2.0, operations | Reload, load balancing, health checks, redirect action, rate limiting | Failover and reload tests pass |
| 6b. Release 0.2.0, protocols | HTTP/2, WebSocket, upstream TLS, Gzip, precompressed files | Conformance and abuse tests pass |

**Future:** HTTP/3, response caching, Brotli, advanced load balancing, ACME, and more observability integrations.

## 9. MVP and Release Criteria

### 9.1 MVP Scope (0.1.0)

All P0 requirements:

1. Asynchronous HTTP/1.1 server with limits, timeouts, and graceful shutdown.
2. Validated TOML configuration and CLI.
3. Routing, virtual hosts, per-route limits, and response headers.
4. Static file serving, including SPA fallback and access rules.
5. Reverse proxy with one target per upstream.
6. HTTPS.
7. Health endpoint, statistics, and logging.
8. Reproducible benchmarks.

### 9.2 Release Criteria

- [ ] All P0 requirements have passing tests.
- [ ] Performance targets are met, or deviations are documented and accepted.
- [ ] No known high-severity security issues.
- [ ] 72-hour soak test passes.
- [ ] Both target architectures build and pass tests.
- [ ] Quick start, configuration reference, and deployment guide are published.
- [ ] `LICENSE` (MIT) is in the repository and `Cargo.toml` sets `license = "MIT"`.
- [ ] Dependency licenses are checked for compatibility.

## 10. Success Criteria

- Static files and proxied requests are served reliably.
- Concurrent load does not cause uncontrolled resource growth.
- Configuration is straightforward and predictable.
- Monitoring overhead is negligible.
- Functional and security tests pass.
- Performance is measurable against established alternatives.
- Memory and CPU stay stable under sustained load.

## 11. Risks

| Risk | Mitigation |
| --- | --- |
| Performance well below NGINX | Benchmark from Phase 1 and profile each phase |
| Zero-copy transfer is hard with Hyper and userspace TLS | Ship buffered streaming first |
| Scope creep, especially in 0.2.0 | Enforce priorities; release 6a and 6b separately if needed |
| Security flaws in protocol handling | Conformance tests and fuzzing |
| HTTP/2 adds complexity and attack surface | Keep it out of the MVP; set strict stream limits |

## 12. Open Product Decisions

| Decision | Note |
| --- | --- |
| Performance targets | Confirm after the Phase 1 baseline |
| Copyright holder in `LICENSE` | Name of the person or organization |
| Minimum Linux kernel | Affects the path resolution design |

## 13. License

NERO is released under the **MIT License**. The full text is in `LICENSE`. Contributions are accepted under the same license.

## 14. Project Philosophy

**Fast by design. Lightweight by default. Flexible by architecture.**

Every feature must justify its resource cost and complexity. Performance work follows profiling and benchmarks, not assumptions. NERO grows deliberately and keeps its core request path simple, efficient, and maintainable.
