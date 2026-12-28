# Deploying NERO 0.1.0

NERO is a single binary plus one TOML configuration file. It runs as an unprivileged user in the foreground, logs to stdout, and shuts down gracefully on `SIGTERM`/`SIGINT`. There is no configuration reload in 0.1.0: validate with `nero check`, then restart the process.

This guide covers a systemd deployment and a container image. It is written for production-like self-hosting; the exact package names and paths are examples, not requirements.

## 1. Prepare the host

```bash
# Build (or copy) the release binary.
cargo build --release

# Create the service account and install the binary.
sudo useradd --system --no-create-home --home-dir /var/lib/nero --shell /usr/sbin/nologin nero
sudo install -Dm755 target/release/nero /usr/local/bin/nero

# Directories: configuration and certificates are private to root/nero;
# the document root is readable by the service user.
sudo install -d -m 750 -o root -g nero /etc/nero
sudo install -d -m 750 -o root -g nero /etc/nero/certs
sudo install -d -m 755 -o root -g root /var/www/site
```

Copy a configuration to `/etc/nero/nero.toml`. Keep the configuration and certificates read-only for the `nero` user; the server only needs read access to the configuration, TLS material, and document roots. Example `/etc/nero/nero.toml`:

```toml
config_version = 1

[logging]
level = "info"
format = "json"
access_log = true

[admin]
enabled = true
listen = "127.0.0.1:9090"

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
path_prefix = "/"
root = "/var/www/site"
index = ["index.html"]
fallback = "/index.html"
```

- `root` and `tls.cert`/`tls.key` may be absolute (as above) or relative to `/etc/nero/`. The root directory must exist and be readable by the `nero` user at load time.
- TLS private keys should be owned by the service user and mode `0600` (or `0400`), otherwise `nero check` warns that group/others can read them:

  ```bash
  sudo chown nero:nero /etc/nero/certs/example.com.key
  sudo chmod 600 /etc/nero/certs/example.com.key
  sudo chmod 644 /etc/nero/certs/example.com.pem
  ```

- Check the configuration **as the service user**, because file access is checked at load time:

  ```bash
  sudo -u nero nero check -c /etc/nero/nero.toml
  ```

- Keep the admin listener on `127.0.0.1` (the default). Changing `admin.listen` to a non-loopback address succeeds but prints a warning; the endpoints have no authentication.

## 2. Run with systemd

A hardened sample unit is in [deploy/nero.service](../deploy/nero.service). Install it and adjust paths/ports as needed:

```bash
sudo install -m 644 deploy/nero.service /etc/systemd/system/nero.service
sudo systemctl daemon-reload
sudo systemctl enable --now nero
systemctl status nero
journalctl -u nero -f
```

The unit uses `User=nero`, `ExecStart=/usr/local/bin/nero run -c /etc/nero/nero.toml`, `Restart=on-failure`, and a set of hardening options:

| Option | Why |
| --- | --- |
| `NoNewPrivileges=true` | Prevents gaining privileges through execve. |
| `ProtectSystem=strict` | Makes the filesystem read-only except `/dev`, `/proc`, `/sys` and explicitly writable paths. NERO only reads files. |
| `ProtectHome=true` | Hides `/home`, `/root`, `/run/user`. |
| `PrivateTmp=true`, `PrivateDevices=true` | Private `/tmp` and no direct device access. |
| `ProtectKernelTunables=true`, `ProtectKernelModules=true`, `ProtectControlGroups=true`, `ProtectKernelLogs=true`, `ProtectClock=true`, `ProtectHostname=true` | Reduce kernel attack surface. |
| `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX` | NERO needs only IP sockets (and Unix sockets if a future feature or local tooling needs them). |
| `RestrictNamespaces=true`, `LockPersonality=true`, `MemoryDenyWriteExecute=true`, `RestrictRealtime=true`, `RestrictSUIDSGID=true`, `SystemCallFilter=@system-service`, `SystemCallArchitectures=native` | Generic service hardening. Adjust only if your platform needs an exception. |
| `UMask=0077` | NERO does not write files in 0.1.0; this is defence in depth. |
| `LimitNOFILE=65536` | Enough descriptors for `limits.max_connections`, upstream pools, and admin connections. |
| `TimeoutStopSec=35` | Longer than `runtime.shutdown_timeout` (30s) so drain can finish before systemd sends `SIGKILL`. Raise both together. |
| `AmbientCapabilities=CAP_NET_BIND_SERVICE`, `CapabilityBoundingSet=CAP_NET_BIND_SERVICE` | Lets the unprivileged user bind ports 80/443. Remove both lines if you only use high ports (for example 8080/8443) and put a TLS-terminating front end in front, or run on high ports behind a load balancer. |

`ReadWritePaths` is intentionally absent: under `ProtectSystem=strict`, the configuration, certificates, and document roots are read-only, which is all NERO needs. If you deliberately need a writable directory under a protected path, allow only that directory (the unit contains a commented example). NERO has no `ExecReload` and no `Reload` support in 0.1.0; sending `SIGHUP` is not handled (the default action terminates the process), so `systemctl reload nero` is not available. To apply a new configuration:

```bash
sudo -u nero nero check -c /etc/nero/nero.toml
sudo systemctl restart nero
```

During `systemctl stop`, `SIGTERM` triggers graceful shutdown: listeners stop accepting, in-flight requests drain up to `runtime.shutdown_timeout` (30s default), and the process exits 0. The admin listener reports `503 {"status":"shutting_down"}` while draining, so health checks can notice.

### Observability

- Logs (including access logs) are JSON lines on stdout and therefore go to the journal. `journalctl -u nero -f` follows them; `journalctl -u nero -o cat` removes the systemd prefix. Configure `logging.format = "text"` if you prefer key=value lines.
- `curl http://127.0.0.1:9090/__internal/health` and `/__internal/stats` are available from the host. Admin requests are not counted in the metrics. For remote monitoring, prefer a local scraper or an SSH tunnel to loopback over binding the admin listener to a public interface.
- NERO does not write its own log files. Use journald/container logging and rotation.

### Upgrading

1. Build/copy the new binary and run `nero check -c /etc/nero/nero.toml` as the service user before restarting.
2. Install the binary (for example to `/usr/local/bin/nero`), then `sudo systemctl restart nero`. There is no in-place reload; `SIGHUP` is not handled. `nero version` reports the running version only when invoked on the new binary, and `/__internal/health` includes the version the running process was built from.

### Permissions and security checklist

- Run as an unprivileged user; use `CAP_NET_BIND_SERVICE` only when binding low ports.
- TLS keys: mode 0600 (or 0400) and owned by the service user; the unit's hardening and `nero check` warnings help catch mistakes.
- Keep `http.trusted_proxies` limited to your own load balancers/proxies. Anyone in that list can set the client IP used for access rules and logs via `X-Forwarded-For`.
- `limits.max_connections`, `limits.max_body_size`, header limits, and timeouts protect the process from abusive clients. `LimitNOFILE` in the unit should be at least comfortably above `max_connections` plus admin and upstream connections.
- The admin listener is unauthenticated; keep it on loopback or behind a firewall.
- Use `http.unknown_host = "reject"` when all host names are known, to avoid serving the wrong virtual host for typos/bots.
- NERO does not check certificate expiry at startup in 0.1.0; monitor expiry externally.

## 3. Container image (optional)

[deploy/Dockerfile](../deploy/Dockerfile) builds a small runtime image from a pinned Rust 1.85 builder and `debian:bookworm-slim` (with CA certificates), adds an unprivileged `nero` user (UID/GID 10001), copies only the `nero` binary, and runs it with a bind-mounted configuration. The image is an optional convenience for the release deployment guide; container support (OPS-02) is a P1 requirement.

Build from the repository root:

```bash
docker build -f deploy/Dockerfile -t nero:0.1.0 .
```

Prepare a container-oriented config next to the site. Use paths inside the container, and keep the admin listener on loopback (or bind it to `0.0.0.0` only if you can restrict access):

```toml
config_version = 1

[admin]
enabled = true
listen = "127.0.0.1:9090"

[[servers]]
listen = ["0.0.0.0:8080"]
server_names = ["localhost", "example.com"]

[[servers.routes]]
path_prefix = "/"
root = "/var/www/site"
```

Run it:

```bash
docker run --rm --name nero \
  -p 127.0.0.1:8080:8080 \
  -v "$PWD/nero.toml:/etc/nero/nero.toml:ro" \
  -v "$PWD/site:/var/www/site:ro" \
  nero:0.1.0
```

- The config and site are bind-mounted read-only. The container runs as UID/GID 10001; make sure mounted files are readable by that UID (for example `chmod 755` on directories and `644` on files). For TLS keys, `chown 10001:10001` the key on the host and `chmod 600`; otherwise the container cannot read it.
- Inside the container, `root`, `tls.cert`, and `tls.key` must point at container paths (`/var/www/site`, `/etc/nero/certs/...`). Host paths in the config are meaningless inside the container.
- Use high ports in the container (8080/8443) and publish them (`-p 80:8080 -p 443:8443` on the host if needed). The image does not grant `CAP_NET_BIND_SERVICE`; binding low ports inside the container as the unprivileged user depends on the container runtime's `net.ipv4.ip_unprivileged_port_start` setting. The example publishes only on loopback for safety; expose publicly only with a deliberate `-p 0.0.0.0:...` or a front proxy.
- The admin listener defaults to loopback inside the container and is not reachable through published ports. Scrape it from inside the container network (for example a sidecar sharing the network namespace) or bind it to `0.0.0.0` and reach it over an internal Docker network without publishing the port. There is no authentication.
- Logs go to stdout: `docker logs -f nero`. The container stops gracefully on `docker stop` (`SIGTERM`, with Docker's own stop timeout; make sure the timeout is longer than `runtime.shutdown_timeout`, or the process is killed before draining). NERO has no reload; recreate the container after changing the config.
- Health check: no `HEALTHCHECK` is baked in because the admin listener is loopback-only by default and the runtime image has no HTTP client. Provide your own check in orchestration if needed (for example an exec probe from inside the container network to `127.0.0.1:9090/__internal/health`).

The Dockerfile needs network access during the build to fetch the Rust toolchain image and crates (`cargo fetch --locked`), and it builds with the declared MSRV (Rust 1.85). If you use a private registry or an air-gapped build, mirror the base images and vendor the crates.

## 4. Common operational notes

- **File descriptor limit** — NERO enforces `limits.max_connections` at accept time. Each data connection, admin connection, and pooled upstream connection uses descriptors. The sample unit sets `LimitNOFILE=65536`; the container inherits Docker's limit (usually high), check it with `ulimit -n` if in doubt.
- **Ports** — with systemd, ports below 1024 need the capability lines in the unit (or a privileged front proxy). Ports above 1024 need no capabilities.
- **Zero-downtime changes** — 0.1.0 has no reload. Restarting the unit briefs drops the listening socket and connections. If you need seamless reloads, wait for 0.2.0 or run multiple instances behind a load balancer (NERO itself does not provide one in 0.1.0).
- **Soak and load** — use `bench/run.sh` and `bench/soak.sh` (see [bench/README.md](../bench/README.md)). The full 72-hour soak has not been run in this repository's baseline environment.
- **Rollback** — keep the previous binary and configuration. Since the configuration is validated before bind, a bad restart exits 1 and systemd's `Restart=on-failure` keeps retrying; keep a known-good copy to restore quickly.
