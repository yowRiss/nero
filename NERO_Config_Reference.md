# NERO — Configuration Reference

Version 0.3.0 · Draft · License: MIT

NERO reads one TOML file, `nero.toml` by default. Per-directory files are not supported.

**Priority:** P0 options ship in release 0.1.0 and P1 options in 0.2.0. Using a P1 option in 0.1.0 is a validation error that says it is not supported yet.

## 1. Minimal Example

```toml
config_version = 1

[[servers]]
listen = ["0.0.0.0:8080"]
server_names = ["localhost"]

[[servers.routes]]
path_prefix = "/"
root = "/var/www/site"
```

## 2. Full Example (0.1.0)

```toml
config_version = 1

[runtime]
worker_threads = "auto"
shutdown_timeout = "30s"

[http]
unknown_host = "reject"
trusted_proxies = ["10.0.0.0/8"]
server_header = false

[http.mime_types]
wasm = "application/wasm"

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

[logging]
level = "info"
format = "json"
access_log = true

[admin]
enabled = true
listen = "127.0.0.1:9090"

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
cert = "/etc/nero/certs/example.com.pem"
key = "/etc/nero/certs/example.com.key"
min_version = "1.2"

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
response_timeout = "120s"

[[servers.routes]]
path_prefix = "/admin"
root = "/var/www/admin"
allow_ips = ["192.168.1.0/24"]

[[servers.routes]]
path_prefix = "/assets"
root = "/var/www/example/assets"
headers = { set = { "Cache-Control" = "public, max-age=31536000, immutable" } }

[[servers.routes]]
path_prefix = "/"
root = "/var/www/example"
index = ["index.html"]
fallback = "/index.html"
deny_paths = ["*.bak", "*.env"]
```

A static route removes its `path_prefix` before looking up the file: `/assets/app.js` maps to `app.js` inside that route's `root`. A proxy route keeps the full path unless `strip_prefix` is set.

## 3. 0.2.0 Additions

Add these to the full example as needed.

```toml
[compression]
enabled = true
min_size = "1KiB"
level = 5
types = ["text/html", "text/css", "application/javascript", "application/json"]

[http2]
enabled = true
max_concurrent_streams = 100

[[upstreams]]
name = "app"
targets = ["127.0.0.1:4000", "127.0.0.1:4001"]
strategy = "round_robin"
max_connections_per_target = 512
max_failures = 3
fail_timeout = "10s"

[upstreams.health_check]
path = "/health"
interval = "5s"
timeout = "2s"
unhealthy_threshold = 3
healthy_threshold = 2

[[servers]]
listen = ["0.0.0.0:8080"]
server_names = ["www.example.com"]

[[servers.routes]]
path_prefix = "/"
redirect = { to = "https://example.com", status = 308, preserve_path = true }

[[servers]]
listen = ["0.0.0.0:8081"]
server_names = ["app.example.com"]

[[servers.routes]]
path_prefix = "/login"
proxy = "app"
rate_limit = { requests_per_second = 5, burst = 10 }
```

## 4. Options

Durations use `ms`, `s`, `m`, or `h`. Sizes use `B`, `KiB`, `MiB`, or `GiB`. All defaults are proposals.

### 4.1 Global

| Key | Type | Default | Priority |
| --- | --- | --- | --- |
| `config_version` | integer | required | P0 |
| `runtime.worker_threads` | `"auto"` or integer | `"auto"` | P0 |
| `runtime.shutdown_timeout` | duration | `"30s"` | P0 |
| `http.unknown_host` | `"default"` or `"reject"` | `"default"` | P0 |
| `http.trusted_proxies` | list of CIDR | `[]` | P0 |
| `http.server_header` | boolean | `true` | P0 |
| `http.mime_types` | table: extension to type | `{}` | P0 |
| `limits.max_connections` | integer | `10000` | P0 |
| `limits.max_header_bytes` | size | `"16KiB"` | P0 |
| `limits.max_headers` | integer | `100` | P0 |
| `limits.max_body_size` | size | `"1MiB"` | P0 |
| `timeouts.header_read` | duration | `"10s"` | P0 |
| `timeouts.body_read` | duration | `"30s"` | P0 |
| `timeouts.write` | duration | `"30s"` | P0 |
| `timeouts.keep_alive_idle` | duration | `"60s"` | P0 |
| `timeouts.tls_handshake` | duration | `"10s"` | P0 |
| `logging.level` | `error`, `warn`, `info`, `debug`, `trace` | `"info"` | P0 |
| `logging.format` | `"json"` or `"text"` | `"json"` | P0 |
| `logging.access_log` | boolean | `true` | P0 |
| `admin.enabled` | boolean | `true` | P0 |
| `admin.listen` | address | `"127.0.0.1:9090"` | P0 |
| `compression.enabled` | boolean | `false` | P1 |
| `compression.min_size` | size | `"1KiB"` | P1 |
| `compression.level` | integer 1–9 | `5` | P1 |
| `compression.types` | list | common text types | P1 |
| `http2.enabled` | boolean | `true` | P1 |
| `http2.max_concurrent_streams` | integer | `100` | P1 |

### 4.2 Upstreams (`[[upstreams]]`)

| Key | Type | Default | Priority |
| --- | --- | --- | --- |
| `name` | string | required | P0 |
| `targets` | list of addresses (one in 0.1.0) | required | P0 |
| `connect_timeout` | duration | `"3s"` | P0 |
| `response_timeout` | duration | `"30s"` | P0 |
| `idle_timeout` | duration | `"60s"` | P0 |
| `max_retries` | integer | `1` | P0 |
| `max_idle_connections` | integer | `32` | P0 |
| `strategy` | `"round_robin"` | `"round_robin"` | P1 |
| `max_connections_per_target` | integer | `512` | P1 |
| `max_failures` | integer | `3` | P1 |
| `fail_timeout` | duration | `"10s"` | P1 |
| `health_check.path` | string | required if the table exists | P1 |
| `health_check.interval` | duration | `"5s"` | P1 |
| `health_check.timeout` | duration | `"2s"` | P1 |
| `health_check.unhealthy_threshold` | integer | `3` | P1 |
| `health_check.healthy_threshold` | integer | `2` | P1 |

### 4.3 Servers (`[[servers]]`)

| Key | Type | Default | Priority |
| --- | --- | --- | --- |
| `listen` | list of addresses | required | P0 |
| `server_names` | list of host names | required | P0 |
| `redirect_to_https` | boolean | `false` | P0 |
| `https_port` | integer (1-65535); needs `redirect_to_https = true` | `443` | P0 |
| `tls.cert` | file path | required if `tls` exists | P0 |
| `tls.key` | file path | required if `tls` exists | P0 |
| `tls.min_version` | `"1.2"` or `"1.3"` | `"1.2"` | P0 |
| `headers.set` | table | `{}` | P0 |
| `headers.remove` | list | `[]` | P0 |

With `unknown_host = "default"`, the first server block on a listener is the default.

### 4.4 Routes (`[[servers.routes]]`)

| Key | Type | Default | Priority |
| --- | --- | --- | --- |
| `path_prefix` | string starting with `/` | required | P0 |
| `root` | directory path | one action required | P0 |
| `proxy` | upstream name | one action required | P0 |
| `redirect.to` | URL | one action required | P1 |
| `redirect.status` | 301, 302, 307, 308 | `308` | P1 |
| `redirect.preserve_path` | boolean | `true` | P1 |
| `index` | list of file names | `["index.html"]` | P0 |
| `fallback` | path inside `root` | none | P0 |
| `allow_dotfiles` | boolean | `false` | P0 |
| `deny_paths` | list of patterns | `[]` | P0 |
| `allow_ips` | list of CIDR | `[]` (all allowed) | P0 |
| `deny_ips` | list of CIDR | `[]` | P0 |
| `max_body_size` | size | global value | P0 |
| `body_read_timeout` | duration | global value | P0 |
| `response_timeout` | duration | upstream value | P0 |
| `headers.set`, `headers.remove` | table, list | server value | P0 |
| `strip_prefix` | boolean | `false` | P1 |
| `proxy_headers` | table of request headers | `{}` | P1 |
| `precompressed` | boolean | `false` | P1 |
| `rate_limit.requests_per_second` | integer | required if the table exists | P1 |
| `rate_limit.burst` | integer | required if the table exists | P1 |

**Access rules:** `deny_ips` is checked first. If `allow_ips` is not empty, the client must also match it. A `deny_paths` pattern without `/` matches file names.

**Headers:** server-level headers apply to all responses, including errors. A route value overrides the server value for the same header. Framing and hop-by-hop headers cannot be changed.

## 5. Validation

Validation fails on:

- unknown keys, wrong types, or invalid durations and sizes;
- a route with no action or more than one;
- a reference to an undefined upstream;
- duplicate upstream names, or duplicate host names on one listener;
- duplicate path prefixes in one server block;
- a missing or unreadable root, certificate, or key;
- a certificate that does not match its key;
- an invalid CIDR, header name, or header value.

NERO warns if a private key is readable by all users or the admin address is not loopback.

```text
nero check -c nero.toml    # exit 0 if valid, non-zero otherwise
```

## 6. Reload (0.2.0)

On `SIGHUP`, NERO reads and validates the new file, builds the new state, and swaps it in atomically. New requests use the new state while in-flight requests finish on the old one. If any step fails, the old configuration stays active. A change to `runtime.worker_threads` requires a restart.
