# NERO configuration guide (0.1.0)

This guide explains how NERO 0.1.0 actually interprets its configuration. It complements [NERO_Config_Reference.md](../NERO_Config_Reference.md), which remains the authoritative table of every option, its type, default value, and priority; this document does not repeat that table. Where the reference describes a future feature (P1/P2), this guide states what 0.1.0 does instead.

- [Loading and path resolution](#loading-and-path-resolution)
- [Validation, errors, and warnings](#validation-errors-and-warnings)
- [What 0.1.0 rejects](#what-010-rejects)
- [Listeners, virtual hosts, and TLS](#listeners-virtual-hosts-and-tls)
- [Request routing and static path mapping](#request-routing-and-static-path-mapping)
- [Access rules](#access-rules)
- [Response headers](#response-headers)
- [Reverse proxy](#reverse-proxy)
- [Limits, timeouts, and request bodies](#limits-timeouts-and-request-bodies)
- [Logging](#logging)
- [Monitoring](#monitoring)
- [Worked examples](#worked-examples)
- [Clarifications not in the reference](#clarifications-not-in-the-reference)

## Loading and path resolution

- NERO reads exactly one TOML file, `nero.toml` by default or the path given with `-c/--config`. There are no includes and no per-directory files. The configuration path itself is resolved against the current working directory.
- `root` (on static routes), `tls.cert`, and `tls.key` are resolved against the **directory containing the configuration file** when they are relative; absolute paths are used as-is. They are not resolved against the process working directory. A config in `/etc/nero/nero.toml` with `root = "www"` serves `/etc/nero/www`.
- `root` is canonicalized when the file is loaded: symlinks are followed, `.` and `..` are collapsed, and the resulting absolute path is what file lookups are checked against. The directory must exist, be a directory, and be readable and traversable by the NERO user at load time. `nero check` performs the same filesystem checks as `nero run`.
- `tls.cert` and `tls.key` are read and parsed during loading (by both `check` and `run`). A missing or unreadable file, invalid PEM, or a certificate/key mismatch fails the load.
- The validated configuration is an immutable snapshot. NERO reads the file at startup and again on `SIGHUP`; see [Reload](#reload). `nero check` only validates a file; it does not signal a running server.

## Validation, errors, and warnings

Validation happens before any listener is bound. Errors are printed as:

```text
error: <location>: <problem>
  fix: <suggestion>
```

`<location>` is a TOML line:column (for example `nero.toml:12:5`) for syntax and type errors, or a configuration path (for example `servers[0].routes[1].root`) for semantic errors. Unknown keys, unknown tables, and misspelled options are errors (`deny_unknown_fields`), not warnings. The parser collects full details in the reference; the implementation additionally enforces:

- `config_version` is required and must be `1`. Any other value is rejected with a message that names the supported version.
- Durations (`ms`, `s`, `m`, `h`) and sizes (`B`, `KiB`, `MiB`, `GiB`) must be whole numbers with a recognized unit and must be greater than zero. Fractions and bare numbers are invalid.
- Durations: `runtime.shutdown_timeout`, `timeouts.header_read`, `timeouts.body_read`, `timeouts.write`, `timeouts.keep_alive_idle`, `timeouts.tls_handshake`, upstream `connect_timeout`/`response_timeout`/`idle_timeout`, route `body_read_timeout`/`response_timeout`.
- Sizes: `limits.max_header_bytes`, `limits.max_body_size`, route `max_body_size`.
- Counts: `limits.max_connections` and `limits.max_headers` must be at least 1; `upstreams.max_retries` and `upstreams.max_idle_connections` may be 0; `runtime.worker_threads` is `"auto"` or an integer of at least 1.
- Addresses (`servers[].listen[]`, `admin.listen`, `upstreams[].targets[]`) are parsed as literal `SocketAddr` values: IPv4 `a.b.c.d:port` or IPv6 `[addr]:port`. Host names are never resolved. An upstream target with port 0 is rejected; a listener may use port 0 to request an ephemeral port (useful in tests, reported in the startup log).
- `server_names` entries are lowercased and must be valid host names: labels of ASCII letters, digits, and hyphens, at most 253 characters total and 63 per label, no leading/trailing dot or hyphen, no consecutive dots. Wildcards are rejected (see below). Empty lists and duplicate names are rejected; a name may not appear in two server blocks that share a listener address.
- A server block needs non-empty `listen` and `server_names`. It may legitimately have no routes (requests to it then get `404`, except that `redirect_to_https` still applies). Routes need `path_prefix`; exactly one of `root` or `proxy`; a `proxy` must name a defined upstream; duplicate `path_prefix` values within one server block are rejected. `path_prefix` must start with `/` and must not contain `?`, `#`, or NUL; trailing slashes are stripped (so `/api/` and `/api` are the same prefix), except for `/`.
- `index` entries must be plain file names (no `/`, `\`, or `..`); the default is `["index.html"]`. `fallback` must start with `/` and must not contain `..`, NUL, `?`, `#`, or `\`. `deny_paths` patterns and CIDR values are validated; invalid CIDRs are errors.
- `headers.set` names must be valid HTTP header names and values must be visible ASCII without control characters; `headers.remove` names must be valid header names. Both are subject to the blocked-header rules in [Response headers](#response-headers).
- `compression` and `http2` tables, and the P1 fields listed below, are rejected before other validation.
- `logging.level` and `logging.format` are matched case-insensitively; `http.unknown_host` accepts `"default"` or `"reject"` case-insensitively.
- `http.mime_types` keys are lowercased and may optionally include a leading dot (it is stripped); keys may only use letters, digits, `+`, `-`, and `_`. Duplicate keys after normalization are errors. Values must be non-empty and contain no control characters.
- TLS: `tls.cert` and `tls.key` are both required when `[servers.tls]` is present; `tls.min_version` must be `"1.2"` or `"1.3"` (default `"1.2"`). The leaf certificate's public key is compared with the private key. An expired or not-yet-valid certificate is **not** rejected or warned about in 0.1.0; that is a P1 warning feature.
- At least one certificate chain entry and a supported private key (PKCS#8, PKCS#1, or SEC1 PEM) must be present. The chain is sent as provided; put intermediate certificates after the leaf.
- `redirect_to_https = true` together with `[servers.tls]` on the same server block is rejected. Use separate HTTP and HTTPS server blocks; NERO never serves TLS and plain HTTP on the same listener address.

Warnings are printed on stderr by both `nero check` and `nero run`, and are additionally logged as `config.warning` records by `nero run` (even if the log level would filter them). They do not change the exit code:

- `admin.listen` is not a loopback address. The admin endpoints are unauthenticated; keep the listener on `127.0.0.1`/`::1` unless you have another access-control layer.
- A TLS private key file is readable by group or others (Unix mode bits `0o044`). Fix with `chmod 600`.

Related runtime limits that are not config warnings: the accept backlog is 1024; a low file-descriptor limit can cause accept failures, which are logged as `accept.fd_exhausted` with a brief backoff. Set a higher `LimitNOFILE` in your service manager.

## Reload

`kill -HUP <pid>` (or `systemctl reload nero`) makes NERO read the file again.

- The new file goes through the same checks as at startup, including document roots, certificates, and new listen addresses. If anything fails, NERO logs `config.reload_failed` with the reason, prints it to stderr, and keeps running with the old configuration.
- On success NERO logs `config.reloaded`. Client connections stay open: a request that is being served finishes with the old configuration, and the next request on the same connection uses the new one. Certificates are read again and used for new handshakes.
- Listen addresses can be added and removed. A removed address stops accepting, its requests finish within `runtime.shutdown_timeout`, and its idle connections close. The admin address can change too. An address that overlaps one in use, such as `127.0.0.1:80` while `0.0.0.0:80` is open, cannot be bound, so that change needs a restart.
- A connection the new configuration cannot serve (its TLS host name was removed, or its address switched between HTTP and HTTPS) gets one more answer from the old configuration with `Connection: close`.
- Routes whose `rate_limit` did not change keep their buckets, so a reload does not hand out new bursts. Metrics continue.
- `runtime.worker_threads` needs a restart; NERO logs `config.restart_required`. Header limits and connection timeouts of a connection that is already on the general path stay as they were.

## What 0.1.0 rejects

The following options are P1 (0.2.0) features. Their presence is a validation error of the form `option \`<name>\` is not supported in 0.1.0 (planned for 0.2.0)` at the location shown, with a `fix:` telling you to remove it. They are rejected before other validation, so a configuration that uses them never starts.

| Where | Option | 0.1.0 behavior |
| --- | --- | --- |
| top level | `[http2]` (any content) | rejected as `http2` |
| `[[upstreams]]` | `strategy`, `max_connections_per_target`, `max_failures`, `fail_timeout`, `health_check` | rejected at `upstreams[i].<field>` |
| `[[upstreams]]` | `targets` with more than one entry | rejected: `multiple upstream targets are not supported in 0.1.0` |
| `[[servers]]` | `server_names` containing `*` | rejected: `wildcard server name ... is not supported in 0.1.0` |
| `[[servers.routes]]` | `redirect`, `strip_prefix`, `proxy_headers`, `precompressed` | rejected at `servers[i].routes[j].<field>` |

What this means in practice:

- No Brotli, no HTTP/2 and no `h2` ALPN (`http2.*`).
- No certificate expiry warning.
- No load balancing, failover, passive/active health checks, or per-target connection limits. Each upstream has exactly one target.
- No redirect route action. The only redirect is HTTP-to-HTTPS via `redirect_to_https` on a server block.
- No `strip_prefix` or `proxy_headers` on routes. Proxy requests forward the original path and query.
- No `precompressed` static files, no custom error pages, no wildcard or exact-path host matching, and no WebSocket/Upgrade forwarding. `Upgrade` is stripped on proxy requests and a `101 Switching Protocols` response from an upstream becomes `502`.
- No shared response cache (P2). There is no caching configuration.
- Options that do not appear in the reference are unknown keys and are rejected as such; for example there is no `tls.redirect`, `error_pages`, or `http.base_path` option.

## Listeners, virtual hosts, and TLS

- Each `[[servers]]` block lists one or more `listen` addresses. Blocks that share an address form one listener; all blocks on a listener must agree on whether TLS is configured and, if it is, on `tls.min_version`. Mixing TLS and non-TLS blocks or different minimum versions on one address is a validation error. Use separate addresses (for example 80 and 443) for HTTP and HTTPS.
- On each address, the first server block in configuration order is the **default server**. `Host` matching strips the port, lowercases the name, and looks for an exact `server_names` entry on that listener. IP literals such as `127.0.0.1` are valid names (the host-name validator allows digits and dots).
- A `Host` header is required for HTTP/1.1 requests; a missing or unparseable `Host` gets `400`. HTTP/1.0 requests without `Host` are handled by the default server (or the SNI-selected server on TLS).
- `http.unknown_host = "default"`: a host name that matches no block on the listening address goes to that listener's default server. `"reject"`: it gets `421 Misdirected Request`. On a TLS listener with `"reject"`, an unknown SNI name also fails the handshake.
- On a TLS listener, SNI selects the server block and its certificate. The default server is selected when SNI is absent, or when SNI is unknown and `unknown_host = "default"`. After the handshake, the request's `Host` must resolve to the same block that SNI selected; if it does not, NERO returns `421`. This is intentional: a certificate for `a.example` must not serve `b.example` requests. With no SNI, normal `Host` selection applies.
- TLS protocol versions are 1.2 and 1.3 only; `tls.min_version = "1.3"` removes 1.2. Cipher suites and other TLS defaults come from rustls with the ring provider. ALPN offers only `http/1.1`, so clients that also offer `h2` negotiate HTTP/1.1. There is no client-certificate authentication.
- The TLS handshake is bounded by `timeouts.tls_handshake` (default 10s). A failed or timed-out handshake closes the connection.
- `redirect_to_https` only affects requests that arrived over plain HTTP on that server block; a request for which a trusted proxy sent `X-Forwarded-Proto: https` counts as HTTPS and is not redirected. It is evaluated after host selection and path normalization but before route selection or access rules. The response is `308 Permanent Redirect` with `Content-Length: 0`; the `Location` is `https://` + the host name from the request's `Host` header (without its port) + `:https_port` when `https_port` is not 443 + the original path and query. `https_port` (default `443`) may only be set together with `redirect_to_https = true`. Server-level response headers still apply. It does not consult routes; the block may have none.

## Request routing and static path mapping

Request processing order for a request on a data listener:

1. The HTTP server parses the request head (header size/count limits apply) and NERO records the request metric, assigns a request ID, resolves the client IP, and reads `Host`.
2. The server block is selected as described above (`400`/`421` on failure).
3. Ambiguous framing is rejected with `400` and the connection closes.
4. The path is normalized once. It is percent-decoded exactly once; a NUL byte, malformed percent-encoding, or a non-absolute path gives `400`; a `..` segment (including encoded forms such as `%2e%2e`) gives `403`. `.` segments and repeated slashes are removed; a trailing slash is preserved. Routing, access rules, and file lookup all use this normalized value.
5. `redirect_to_https` is applied (`308`).
6. The route with the longest matching `path_prefix` wins. Matching is on segment boundaries: `/api` matches `/api`, `/api/`, and `/api/users`, but not `/apix`. If no route matches, the response is `404` and only server-level headers apply.
7. IP access rules for the route are checked (`403` on denial), then a declared `Content-Length` above the route's body limit (`413`).
8. The route action runs: static file serving or proxy forwarding.
9. Server-level response headers, then route-level headers, then the `Server` header are applied. `HEAD` responses keep headers and drop the body.

### Static routes

- Only `GET` and `HEAD` are served. Other methods return `405` with `Allow: GET, HEAD`. Before that, NERO drains/limits a request body on a static route so that an oversized chunked body is still reported as `413` and a slow body as `408`; for `GET`/`HEAD` the request body is not read.
- The route's `path_prefix` is stripped before the file lookup: with `path_prefix = "/assets"` and `root = "/var/www/example/assets"`, a request for `/assets/app.js` looks up `app.js` under that root. The prefix itself (`/assets`) maps to the directory root. (There is no way to disable this stripping for static routes; `strip_prefix` is the P1 proxy option.)
- The candidate path is resolved beneath the canonical `root`. Symlinks that stay inside the root work; a candidate that resolves outside the root (including through symlinks) is denied with `403`. Path containment is currently implemented with canonicalization; an `openat2`/`RESOLVE_BENEATH` design is planned but not in 0.1.0.
- A regular file is served with `Content-Type` from the built-in MIME table (plus `http.mime_types` overrides; unknown types are `application/octet-stream`), entity-tag/last-modified validators, `Accept-Ranges: bytes`, and `Content-Length`. Files are not loaded into memory as a whole, except files up to 64 KiB. On Linux, open files are cached and sent with `sendfile` (plain HTTP); a changed or replaced file is noticed within 1 ms, and a changed symlinked directory or `index` order within 1 second. Replace files atomically (write a new file, then rename): a file truncated in place while it is being sent ends that connection.
- A directory without a trailing slash gets a `301` redirect to the slash form (query preserved). A directory with a trailing slash tries each `index` entry in order and serves the first existing regular file. A directory with no index file has no listing: it returns `404` or the SPA fallback.
- Conditional requests: `If-None-Match` takes precedence over `If-Modified-Since` (a present `If-None-Match` suppresses the date check even if it cannot be parsed). A match returns `304` with `ETag` and `Last-Modified` and no body.
- Byte ranges: a single `bytes=` range returns `206` with `Content-Range` (or `416` when unsatisfiable); `If-Range` is honored. Multiple ranges are not implemented (P2): a multi-range request is served as a full `200` response. Ranges are ignored on conditional requests that already produced `304`.
- `deny_paths` is checked against the normalized request path before file resolution. A pattern containing `/` is matched against the whole path; a pattern without `/` is matched against every path segment (effectively the file name). Matching uses glob syntax with `*` (any sequence, including `/`) and `?` (one character); a match is `403`.
- Dotfiles are denied by default: any path segment that starts with `.` and is longer than one character gets `403`, except for `/.well-known` and everything below it. `allow_dotfiles = true` disables this check for the route. Index entries that are dotfiles are skipped while dotfiles are denied.
- SPA fallback: when a request is `GET` or `HEAD`, does **not** resolve to a file (missing path or directory without an index), the route has a `fallback`, and the request's `Accept` header includes `text/html`, NERO serves the fallback path from the route's root. Missing assets requested with a non-HTML `Accept` stay `404`. Denied paths and dotfiles stay denied; if the fallback file itself is missing, the result is `404`. The fallback is a path inside the same root (for example `/index.html`), not a URL.

`deny_paths`, dotfile handling, `index`, `fallback`, and `allow_dotfiles` only apply to static routes. `allow_ips`/`deny_ips`, `max_body_size`, body-read timeout, and headers apply to proxy routes too.

## Access rules

- Access rules are per route and evaluated in the core before the action. `deny_ips` is checked first: if the client IP matches any `deny_ips` CIDR, the request is `403` even if it also matches `allow_ips`. If `allow_ips` is non-empty, the client must match at least one entry; otherwise the request is `403`. With an empty `allow_ips` and no `deny_ips` match, every client is allowed.
- The client IP is the TCP peer address by default. If the peer address is contained in `http.trusted_proxies`, NERO reads all `X-Forwarded-For` header values as a chain, walks it from right to left, and uses the first address that is not itself a trusted proxy. If every entry is trusted, the leftmost entry is used; if no usable entry exists, the peer address is used. The `Forwarded` header is not used. IPv6 addresses are compared as addresses (no /64 grouping for access rules).
- The resolved client IP is used for access rules, logs, and the `X-Forwarded-For` header sent to upstreams. A forged `X-Forwarded-For` from a peer that is not in `trusted_proxies` is ignored.
- `deny_paths` and dotfile rules are separate file-path rules for static routes; see the previous section. A CIDR must be written with a prefix length, e.g. `"192.168.1.0/24"` or `"2001:db8::/32"`.

## Rate limits

```toml
[[servers.routes]]
path_prefix = "/login"
proxy = "app"
rate_limit = { requests_per_second = 5, burst = 10 }
```

- Every client has a token bucket per route. It holds `burst` tokens and gains `requests_per_second` tokens each second; a request takes one. Without a token the answer is `429 Too Many Requests` with `Retry-After` in whole seconds, and the upstream is not contacted. Both options are required and range from 1 to 1000000.
- `burst` is the total number of requests that may arrive at once. (In NGINX, `burst` counts requests on top of the first one.)
- A client is the resolved client IP described under [Access rules](#access-rules); an IPv6 client is its /64 network. **Everyone behind one public address is one client.** For 300 people on one Wi-Fi who log in at the same moment, `burst` must be at least 300 times the number of requests a login takes. If NERO runs behind another proxy or a tunnel, list that proxy in `trusted_proxies`; otherwise all visitors share one bucket.
- The check runs after access rules and before the body size check. A route without `rate_limit` is not limited, and a limit on `/` does not apply to requests that a longer prefix handles.
- Each limited route tracks up to 65,536 clients in a table of at most 1 MiB. When the slots a client may use are all taken, the client closest to a full bucket is forgotten. Buckets belong to one NERO process and are not shared between instances.

## Compression

```toml
[compression]
enabled = true          # default: false
min_size = "1KiB"       # at least 256B
level = 5               # 1 (fastest) to 9 (smallest)
types = ["text/html", "text/css", "application/javascript", "application/json"]
```

- NERO compresses with gzip when the client accepts it, for static files and for proxied responses. Without `types` it covers common text formats: HTML, CSS, JavaScript, JSON, XML, SVG, Markdown, CSV, and plain text. Entries are media types without parameters or wildcards.
- A response is left alone when it is smaller than `min_size`, already has a `Content-Encoding`, is a `206` or answers a request with `Range`, carries `Cache-Control: no-transform` or a digest header, or goes to an HTTP/1.0 client.
- A compressed response has `Content-Encoding: gzip`, a weak `ETag` (`W/"..."`), and no `Accept-Ranges`. `Vary: Accept-Encoding` is sent whenever the type and size qualify, also to clients that do not accept gzip. For static files, `If-None-Match` matches either form of the `ETag`.
- Compressed static files up to 1 MiB are cached in memory by each worker, so they are compressed once and not per request. Larger ones, and proxied responses, are compressed for every request. That costs far more CPU than sending them as they are; use a lower `level` or a shorter `types` list if the CPU is the bottleneck and the network is not.
- Parts of a streamed response are passed on as they arrive.
- **BREACH:** over HTTPS, the size of a compressed response can reveal secrets in it when the same response also repeats input an attacker controls. Leave types such as `text/html` out of `types`, or send `Cache-Control: no-transform` from the application, if pages contain both CSRF tokens or similar secrets and reflected input.

## Response headers

- `headers.set` is a table of header name to value; `headers.remove` is a list of names. Both may be given at server-block level and/or route level.
- Application order on every response from a data listener is: server-level operations (all removes, then all sets), then route-level operations (all removes, then all sets), then the `Server` header rule. Because removal runs before insertion at each level, listing the same name in both `set` and `remove` at one level leaves the set value. A route-level `remove` can remove a header the server level set. A route-level `set` overrides the server-level value for the same name.
- Server-level headers apply to every response generated by that server block, including `4xx`/`5xx` error responses and `redirect_to_https` redirects. Route-level headers additionally apply when a route was selected — this includes errors such as `403`, `404`, `405`, `413`, and proxy errors from that route, but not errors raised before route selection (for example an invalid path, an unknown host, or a `404` for which no route matched), which carry server headers only.
- The `Server` header is controlled by `http.server_header` (default `true`). When enabled, NERO inserts `Server: nero/0.1.0`; when disabled it removes any `Server` header. This happens after configuration headers, so setting `Server` in `headers.set` has no effect in 0.1.0. Use a different header if you need custom identification.
- Framing and hop-by-hop headers cannot be configured: `Connection`, `Keep-Alive`, `Proxy-Connection`, `Transfer-Encoding`, `TE`, `Trailer`, `Upgrade`, `Content-Length`, and `Host` are rejected in `headers.set` and `headers.remove` (case-insensitive). NERO manages them itself. For example `error: servers[0].headers.set.Transfer-Encoding: header "Transfer-Encoding" cannot be changed by the configuration: it is a framing or hop-by-hop header`.
- Header values must be valid HTTP field values (visible ASCII; no CR/LF or other control characters). There is no variable interpolation, regex, or conditional header logic.

## Reverse proxy

- An `[[upstreams]]` entry needs a unique `name` and exactly one target. Targets must be literal `IP:port`; host names are not resolved, more than one target is rejected, and port 0 is rejected. Routes reference the upstream by name with `proxy = "<name>"`.
- Upstream timeouts: `connect_timeout` bounds the TCP connect; `response_timeout` bounds the wait for the upstream: it runs from request dispatch to the response head, restarts with every request body frame, and is paused while NERO waits for body bytes from the client (that wait is bounded by `body_read`); route `response_timeout` overrides the upstream value for that route. `idle_timeout` is both the connection-pool idle timeout for reused upstream connections and the maximum gap between frames while streaming an upstream response body: if the upstream stalls mid-body longer than `idle_timeout`, the response stream is aborted (headers may already have been sent, so the client sees a truncated/failed body rather than a gateway status). `max_idle_connections` caps idle pooled connections per upstream. Request and response bodies are streamed with backpressure; no body is collected in memory.
- Request forwarding:
  - The method, original encoded path, and query are forwarded unchanged. `strip_prefix` is not available in 0.1.0.
  - Hop-by-hop headers (`Connection`, `Keep-Alive`, `Proxy-Connection`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`, and every header named in `Connection`) are removed. `Forwarded`, `X-Forwarded-For`, `X-Forwarded-Proto`, and `X-Forwarded-Host` from the client are removed and rebuilt: `X-Forwarded-For` is the resolved client IP (only that address), `X-Forwarded-Proto` is the scheme of the client connection, or the value sent by a peer in `http.trusted_proxies` when it is unambiguously `http` or `https`, and `X-Forwarded-Host` is the original `Host` header. `Expect` is handled by NERO and not forwarded; `Content-Length` and `Transfer-Encoding` are removed and framing is rebuilt for the upstream request. The `Host` header is preserved from the client; if the client sent none (HTTP/1.0), NERO synthesizes it from the target address.
  - Outbound requests are HTTP/1.1. The upstream should speak HTTP/1.1. `Upgrade` is stripped, so WebSocket/Upgrade forwarding is not supported; an upstream `101 Switching Protocols` response becomes `502`.
- Response forwarding: the status, headers (minus hop-by-hop headers and headers named in `Connection`), and body are streamed back. `Content-Length` is preserved. `Trailer` and other hop-by-hop headers are removed; the body frames are streamed as they arrive. The client-facing response uses HTTP/1.1 keep-alive.
- Retries: `max_retries` (default `1`, may be `0`) counts retries after the first attempt. A retry is only attempted when the method is idempotent (`GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS`, `TRACE`), the request body is provably empty (`Content-Length` 0 or no body), no response bytes have been received, and the failure was a connection error or the response timeout expired. Retries go to the same (only) target. Upstream error status codes such as `500` are returned as-is and are not retried. Requests with bodies are never retried.
- Status codes: `502 Bad Gateway` for a connection failure or invalid upstream response; `504 Gateway Timeout` for an upstream timeout (response timeout, or a connect timeout); `408 Request Timeout` when the client is too slow sending its request body; `413 Payload Too Large` when the body limit is exceeded (a declared `Content-Length` is rejected before contacting the upstream; a chunked body is bounded while streaming); `400 Bad Request` if the request target cannot be turned into a valid upstream URI (defensive). `503 Service Unavailable` is only a defensive path for an upstream without a usable client in 0.1.0; there is no "no healthy target" state because there is no load balancing or health checking.
- Request bodies are bounded by the route's `max_body_size` (which defaults to `limits.max_body_size`). Response bodies are not size-limited in 0.1.0; the storage/quota for a response is the upstream's.
- Upstream connections are pooled and reused per upstream by the HTTP client. There is no HTTP/2 or TLS to upstreams (P1), no DNS resolution of target names, and no PROXY protocol.

## Limits, timeouts, and request bodies

- `limits.max_connections` is a process-wide cap on concurrent client connections across all data listeners. It is enforced at accept time with a permit held for the life of the connection, including keep-alive idle time. When the cap is reached, NERO immediately writes `503 Service Unavailable` with `Connection: close` and no body, increments `failed_requests`, logs `connection.limit_reached`, and closes the connection. The admin listener is separate and not counted against this cap.
- `limits.max_header_bytes` and `limits.max_headers` are enforced by the HTTP parser on the request head. Exceeding either returns `431 Request Header Fields Too Large`; the connection closes.
- `timeouts.header_read` is one total deadline for the complete request head, from its first byte to the end of the headers; on expiry NERO writes `408 Request Timeout` and closes the connection. It is not a per-byte idle timer.
- `timeouts.body_read` (overridable per route by `body_read_timeout`) is a per-read timeout that is armed only while a request body is actually being read by a handler (static body draining, proxy forwarding). If a read makes no progress within the deadline, the request ends with `408`. It is disarmed when the body is not being polled, so idle keep-alive connections and slow upstream responses are not cut short by it. A slow upstream response is bounded by the proxy's `response_timeout`, not by `body_read`.
- `timeouts.keep_alive_idle` is the maximum idle time between requests on a keep-alive connection; when it expires the connection is closed without a response. The same idle setting is used on the admin listener. Behind a proxy or CDN that reuses connections, set it longer than that proxy's own idle timeout; otherwise NERO may close a connection just as a request is sent on it, and that request fails. Cloudflare keeps idle connections for 900 seconds, so use for example `"960s"` there. A reload applies the new value to open connections with their next request.
- `timeouts.write` bounds each write/flush of a response; an expired write closes the connection. `timeouts.tls_handshake` bounds the TLS handshake.
- `limits.max_body_size` is the global body limit; a route's `max_body_size` overrides it. An oversized declared `Content-Length` is rejected with `413` before the body is read. A body without a declared length (chunked) or one that lies is read in bounded form while streaming and returns `413` once the limit is crossed, without buffering the whole body.
- A chunked body that is malformed or breaks off gets `400` and the connection closes.
- Ambiguous message framing is rejected: a request carrying both `Content-Length` and `Transfer-Encoding`, or differing duplicate `Content-Length` values, gets `400` and the connection closes. This also holds for pipelined requests. Malformed request lines and missing/unparseable `Host` handling for HTTP/1.1 also produce `400`. Error responses carry a small generic HTML body (served as `text/html; charset=utf-8`) with `Cache-Control: no-store`; they never include internal paths or stack traces.
- Graceful shutdown: on `SIGTERM`/`SIGINT`, NERO stops accepting connections, lets in-flight connections finish up to `runtime.shutdown_timeout`, then aborts the remainder. The admin listener keeps serving during the drain, and `GET /__internal/health` reports `503` with `"status":"shutting_down"`; it stops after data connections drain. The process exits 0 after a signal-triggered shutdown.
- `runtime.worker_threads = "auto"` (default) starts one worker thread per available CPU; an integer fixes the count. Each worker runs its own single-threaded event loop, and a connection stays on the worker it was assigned to. Accept loops and the admin listener run on a separate thread. `sendfile` reads files on the worker, so on slow disks or network file systems more workers than CPUs can help.

## Logging

- All logs, including access logs, are written as records to **stdout**. Startup/configuration errors printed before the logger starts (`nero check` errors, `nero run` bind failures) go to stderr. There is no log file option; use your service manager or container runtime to capture stdout.
- `logging.format`: `"json"` (default) emits one JSON object per line with `timestamp`, `level`, `event`, and event-specific fields; `"text"` emits `TIMESTAMP LEVEL EVENT key=value ...` with quoting where needed. `timestamp` is UTC with millisecond precision.
- `logging.level` filters diagnostic events (`error`, `warn`, `info`, `debug`, `trace`). Access records are always level `info` and are **not** filtered by `logging.level`; they are controlled only by `logging.access_log` (default `true`).
- Access record fields are exactly: `request_id`, `client_ip`, `host`, `method`, `path`, `status`, `bytes`, `duration_ms`, `upstream`, in addition to `timestamp`, `level` (`info`), and `event` (`access`). `path` is the original request path including the query string; `host` is the raw `Host` header or `-`; `bytes` is the number of response body bytes written; `duration_ms` is measured from request receipt to completion of the response body; `upstream` is `-` for static routes and the upstream `IP:port` for proxy routes. The record is written when the response body finishes (or is dropped), so aborted responses are also recorded, with the status that was chosen.
- Request headers are never logged. In particular `Authorization`, `Cookie`, and `Set-Cookie` values are never emitted; only the fields above are included. (The request path and query are logged as sent, so do not put secrets in URLs.)
- Logging does not block request processing: lines are handed to a bounded queue of 1 MiB and written by a dedicated thread, which collects them for up to 10 ms. If the queue is full (slow or blocked stdout), new records are dropped and an internal drop counter is incremented. The drop count is not exposed through the admin API or a log event in 0.1.0; treat a missing log line under load as a signal to give stdout more headroom.
- Startup diagnostics include `listener.started` (address, tls), `admin.started`, `server.started` (version, worker_threads, listeners), `server.ready` (config path, data_addrs), `config.reloaded`, `config.reload_failed`, `listener.stopping`, `server.shutdown_requested`, and `server.stopped`. Operational events include `connection.limit_reached`, `accept.fd_exhausted`, `tls.handshake_failed`, `tls.handshake_timeout`, connection panics (`connection.panic`), and debug-level accept/connection errors. Failed upstream requests are visible through the access record and metrics, not as separate warning events.

## Monitoring

- The admin listener is enabled by default on `127.0.0.1:9090`; set `[admin] enabled = false` to disable it, or change `admin.listen` to another address. It is a plain HTTP/1.1 listener with the same header limits, header-read/write/idle timeouts, and `Server` header rule as data listeners. Admin requests are not counted in the metrics, do not appear in the access log (no access record is written for them), and are not limited by `limits.max_connections`.
- `GET /__internal/health` returns `200` with `"status":"running"` while the server is serving, and `503` with `"status":"shutting_down"` while the graceful drain is in progress. The body also contains `version`, `uptime_seconds`, and the five counters below. `GET /__internal/stats` returns `200` with just the counters.
- Only `GET` is accepted; other methods return `405` with `Allow: GET`. Unknown paths return `404`. Admin responses use `Content-Type: application/json` and do not get server-block headers (the admin listener is not a configured server block).
- Metrics (all are process-wide, reset at restart, and exclude admin traffic):
  - `requests_received` — requests whose headers were parsed on a data listener.
  - `responses_sent` — responses fully written to data clients.
  - `active_connections` — open data connections, including idle keep-alive connections.
  - `accepted_connections` — TCP connections accepted on data listeners since start (including ones rejected because the connection limit was reached).
  - `failed_requests` — requests that ended in a `5xx` response or were aborted by a server/upstream error, plus connections rejected at the connection limit. `4xx` responses are not counted here.
- The health JSON body's field order is not significant; parse it as JSON. `uptime_seconds` is whole seconds since startup.

## Worked examples

### Static site with SPA fallback, access rules, and headers

```toml
config_version = 1

[http]
unknown_host = "reject"
server_header = false
trusted_proxies = ["127.0.0.1/32"]

[limits]
max_body_size = "1MiB"

[timeouts]
header_read = "10s"
keep_alive_idle = "60s"

[logging]
level = "info"
format = "json"
access_log = true

[admin]
enabled = true
listen = "127.0.0.1:9090"

[[servers]]
listen = ["0.0.0.0:8080", "[::]:8080"]
server_names = ["example.com", "www.example.com"]

[servers.headers]
set = { "X-Content-Type-Options" = "nosniff", "Strict-Transport-Security" = "max-age=31536000" }
remove = ["X-Powered-By"]

[[servers.routes]]
path_prefix = "/assets"
root = "www/assets"
headers = { set = { "Cache-Control" = "public, max-age=31536000, immutable" } }

[[servers.routes]]
path_prefix = "/admin"
root = "www/admin"
allow_ips = ["192.168.1.0/24"]
deny_ips = ["192.168.1.66/32"]
deny_paths = ["*.bak", "*.env", "/private/*"]
allow_dotfiles = false

[[servers.routes]]
path_prefix = "/"
root = "www/site"
index = ["index.html"]
fallback = "/index.html"
```

Here `/assets/app.js` maps to `www/assets/app.js` under the route's root. Requests with an unknown `Host` get `421` because unknown hosts are rejected and the names are explicit. `/admin` is allowed only for the listed subnet except one address, and files ending in `.bak` or `.env` (or paths under `/private`) are `403`.

### Reverse proxy with per-route limits and TLS virtual hosts

```toml
config_version = 1

[[upstreams]]
name = "api"
targets = ["127.0.0.1:3000"]
connect_timeout = "3s"
response_timeout = "30s"
idle_timeout = "60s"
max_retries = 1
max_idle_connections = 32

[[servers]]
listen = ["0.0.0.0:80", "[::]:80"]
server_names = ["example.com"]
redirect_to_https = true

[[servers]]
listen = ["0.0.0.0:443", "[::]:443"]
server_names = ["example.com"]

[servers.tls]
cert = "certs/example.com.pem"
key = "certs/example.com.key"
min_version = "1.2"

[servers.headers]
set = { "Strict-Transport-Security" = "max-age=31536000" }

[[servers.routes]]
path_prefix = "/api"
proxy = "api"
max_body_size = "10MiB"
body_read_timeout = "120s"
response_timeout = "120s"

[[servers.routes]]
path_prefix = "/"
root = "www/example"
fallback = "/index.html"
```

`/api/users` is proxied to `http://127.0.0.1:3000/api/users` on the upstream (the path is not stripped), and the upstream receives the resolved client IP in `X-Forwarded-For`. Upload requests under `/api` may be up to 10 MiB and take up to 120s to send; the rest of the site is static with an SPA fallback. The port-80 block redirects to `https://example.com/...`.

### Second virtual host on the same listeners

```toml
[[servers]]
listen = ["0.0.0.0:443", "[::]:443"]
server_names = ["app.example.com"]

[servers.tls]
cert = "certs/app.example.com.pem"
key = "certs/app.example.com.key"
min_version = "1.2"

[[servers.routes]]
path_prefix = "/"
proxy = "api"
```

Both TLS blocks must be on the same listener address and agree on `tls.min_version`; SNI selects the certificate. A client that negotiates `app.example.com` via SNI but sends `Host: example.com` gets `421`.

## Clarifications not in the reference

- Relative `root`/`tls.cert`/`tls.key` are relative to the configuration file's directory (not CWD), and `root` is canonicalized and must exist at load time. The reference does not state the base directory.
- The exact set of rejected P1 options and the "not supported in 0.1.0" wording are listed above; P1 rejection happens before P0 validation.
- `redirect_to_https` drops the port of the `Host` header and uses `https_port` (default `443`).
- Route headers apply to errors raised for a selected route; server headers apply to all responses of that block, including errors and redirects. The `Server` header is always overwritten by `http.server_header`, so a configured `Server` value is ignored.
- Access-log records are not filtered by `logging.level`; only `logging.access_log` controls them. The log queue holds 1 MiB, the drop counter is internal only, and access records are emitted when the response body finishes.
- `header_read` is a total head deadline, `body_read` is a per-read timeout, and `keep_alive_idle` is enforced between requests. `response_timeout` for a proxy bounds the time spent waiting for the upstream before the response head, not the time a client needs to upload its body; response body streaming is not subject to a separate total timeout.
- A multi-range request receives the full file (`200`); only a single range is honored. Traversal (`..`) in a request path yields `403`, while malformed encoding, NUL, and non-absolute paths yield `400`.
- Connections rejected by `max_connections` get an immediate `503` and count as `failed_requests`; `4xx` responses are not counted as failed requests.
- `X-Forwarded-For` sent to an upstream contains only the resolved client IP (not the incoming chain), and `Forwarded` is removed. Retries require an idempotent method and a provably empty body and go to the same target; upstream `5xx` responses are not retried.
- TLS certificate expiry is neither checked nor warned about in 0.1.0; ALPN offers only `http/1.1`; replaced certificates are used after a [reload](#reload).
- `root`/`tls.cert`/`tls.key` are the only path-valued options. `max_header_bytes`/`max_headers` over-limit returns `431`. Upstream targets cannot be host names.
