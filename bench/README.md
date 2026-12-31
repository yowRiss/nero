# NERO benchmarks

Three scripts live here:

| Script | What it does |
| --- | --- |
| [`run.sh`](run.sh) | Short, repeated throughput/latency runs for four scenarios: 1 KiB static, 64 KiB static, ~8 MiB static streaming, and a reverse proxy of the 1 KiB file through a second NERO instance. Also measures startup time and idle RSS. |
| [`soak.sh`](soak.sh) | Sustained load against a static NERO instance with periodic `/proc` RSS/CPU sampling and a memory-stability check. Defaults to 72 hours; a short duration is a smoke test. |
| [`mixed.py`](mixed.py) | Mixed GET/POST traffic through the reverse proxy, NERO and nginx taking turns: CPU time per request, latency, and memory, with access logs on and off. |

The latest local run is recorded in [`RESULTS.md`](RESULTS.md). Raw output from a run is written to `bench/results/<UTC timestamp>/` (ignored by Git) with `bench/results/latest` pointing at the newest run.

## Methodology

The rules below follow the Technical Design (§11). They describe the target measurement setup; `run.sh` is the local, self-contained baseline.

- **Separate load generator machine.** For publishable numbers, run the load generator on a different host over a real network (ideally 10 GbE), not on the server host. `run.sh` runs both on the same machine, so the client, the server, and any background jobs share CPU and memory: treat its numbers as a local regression baseline, not a capacity claim.
- **Constant-rate latency.** Use a constant-rate, open-loop tool such as [`wrk2`](https://github.com/giltene/wrk2) (`wrk2 -R <rate> -D <seconds>`) or [`oha`](https://github.com/hatoo/oha) (`oha -q <rate> -z <seconds>`) for latency at a target rate. `nero-bench` is a closed-loop client: each connection sends its next request only after the previous response completes. It reports the maximum throughput it can sustain and the latency at that throughput. `run.sh` uses it without `--rate`, so it does not measure latency at 70% of peak; use wrk2/oha for that. With 64 connections, coordinated omission is limited but not zero.
- **Identical configurations.** Match TLS (off for the baseline), logging/access logs (off), compression (off), worker/thread settings (`worker_processes auto` / default), keep-alive, and the same four files and request paths. NGINX normally has `sendfile on`; the sample config enables it, which is a real feature difference, not a hidden advantage. NERO's static path is buffered 64 KiB and has no `sendfile`/`io_uring` yet.
- **Repeat and report spread.** Run each measurement at least five times and report the median, minimum, and maximum (the harness does this). A single run is not a result.
- **Record hardware and versions.** Capture `uname -a`, CPU model/core count, memory, kernel, Rust version, NERO version, and build profile. `run.sh` writes this to `system.txt`; CPU frequency scaling, thermal state, and background load on the host affect results.
- **Publish the scripts.** Everything needed to rerun the scenarios is in this directory.

### What `run.sh` does

1. Builds `target/release/nero` and `target/release/nero-bench` (set `OFFLINE=1` to pass `--offline` and use the local crate cache).
2. Refuses to run if any of its ports is already in use.
3. Creates a temporary site directory with deterministic files: `small.txt` (1 KiB), `medium.bin` (64 KiB), `large.bin` (8 MiB); generates NERO configs with access logs disabled and `level = "warn"`, admin enabled on `127.0.0.1:18090` for the main instance, admin disabled for the proxy and upstream instances.
4. Measures **startup time** 10 times: elapsed time from spawning `nero run` (admin disabled) to the first successful TCP connect on its port. Uses a 1 ms poll interval; these samples are wall-clock milliseconds for the whole process launch, not just `main()`.
5. Measures **idle RSS** of a freshly started NERO (admin disabled) one second after its listener opens, from `/proc/<pid>/status` (`VmRSS`, `VmHWM`, threads).
6. Starts the main static instance on `DATA_PORT`, a static upstream on `UPSTREAM_PORT`, and a proxy instance on `PROXY_PORT` (`root` static → proxy `/` → upstream). Waits for each port to accept connections.
7. For each scenario, runs `nero-bench --connections 64 --duration 5 --warmup 1 --json` five times: `/small.txt`, `/medium.bin`, `/large.bin` on `DATA_PORT`, and `/small.txt` through the proxy on `PROXY_PORT`. Warm-up traffic is discarded by the client; measured traffic is 5 s per run. Every run lasts 6 s including warm-up.
8. After the scenarios, records the main instance's RSS (`post_load_rss.json`) and stops all children (SIGTERM, then a bounded wait and SIGKILL fallback).
9. Aggregates the raw JSON into `summary.json` and `summary.tsv` (median/min/max/spread per metric) and prints a summary table.

### `nero-bench` client

`nero-bench` (in [`src/bin/nero-bench.rs`](../src/bin/nero-bench.rs)) is a plain HTTP/1.1, keep-alive load generator built from the repository's existing dependencies:

- Each worker owns one TCP connection: connect, send `GET <path> HTTP/1.1`, `Host`, optional `--header` lines, read the complete response (status, headers, `Content-Length` or chunked body; no-body statuses handled), then send the next request. If the server sends `Connection: close`, it reconnects.
- Request latency is measured from just before writing a request to the last byte of its response. Connection setup is excluded from latency; a reconnect is counted as an error only if a request attempt fails.
- Warm-up traffic is not recorded. Errors are transport/protocol/timeout failures and reconnects; non-2xx responses are counted separately. The benchmark reports both.
- Latency samples are kept per worker in a bounded reservoir; at most 1,000,000 samples are retained across all connections. `latency_samples_stored` reports how many were used for the percentiles. `p50`/`p95`/`p99` are nearest-rank over the retained samples.
- Usage:

  ```bash
  ./target/release/nero-bench --url http://127.0.0.1:18080 --path /small.txt \
      --connections 64 --duration 5 --warmup 1 --json
  ```

  `--host` is an alias for `--url`; a URL without a scheme is treated as `http://`. Only plain HTTP is supported (no TLS or HTTP/2). `--post-percent` adds JSON `POST` requests, `--rate` sends at a fixed total rate, and `--serve ADDR` runs a JSON upstream (see [Mixed proxy benchmark](#mixed-proxy-benchmark)). `--duration`, `--warmup`, `--connections`, `--path`, `--timeout`, and repeatable `--header "Name: value"` are available (`nero-bench --help`). Output is either a short human summary or one JSON object with `--json`.
- The client and the server share the host in `run.sh`. With high request rates the client can itself become the bottleneck, especially for the 1 KiB scenario. Compare against a client-only run or use a separate host before drawing conclusions.

### Environment variables for `run.sh`

| Variable | Default | Meaning |
| --- | --- | --- |
| `DATA_PORT` | `18080` | Main static listener (scenarios small/medium/large). |
| `ADMIN_PORT` | `18090` | Admin listener of the main instance. |
| `PROXY_PORT` | `18081` | Reverse-proxy listener (scenario proxy). |
| `UPSTREAM_PORT` | `18082` | Static upstream behind the proxy. |
| `STARTUP_PORT` | `18083` | Port used for startup/idle measurements. |
| `CONNECTIONS` | `64` | Concurrent keep-alive connections. |
| `DURATION` | `5` | Measured seconds per run. |
| `WARMUP` | `1` | Warm-up seconds per run. |
| `RUNS` | `5` | Runs per scenario. |
| `STARTUP_ITERATIONS` | `10` | Startup-time iterations. |
| `OFFLINE` | `0` | Pass `--offline` to cargo; set `1` when crates are already cached (the baseline was built this way). |
| `SKIP_BUILD` | `0` | `1` reuses the already-built release binaries. |
| `KEEP` | `0` | `1` keeps the temporary data/config directory for inspection. |

Example quick check: `RUNS=1 DURATION=2 WARMUP=0 SKIP_BUILD=1 bench/run.sh`. Ports can be moved, e.g. `DATA_PORT=28080 ADMIN_PORT=28090 PROXY_PORT=28081 UPSTREAM_PORT=28082 STARTUP_PORT=28083 bench/run.sh`.

### Outputs

In `bench/results/<timestamp>/`:

- `raw/<scenario>-<run>.json` — one `nero-bench --json` object per run.
- `summary.json` — per-scenario: run count, RPS median/min/max/spread, latency avg/p50/p95/p99 median/min/max, p99 min/max, errors, non-2xx, body bytes and MiB/s medians, retained sample counts.
- `summary.tsv` — the summary table as tab-separated values.
- `system.txt` — date, hostname, `uname -a`, `nproc`, `lscpu`, memory, cargo/rustc/nero versions, harness settings, load average at start and end.
- `startup.json` — startup samples and median/min/max (ms).
- `idle_rss.json` — idle `VmRSS`/`VmHWM`/thread count with admin disabled.
- `post_load_rss.json` — main instance RSS after the scenarios (admin enabled, access log disabled).
- `logs/{main,upstream,proxy,idle}.log` — NERO startup/error logs. With access logs disabled and `level = "warn"` these are normally empty.

## Mixed proxy benchmark

`bench/mixed.py` models a web application: 300 keep-alive connections, 70% `POST` with JSON bodies of 200–1000 bytes and 30% `GET`, browser-sized request headers, proxied to a local JSON upstream.

```bash
cargo build --release
bench/mixed.py                                       # A: 5,000 requests/s, upstream answers at once
bench/mixed.py --rate 1100 --upstream-delay 240      # B: a slow application, ~270 requests waiting
bench/mixed.py --rate 0 --upstream-delay 250         # C: back to back, connections move in step
bench/mixed.py --nginx /path/to/nginx --nero /path/to/other/nero --variants nero:on,nginx:on
```

- **Fixed rate.** Both servers handle the same requests in the same time, so CPU time per request is comparable. A request that waits for the previous one on its connection counts the wait as latency.
- **CPU time** is read from the scheduler (`/proc/<pid>/task/*/schedstat`) for all threads and processes of the server, divided by all requests including the warm-up. The user/system split has a 10 ms resolution and is less precise than the total.
- **Pinning.** The server and the client with the upstream run on separate CPUs. On hybrid Intel CPUs the server gets the E-cores. Compare results only when they used the same CPUs.
- **Runs** alternate between servers with a fresh process each time; the table shows the median and the range of 5 rounds.
- **Memory** is read while all connections are open. PSS counts shared pages once and is the fair figure for nginx's several processes; RSS counts them once per process.
- **nginx** uses upstream `keepalive`, HTTP/1.1 with an empty `Connection` header, in-memory body buffers, and a JSON log with the same fields. `nginx:on` writes every line at once, `nginx:buffered` uses `buffer=32k flush=1s`.
- **`log lost`** compares the number of access-log lines with the number of requests, because NERO drops records when its queue is full.

Every run writes `results.json` (settings, summary, and each run) and `summary.md` to `bench/results/mixed-<timestamp>/`.

## Soak harness

`bench/soak.sh` runs `nero-bench` for a configurable duration against a static NERO instance (1 KiB file, 64 connections, access logs off, admin disabled), sampling `/proc/<pid>/status` (`VmRSS`, `VmHWM`, threads) and `/proc/<pid>/stat` (user+system CPU ticks) every `SOAK_SAMPLE_INTERVAL` seconds into `samples.csv`. It computes CPU%, RSS baseline/last/min/max, growth, and a pass/fail check:

- server still alive at the end;
- zero load-generator errors and non-2xx responses;
- at least one request;
- last RSS is no more than `max(SOAK_MAX_GROWTH_MIB, SOAK_MAX_GROWTH_PCT% of baseline)` above the baseline (baseline is the first sample at or after `SOAK_RSS_SETTLE_SECONDS`, default 10 s).

The 16 MiB / 10% threshold is a heuristic for smoke tests and a backstop for a long soak, not a proven allocator-leak criterion; inspect `samples.csv` and the full `soak_summary.json`.

```bash
SOAK_DURATION=60s bench/soak.sh                     # smoke test, ~60s
SOAK_DURATION=30m SOAK_SAMPLE_INTERVAL=10 bench/soak.sh
SOAK_DURATION=72h bench/soak.sh                     # full soak (not yet run)
```

Environment: `SOAK_DURATION` (`72h` default; accepts `<number>[s|m|h]`, e.g. `60s`), `SOAK_CONNECTIONS` (64), `SOAK_SAMPLE_INTERVAL` (60 s; shortened automatically for short runs), `SOAK_WARMUP` (0 s, added to wall time), `SOAK_PORT` (18086), `SOAK_MAX_GROWTH_MIB` (16), `SOAK_MAX_GROWTH_PCT` (10), `SOAK_RSS_SETTLE_SECONDS` (10), `OFFLINE`, `SKIP_BUILD`. Output goes to `bench/results/soak-<timestamp>/` (`samples.csv`, `soak_summary.json`, `bench.json`, `bench.err`, `server.log`, `soak.txt`) with `bench/results/soak-latest` pointing at the newest run.

**The full 72-hour soak has not been run in this environment.** A short smoke run is recorded in [RESULTS.md](RESULTS.md); it validates the harness, not 72-hour stability.

## Comparing with NGINX and Caddy

Sample equivalent configurations are provided:

- [`nginx.conf`](nginx.conf) — three servers on the same ports as `run.sh`: static on 18080, static upstream on 18082, reverse proxy on 18081; `access_log off`, `sendfile on`, keep-alive on.
- [`Caddyfile`](Caddyfile) — the same layout with `admin off` and `auto_https off`, logs discarded.

A comparison **has** been run on a separate instabox Linux VM (see the "Remote comparison on instabox" section of [`RESULTS.md`](RESULTS.md)); raw per-run summaries are in [`instabox-2026-12-29.json`](instabox-2026-12-29.json). To reproduce it on another host:

1. Create the shared files in a path both servers can read, for example:

   ```bash
   sudo mkdir -p /var/www/nero-bench/site
   python3 - <<'PY'
   import os
   site = "/var/www/nero-bench/site"
   for name, size, unit in [
       ("small.txt", 1024, b"NERO small static file\n"),
       ("medium.bin", 64 * 1024, b"0123456789abcdef"),
       ("large.bin", 8 * 1024 * 1024, b"NERO-LARGE-FILE-0123456789abcdef\n"),
   ]:
       with open(os.path.join(site, name), "wb") as f:
           f.write((unit * (size // len(unit) + 1))[:size])
   PY
   ```

2. Edit `root`/`root *` paths in the sample configs to `/var/www/nero-bench/site` (the samples already use that path). The default ports match `run.sh`; change both the server configs and the harness ports if 18080–18082 are taken.
3. Start one server at a time, never both on the same ports:

   ```bash
   nginx -c "$PWD/bench/nginx.conf"
   # or
   caddy run --config bench/Caddyfile --adapter caddyfile
   ```

4. Run the same client from the same machine (or, preferably, a separate load-generator machine):

   ```bash
   # NERO in-repo client, same parameters for every server
   ./target/release/nero-bench --url http://127.0.0.1:18080 --path /small.txt --connections 64 --duration 5 --warmup 1 --json
   # or constant-rate tools against the same paths/ports:
   wrk2 -t4 -c64 -d30s -R20000 --latency http://127.0.0.1:18080/small.txt
   oha --no-tui -z 30s -c 64 -q 20000 http://127.0.0.1:18080/small.txt
   ```

5. For each tool and scenario, collect at least 5 runs, take the median, and record min/max. Record the hardware, kernel, versions, and exact configs. Keep logging, TLS, and compression consistent. For a publishable comparison, run the load generator on a separate machine and use constant-rate latency (wrk2/oha) at 70% of peak, as required by the PRD.
6. Remember that `run.sh`'s `large` scenario is 8 MiB (not the 100 MiB "Large transfer" in the Technical Design) so that a single local run finishes in reasonable time. Add a 100 MiB scenario and a longer duration for a full comparison.

## What is NOT yet measured

- **10,000 concurrent connections** and new-connections-per-second (keep-alive off, with and without TLS). `run.sh` uses 64 connections by default; 10k connections and the associated memory-per-connection target have not been tested here.
- **TLS throughput/latency.** `nero-bench` is plain HTTP only; use `wrk`/`oha` with TLS support for `https://` listeners.
- **72-hour soak.** The harness exists and a smoke run was recorded; the full soak has not been run.
- **NGINX and Caddy comparisons.** Done on the instabox VM (see `RESULTS.md`); the local baseline run did not include them.
- **Sustained 30-minute CPU/memory runs, peak memory, and network throughput** on a separate load-generator host.
- **ARM64 performance.** ARM64 is built and tested in CI only; no numbers here.
- **Monitoring overhead** (the <2% target) and pressure tests for file-descriptor exhaustion, slow clients, or fuzzing.

Any missing measurement should be added to `RESULTS.md` with the same environment details and caveats, not inferred from the existing table.
