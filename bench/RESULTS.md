# NERO benchmark results — local baseline

This file records **one** real run of the in-repo harness. It is a local, single-machine baseline for regression checking, **not** the full benchmark suite from the Technical Design (§11). Read the [caveats](#caveats) before quoting any number.

| | |
| --- | --- |
| Run (UTC) | 2026-12-28 09:12:43 → 09:14:46 |
| Harness | `bench/run.sh` (defaults: `RUNS=5`, `DURATION=5`, `WARMUP=1`, `CONNECTIONS=64`) |
| Load generator | in-repo `nero-bench`, plain HTTP/1.1, keep-alive, closed-loop |
| Raw output | `bench/results/20261228T091243Z/` (`bench/results/latest` symlink; raw results are git-ignored) |
| Revision | working tree with no git commit at the time of the run |
| Soak smoke | `bench/results/soak-20261228T083941Z/` (20 s, same harness family; also git-ignored) |

## Machine and build

| Item | Value |
| --- | --- |
| Host / kernel | `nick`, Linux `7.3.6-200.fc44.x86_64` (`#1 SMP PREEMPT_DYNAMIC … x86_64`) |
| CPU | 12th Gen Intel Core i3-1215U, 8 logical CPUs (6 cores: 2 P-cores with SMT + 4 E-cores), max 4.4 GHz, 10 MiB L3 |
| RAM | 8 GiB (`MemTotal` 7,833,176 KiB); about 4.5 GiB available at capture |
| Toolchain | rustc 1.100.0, cargo 1.100.0 (Fedora 1.100.0-1.fc44) |
| Server | NERO 0.1.0, release profile (`lto = "thin"`, `codegen-units = 1`, `panic = "unwind"`) |
| Build date | 2026-12-28 (release build immediately before the run) |
| Network | loopback (`127.0.0.1`); client, server, and proxy upstream all on this host |
| Logging | `access_log = false`, `level = "warn"` on all benchmark instances |
| Admin | main instance `127.0.0.1:18090`; disabled for the proxy and upstream instances |
| Load average | 1.96 at start, 28.49 at end of the run (see caveats) |

The dependency lockfile declares a maximum `rust-version` of 1.85.0, and `cargo +1.85.0 check --offline --all-targets` passes locally (including the `nero-bench` binary), so the `rust-version = "1.85"` MSRV is realistic for this tree. The benchmark itself ran with the newer Fedora toolchain above.

## Workload

All scenarios use HTTP/1.1 keep-alive over loopback. The server serves files from a temporary directory; the proxy scenario is NERO → NERO:

| Scenario | Request | File | Notes |
| --- | --- | --- | --- |
| `small` | `GET /small.txt` | 1 KiB | static, single response |
| `medium` | `GET /medium.bin` | 64 KiB | static |
| `large` | `GET /large.bin` | 8 MiB | static, streamed from a 64 KiB buffer; the Technical Design's "Large transfer" scenario is 100 MiB, this run uses 8 MiB |
| `proxy` | `GET /small.txt` on `:18081` → proxy → static NERO on `:18082` | 1 KiB | reverse proxy, same 1 KiB body |

Each worker measures latency from just before writing the request to the last byte of the response. Every scenario was run 5 times; each run is 5 s measured after 1 s of discarded warm-up. All 20 measured runs completed with **0 transport/protocol errors and 0 non-2xx responses**.

## Results

RPS, latency, and spread are computed across the 5 runs of each scenario. Latency columns are medians of the per-run percentiles; the range in parentheses is the min–max across runs. All retained latency samples were used (no run hit the 1,000,000-sample reservoir cap).

| Scenario | RPS median (min–max) | RPS spread | p50 ms | p95 ms | p99 ms (min–max) | avg ms | errors | non-2xx | body throughput median |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| small (1 KiB) | 46,090.8 (45,339.0–48,114.4) | 6.0% | 1.340 | 2.399 | 2.953 (2.854–3.045) | 1.388 | 0 | 0 | 45.0 MiB/s |
| medium (64 KiB) | 18,824.8 (17,162.2–24,492.0) | 38.9% | 3.211 | 6.207 | 7.861 (6.171–9.924) | 3.399 | 0 | 0 | 1,176.6 MiB/s |
| large (8 MiB) | 365.0 (280.4–368.4) | 24.1% | 175.592 | 197.217 | 218.072 (198.598–341.303) | 174.939 | 0 | 0 | 2,920.0 MiB/s |
| proxy (1 KiB) | 21,470.4 (20,091.8–24,568.2) | 20.8% | 2.826 | 5.078 | 6.294 (5.300–8.184) | 2.981 | 0 | 0 | 21.0 MiB/s |

Body throughput is response **body** bytes per second (not wire bytes) and includes only the measured 5 s per run. Requests per measured run ranged from 226,695–240,572 (small), 85,811–122,460 (medium), 1,402–1,842 (large), and 100,459–122,841 (proxy). The 8 MiB scenario's throughput is bounded by memory bandwidth and by sharing 8 logical CPUs between the client and the server; it is not a network throughput measurement.

Per-run RPS, in run order (useful for seeing the variance):

| Scenario | run 1 | run 2 | run 3 | run 4 | run 5 |
| --- | --- | --- | --- | --- | --- |
| small | 48,114.4 | 46,144.2 | 46,090.8 | 45,581.8 | 45,339.0 |
| medium | 24,492.0 | 20,345.0 | 18,415.8 | 18,824.8 | 17,162.2 |
| large | 280.4 | 298.2 | 365.0 | 365.8 | 368.4 |
| proxy | 20,831.8 | 21,470.4 | 20,091.8 | 24,568.2 | 24,417.6 |

The medium, large, and proxy series show a clear downward/upward split that tracks host load during the run (see caveats): the medium run lost ~30% of its RPS between its first and later runs. Treat the small scenario (the most stable in this run) as the most repeatable figure and rerun the others on an idle host.

## Startup time

10 iterations of: spawn `nero run` with admin disabled → first successful TCP connect on its listener, polled at 1 ms. The elapsed time includes process spawn and Python polling overhead. Samples are in `startup.json`.

| Metric | ms |
| --- | --- |
| Median | 2.734 |
| Min | 1.907 |
| Max | 42.463 (first iteration; cold-start outlier, all others 1.9–3.5) |

Every sample is below the PRD's 200 ms startup target and its 50 ms stretch target on this host, but this is a local spawn-to-accept measurement, not a controlled boot-time benchmark.

## Memory

| Measurement | Value |
| --- | --- |
| Idle RSS after startup (admin disabled, 1 s after listener opens) | **5,588 KiB** (≈ 5.5 MiB); `VmHWM` 5,588 KiB; 10 threads |
| Main instance RSS after all four scenarios (admin enabled, access log disabled) | 21,984 KiB (≈ 21.5 MiB); peak `VmHWM` 28,676 KiB; 10 threads |

Idle RSS is below the PRD's 20 MB idle target. The post-load figure is a snapshot after 5 runs of each scenario; it is not a leak test (see the soak smoke below), and it includes pages touched while streaming the 8 MiB file.

**Memory per idle keep-alive connection (ad-hoc, not part of `run.sh`).** A separate lightweight check on the same host and release binary opened 128 plain-HTTP keep-alive connections (each completed one `GET /index.html` of 1 KiB and then stayed idle), reading `VmRSS` from `/proc`. RSS went from 5,540 KiB idle to 8,668 KiB with 128 idle connections, a delta of about **24.4 KiB per idle connection** (target: ≤ 32 KiB MVP, ≤ 16 KiB stretch). After closing the connections RSS read 8,872 KiB (allocator retention). This is a rough single-point measurement, not the 10,000-connection PRD goal.

## Soak smoke run (not the 72-hour soak)

The 72-hour soak required by the release criteria has **not** been run. A 20-second smoke run validated the harness and gave:

- Command: `SOAK_DURATION=20s bench/soak.sh` (64 connections, static 15-byte `soak.txt`, access log off, admin disabled, sample every 2 s, 11 samples).
- 988,580 requests, 49,429 RPS, 0 errors, 0 non-2xx; latency avg 1.294 ms, p50 1.249, p95 2.236, p99 2.750 ms.
- Server RSS: baseline 11,708 KiB, last 11,956 KiB, min 9,820, max 11,976, peak `VmHWM` 12,512 KiB; growth +248 KiB (+2.1%), inside the harness's 16 MiB allowance. CPU averaged 527.6% (max 532.4%) of the 8 logical CPUs — about two-thirds of the machine, with client and server sharing it.
- Harness verdict: PASS (`soak_summary.json`); `server_alive: true`, `bench_exit: 0`.

Twenty seconds proves the harness runs and the RSS sampling works; it says nothing about 72-hour stability. The full run is `SOAK_DURATION=72h bench/soak.sh` (or simply `bench/soak.sh`) on a dedicated machine, followed by inspection of `samples.csv` and the RSS trend.

## Caveats

- **Single machine, loopback.** The `nero-bench` client, the NERO server, and (for `proxy`) the proxy and upstream all share 8 logical CPUs on one host. The client can itself be the bottleneck, especially for the small and proxy scenarios, and the large-file numbers are partly memory-bandwidth-bound. These are not capacity-planning numbers. The Technical Design requires a separate load-generator machine for publishable results.
- **Host contention during this run.** The host was shared with other build/test jobs: `/proc/loadavg` was 1.96 at the start and 28.49 at the end of the ~2-minute run. That explains the large spread and the drift in the medium/proxy/large sections; the numbers are genuine but noisy. Rerun `bench/run.sh` on an idle host before quoting.
- **No NGINX or Caddy comparison.** Neither was installed in this environment, so the RPS targets "at least 70% of NGINX" (static) and "at least 70% of NGINX" (proxy) are **not evaluated** here. Sample equivalent configs are in [`nginx.conf`](nginx.conf) and [`Caddyfile`](Caddyfile); see [bench/README.md](README.md).
- **No 10,000-connection run.** The harness used 64 connections. The PRD's 10,000-connection / zero-error goal and memory-per-connection target are not measured. No new-connections-per-second (keep-alive off) or TLS benchmark was run either (`nero-bench` is plain HTTP only).
- **No 72-hour soak.** Only the 20-second smoke above. 30-minute sustained CPU/memory runs, FD-exhaustion tests, and fuzzing were not run.
- **Short, closed-loop runs.** 5 s measured per run (1 s warm-up). `nero-bench` is closed-loop: high latencies are partly an artifact of the client sending the next request only after the previous response, and there is limited coordinated-omission coverage. Constant-rate latency at 70% of peak requires `wrk2` or `oha` on a separate host, per the Technical Design.
- **Logging is off** in the benchmark configs (`access_log = false`, `level = "warn"`). The default access-log path, with its bounded queue and stdout writer, was not measured under load.
- **No TLS, no ARM64, no monitoring-overhead measurement.** TLS throughput/latency, ARM64 performance, the <2% monitoring overhead goal, and the 72-hour soak remain unmeasured. ARM64 is built and tested in CI only.
- **Workload size.** The large scenario is 8 MiB, not 100 MiB, and every scenario hits a warm page cache after the first request; cold-cache/disk-bound behavior is not represented.
- **No commit.** The repository had no git commit when the run was made, so the raw files cannot be tied to a commit hash; the run used the working tree at that time.

## Reproduce

On an idle machine:

```bash
# release build + 4 scenarios × 5 runs × 5 s, 64 connections
bench/run.sh

# a short soak smoke (full soak: omit SOAK_DURATION or set 72h)
SOAK_DURATION=60s bench/soak.sh
```

Raw artifacts for this run: `bench/results/20261228T091243Z/` (`summary.json`, `summary.tsv`, `raw/`, `startup.json`, `idle_rss.json`, `post_load_rss.json`, `system.txt`, `logs/`) and `bench/results/soak-20261228T083941Z/` (`soak_summary.json`, `samples.csv`, `bench.json`, `server.log`, `soak.txt`). Those directories are ignored by Git; this file is the durable record.
