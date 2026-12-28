# NERO quick start

This guide takes you from a source checkout to a running static site, a reverse proxy, and an HTTPS listener. It requires Linux and Rust 1.85 or newer. All commands were verified against the 0.1.0 binary.

- [Build and install](#build-and-install)
- [Serve a static site](#serve-a-static-site)
- [Reverse proxy](#reverse-proxy)
- [HTTPS](#https)
- [CLI usage](#cli-usage)
- [Run under systemd](#run-under-systemd)
- [Troubleshooting](#troubleshooting)

## Build and install

```bash
cargo build --release
./target/release/nero version        # nero 0.1.0
```

The build produces two binaries in `target/release/`:

| Binary | Purpose |
| --- | --- |
| `nero` | The server (`run`, `check`, `version`). |
| `nero-bench` | Optional in-repo HTTP/1.1 load generator used by `bench/`. |

To install `nero` system-wide:

```bash
sudo install -Dm755 target/release/nero /usr/local/bin/nero
```

Run the test suite with `cargo test` (add `--offline` if the dependency cache is already populated). No configuration file is needed to build.

## Serve a static site

1. Create a site and a configuration file:

   ```bash
   mkdir -p site
   echo '<h1>Hello from NERO</h1>' > site/index.html
   ```

   Save this as `nero.toml` next to `site/`:

   ```toml
   config_version = 1
   [[servers]]
   listen = ["0.0.0.0:8080"]
   server_names = ["localhost"]
   [[servers.routes]]
   path_prefix = "/"
   root = "site"
   ```

2. Validate it. `nero check` prints one line on success and exits 0; on failure it prints `error: <location>: <problem>` and `fix: <suggestion>` on stderr and exits 1:

   ```console
   $ ./target/release/nero check -c nero.toml
   configuration OK: nero.toml
   ```

3. Start the server:

   ```console
   $ ./target/release/nero run -c nero.toml
   {"timestamp":"2026-12-28T08:24:23.576Z","level":"info","event":"listener.started","address":"0.0.0.0:8080","tls":false}
   {"timestamp":"2026-12-28T08:24:23.576Z","level":"info","event":"admin.started","address":"127.0.0.1:9090"}
   {"timestamp":"2026-12-28T08:24:23.576Z","level":"info","event":"server.ready","config":"nero.toml","data_addrs":"0.0.0.0:8080"}
   ```

   Stop it with Ctrl-C (or `SIGTERM`); in-flight requests are drained up to `runtime.shutdown_timeout` (default 30s).

4. Test it from another terminal:

   ```console
   $ curl http://localhost:8080/
   <h1>Hello from NERO</h1>
   ```

   `Server: nero/0.1.0` is sent by default; set `[http] server_header = false` to remove it.

Notes:

- `root` is resolved relative to the **directory containing the configuration file**. It must exist and be a readable directory when `nero check` or `nero run` loads the config.
- `listen` and upstream targets are literal IP:port values. Host names are not resolved.
- If you browse to `http://127.0.0.1:8080/`, the `Host` is `127.0.0.1`, which does not match `server_names = ["localhost"]`. With the default `http.unknown_host = "default"`, the first server block on that listener handles the request. With `unknown_host = "reject"`, such a request returns `421`. Add `"127.0.0.1"` to `server_names` if you want it matched explicitly.
- A directory without a trailing slash redirects (`301`) to the slash form; a directory with no index file returns `404` (no directory listing).

## Reverse proxy

- Save this as `proxy.toml`:

  ```toml
  config_version = 1

  [[upstreams]]
  name = "app"
  targets = ["127.0.0.1:3000"]

  [[servers]]
  listen = ["127.0.0.1:8080"]
  server_names = ["localhost"]

  [[servers.routes]]
  path_prefix = "/"
  proxy = "app"
  ```

- Start any HTTP/1.1 upstream on `127.0.0.1:3000`. For a quick local test, Python's built-in server is enough (it answers HTTP/1.1 requests with HTTP/1.0 responses, which NERO accepts):

  ```bash
  mkdir -p app && echo '<h1>Upstream app</h1>' > app/index.html
  python3 -m http.server 3000 --bind 127.0.0.1 --directory app &
  ./target/release/nero check -c proxy.toml
  ./target/release/nero run -c proxy.toml
  ```

- Request through NERO:

  ```console
  $ curl http://localhost:8080/
  <h1>Upstream app</h1>
  ```

- What the upstream sees: the original path and query are forwarded unchanged (`/assets/app.js` stays `/assets/app.js`; `strip_prefix` is a P1 option and rejected in 0.1.0), the original `Host` is preserved, and NERO sends `X-Forwarded-For` (the resolved client IP), `X-Forwarded-Proto`, and `X-Forwarded-Host`. Any forwarded headers or hop-by-hop headers from the client are discarded first.
- Upstream failures: connection failure or an invalid response returns `502`; a response timeout returns `504`; a slow client body returns `408`; an oversized body returns `413`. With one target per upstream, there is no load balancing or health check. Retries only apply to idempotent requests with a provably empty body (`max_retries`, default `1`). `idle_timeout` bounds both idle pooled upstream connections and gaps in a streaming upstream response body; a stall longer than that aborts the stream.
- Target rules: `targets` must contain exactly one `IP:port` value. `"localhost:3000"` is rejected; use `"127.0.0.1:3000"` or `"[::1]:3000"`.

## HTTPS

TLS server blocks require `cert` (PEM certificate chain) and `key` (PEM private key). Both paths are resolved relative to the configuration file's directory. The certificate's leaf public key must match the private key or `nero check` fails. TLS 1.2 and 1.3 are supported; `tls.min_version` selects the floor. ALPN offers only `http/1.1` in 0.1.0.

### Option A: use the test fixtures (development only)

The repository ships a self-signed certificate for `localhost` (also valid for `127.0.0.1`) that expires in 2036. It is for tests and local development only.

```bash
mkdir -p certs site
echo '<h1>Hello HTTPS</h1>' > site/index.html
cp tests/fixtures/tls/localhost.pem certs/localhost.pem
cp tests/fixtures/tls/localhost.key certs/localhost.key
chmod 600 certs/localhost.key        # avoids the "readable by group or others" warning
```

Save this as `tls.toml`:

```toml
config_version = 1

[[servers]]
listen = ["127.0.0.1:8443"]
server_names = ["localhost"]

[servers.tls]
cert = "certs/localhost.pem"
key = "certs/localhost.key"
min_version = "1.2"

[[servers.routes]]
path_prefix = "/"
root = "site"
```

```bash
./target/release/nero check -c tls.toml
./target/release/nero run -c tls.toml
curl --cacert certs/localhost.pem https://localhost:8443/
```

`curl` trusts the fixture only because of `--cacert`. `curl -k` also works but skips verification; use `--cacert` when you can.

To inspect the negotiated protocol and ALPN:

```bash
echo | openssl s_client -connect 127.0.0.1:8443 -servername localhost -alpn h2,http/1.1 2>/dev/null \
  | grep -E 'subject=|ALPN protocol|Protocol  *:'
```

The output shows `ALPN protocol: http/1.1`; `h2` is never selected because HTTP/2 is a P1 feature.

### Option B: generate a certificate with OpenSSL

OpenSSL 1.1.1 or newer is required for `-addext`:

```bash
mkdir -p certs
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout certs/localhost.key -out certs/localhost.pem \
  -days 365 -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
chmod 600 certs/localhost.key
```

Use the same `tls.toml` as above (the file names already match). For a real deployment, replace the self-signed certificate with a certificate from your CA (for example Let's Encrypt); NERO does not issue certificates (ACME) in 0.1.0.

### HTTP to HTTPS redirect

`redirect_to_https = true` must be on a **separate** server block without `[servers.tls]`; combining both in one block is a validation error. A typical pair on ports 80 and 443:

```toml
config_version = 1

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

[[servers.routes]]
path_prefix = "/"
root = "/var/www/example"
```

Details that surprise people:

- The redirect is `308 Permanent Redirect` with an empty body. Its `Location` is built as `https://` + the request's `Host` header + the original path and query, so it does **not** add or change a port. With the configuration above, a request to `http://example.com/a?b=1` with `Host: example.com` redirects to `https://example.com/a?b=1` (port 443). If you test on non-standard ports, send a `Host` without the HTTP port or expect the port in the `Host` to be copied.
- All server blocks on one listen address must agree on TLS presence and on `tls.min_version`. TLS and plain HTTP therefore need different listeners; a single port cannot mix them.
- Ports below 1024 require root or `CAP_NET_BIND_SERVICE` (see the [deployment guide](deployment.md)).
- Virtual hosts share one listener: give each `[[servers]]` block the same `listen` value and distinct `server_names`. The first block on a listener is its default server. SNI selects the certificate and the server block on TLS listeners; if the `Host` header does not match that SNI-selected block, the request is rejected with `421 Misdirected Request`. With `http.unknown_host = "reject"`, an unknown SNI fails the handshake and an unknown `Host` returns `421`; with `"default"`, the listener's first block handles unknown names.
- Session resumption and other TLS defaults come from rustls; NERO only sets the version floor, certificates, and ALPN.

## CLI usage

```text
NERO — a small, fast, predictable web server engine

Usage: nero <COMMAND>

Commands:
  run      Start the server
  check    Validate the configuration and exit
  version  Print version information
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

`run` and `check` accept `-c, --config <CONFIG>`; the default is `nero.toml` in the current directory. The configuration path itself may be relative to the current directory; paths *inside* the configuration (`root`, `tls.cert`, `tls.key`) are relative to the configuration file's directory.

- `nero check -c nero.toml` — loads the file, validates all options, checks that route roots exist and are readable, validates TLS certificates and keys, and exits 0 (`configuration OK: <path>` on stdout) or 1 (errors on stderr). Warnings go to stderr and do not change the exit code.
- `nero run -c nero.toml` — validates again, binds all listeners and the admin listener, then runs until `SIGTERM` or `SIGINT`. Startup failures print to stderr and exit 1. Logs go to stdout.
- `nero version` — prints `nero 0.1.0`. `nero --version` prints `nero 0.1.0` as well.
- There is no `reload`; sending `SIGHUP` is not handled in 0.1.0 (the default action terminates the process). Change the configuration and restart the service instead. `systemctl reload nero` is therefore not available.

## Run under systemd

A hardened sample unit is in [deploy/nero.service](../deploy/nero.service) and the full deployment guide is [docs/deployment.md](deployment.md). The short version:

```ini
[Service]
User=nero
Group=nero
ExecStart=/usr/local/bin/nero run -c /etc/nero/nero.toml
Restart=on-failure
NoNewPrivileges=true
ProtectSystem=strict
```

Then `sudo systemctl daemon-reload && sudo systemctl enable --now nero`. NERO logs to stdout, so access and error logs go to the journal. Do not configure `ExecReload`.

## Troubleshooting

### `nero check` reports an error

Read the `error:` and `fix:` lines; they name the exact location (TOML line/column for syntax and type errors, or a path such as `servers[0].routes[1].root` for semantic errors). Common cases:

```console
$ nero check -c nero.toml
error: servers[0].routes[0].root: root directory "/srv/site/./does-not-exist" does not exist
  fix: create the directory or set `root` to an existing directory path
```

- Unknown key or wrong type — NERO rejects unknown keys; check the spelling against the reference. The error message includes the key or the TOML line:column.
- `"invalid upstream target \"localhost:3000\": expected an IPv4 or IPv6 address followed by a port"` — use `"127.0.0.1:3000"`, not a host name.
- `"option `compression` is not supported in 0.1.0 (planned for 0.2.0)"` — P1 options are rejected; see [docs/configuration.md](configuration.md#what-010-rejects).
- `"TLS certificate and private key mismatch: the leaf certificate in '...' does not match the key in '...'"` — the certificate and key are not a pair. Re-issue the certificate or fix `tls.key`. The check reads and parses both files, so a corrupt or missing PEM also fails here.
- `"root directory ... is not readable"` / `"is not searchable"` — the user running NERO cannot read or traverse the root; check ownership and permissions (`chmod 755`).
- `"header \"Transfer-Encoding\" cannot be changed by the configuration"` — framing and hop-by-hop headers cannot be set or removed; remove it from `headers.set`/`headers.remove`.

Warnings do not fail the check, but fix them before production:

```console
warning: private key /etc/nero/certs/example.com.key is readable by group or others (mode 644); restrict it with `chmod 600 /etc/nero/certs/example.com.key`
warning: admin.listen 0.0.0.0:9090 is not a loopback address; the admin endpoint can be reached from other hosts. Bind 127.0.0.1 or ::1 unless remote access is intended
```

A certificate that is expired or not yet valid is not rejected at startup in 0.1.0; clients will reject it. Check dates with `openssl x509 -in cert.pem -noout -dates`.

### `nero run` fails or a port is in use

`nero run` prints the startup error on stderr and exits 1. A bind failure looks like `cannot bind data listener 0.0.0.0:8080: Address already in use (os error 98)`. Find the process holding the port and stop it, or choose another port:

```bash
ss -ltnp 'sport = :8080'
```

The admin listener (default `127.0.0.1:9090`) must also be free. If you do not need monitoring, set `[admin] enabled = false`; otherwise change `admin.listen`.

### Requests return 421 or the TLS handshake fails

- `421` with a message like an unknown-host rejection: `http.unknown_host = "reject"` and the `Host` does not match any `server_names` on the listener, or on a TLS listener the `Host` does not match the server block selected by SNI. Make the `Host` match the certificate/SNI name. For `curl`, the URL host is both SNI and `Host`; testing with `--resolve localhost:8443:127.0.0.1 https://localhost:8443/` keeps them consistent.
- Unknown SNI with `unknown_host = "reject"`: the handshake is refused. Use a name listed in `server_names` (or omit SNI).
- Certificate/key mismatch or invalid PEM fails `nero check` and `nero run`; see above.
- If a client connects by IP address but the certificate only covers DNS names, verification fails. Generate a certificate with `subjectAltName=IP:127.0.0.1` (the provided fixture already includes it) or use the DNS name.

### Access-denied responses

- `403` for `/.env`, `/.git/config`, or any path with a dot-prefixed segment: dotfiles are denied by default. Only `/.well-known/` is exempt. Set `allow_dotfiles = true` per route if you really need them.
- `403` from `deny_ips`/`allow_ips`: `deny_ips` is checked first; if `allow_ips` is non-empty the client must match it. With no `trusted_proxies` configured, the client IP is the TCP peer address, so a reverse proxy in front of NERO appears as the proxy's IP.
- `403` from `deny_paths`: patterns containing `/` match the full path; patterns without `/` match any path segment (file name). Matching uses `*` (any sequence, including `/`) and `?` (one character).

### Monitoring

`curl http://127.0.0.1:9090/__internal/health` and `/__internal/stats` return JSON. If nothing answers, check that `[admin] enabled` is not `false` and that you are connecting from the host running NERO (the default binds loopback only). Admin requests do not count toward `requests_received`, `responses_sent`, `accepted_connections`, or `active_connections`.

### Logs are missing or too quiet

Access logs are on by default (`logging.access_log = true`) and are not filtered by `logging.level`; diagnostic events are filtered by level. If you set `access_log = false`, only diagnostics are emitted. Logging is asynchronous with a bounded queue (4096 records); a slow or blocked stdout can cause records to be dropped, and NERO records the drop count internally. Send NERO's stdout to your service manager rather than a blocking file if you need consistent logs.

### Configuration changes do not apply

0.1.0 has no reload. `nero check` validates a file, but a running server only reads it at startup. Restart the process after editing the configuration. `SIGHUP` is not handled.
