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

## Fast path comparison on instabox (2026-12-29, current code)

This section supersedes the older comparison below for the current code.

| | |
| --- | --- |
| Machine | instabox `nero-linux`: AMD EPYC, 4 vCPU, 8 GiB RAM, kernel `6.18.60-instabox`, ext4 |
| NERO | working tree after `75329e1` with the fast path (release, `lto = "fat"`, rustc 1.99.0) |
| NGINX / Caddy | 1.31.11 / 2.11.9 in Docker with host networking; proxy upstream: a separate NGINX |
| Load | 64 keep-alive connections, 5 interleaved rounds of 2 s, logging off |

Median RPS, median p99 in parentheses; 0 errors and 0 non-2xx in all runs.

`wrk` (2 threads):

| Scenario | NERO | NGINX | NGINX + `open_file_cache` | Caddy | NERO vs best NGINX |
| --- | --- | --- | --- | --- | --- |
| Static, 1 KiB | 353,226 (1.57 ms) | 287,268 (3.91 ms) | 265,681 (3.82 ms) | 65,638 (10.71 ms) | **123%** |
| Static, 64 KiB | 150,589 (3.78 ms) | 129,017 (41.75 ms) | 135,778 (42.05 ms) | 32,089 (12.72 ms) | **111%** |
| Static, 8 MiB | 1,986 (54.91 ms) | 1,846 (62.94 ms) | 1,872 (99.04 ms) | 467 (444.47 ms) | **106%** |
| Reverse proxy, 1 KiB | 132,611 (3.73 ms) | – | 106,749 (3.50 ms) | 29,908 (10.23 ms) | **124%** |
| HTTPS static, 1 KiB | 245,126 (3.71 ms) | 182,189 (3.87 ms) | 219,692 (4.15 ms) | – | **112%** |
| HTTPS static, 64 KiB | 74,794 (4.44 ms) | 50,034 (5.72 ms) | 50,578 (5.68 ms) | – | **148%** |
| HTTPS static, 8 MiB | 868 (130.72 ms) | 728 (220.85 ms) | 709 (252.64 ms) | – | **119%** |

`nero-bench` (plain HTTP only):

| Scenario | NERO | NGINX | NGINX + `open_file_cache` | Caddy | NERO vs best NGINX |
| --- | --- | --- | --- | --- | --- |
| Static, 1 KiB | 215,370 (0.81 ms) | 207,365 (1.24 ms) | 214,219 (0.87 ms) | 64,818 (5.07 ms) | **101%** |
| Static, 64 KiB | 129,566 (2.02 ms) | 118,411 (2.40 ms) | 117,758 (1.70 ms) | 36,012 (8.24 ms) | **109%** |
| Static, 8 MiB | 3,463 (269.68 ms) | 3,922 (268.06 ms) | 3,735 (267.99 ms) | 546 (372.28 ms) | **88%** |
| Reverse proxy, 1 KiB | 156,298 (1.84 ms) | – | 111,440 (3.07 ms) | 32,213 (8.31 ms) | **140%** |

- **8 MiB over plain HTTP is a tie.** The two clients disagree on who is ahead and the ranges overlap; both servers spend nearly all their time in the kernel's `sendfile`.
- **Files must be on a regular file system.** On tmpfs, HTTPS downloads of 8 MiB were slower than NGINX (615 vs 802 RPS), because tmpfs rejects non-blocking reads and NERO falls back to its blocking pool.
- **10,000 connections** (1 KiB): 193,425 RPS, 0 errors, p99 164 ms, peak RSS 129,140 KiB. The previous code gave 39,650 RPS and 729,276 KiB in the same test.
- **Access log on** (1 KiB, output discarded): 199,037–284,012 RPS in two runs, 40,784–41,294 before.
- Client and servers share 4 vCPUs. Differences below about 10% are not meaningful.

## Hardening (2026-12-31)

Same machine as above. All of this ran on loopback, next to a normal desktop session.

**30-minute soak** (`SOAK_DURATION=30m SOAK_SAMPLE_INTERVAL=10 bash bench/soak.sh`): PASS. 3,960,000 requests at 2,200/s over 308 connections, 3 reloads, 0 errors, 0 non-2xx, 3,960,000 access records, p99 0.893 ms (proxy) and 0.264 ms (static). RSS was 9,648 KiB at the baseline, 9,456 KiB at the end, and 11,668 KiB at most. Fuzzing and tests ran at the same time for part of it. **The 72-hour soak has not been run.**

**Fuzzing.** 15 minutes per target with cargo-fuzz (libFuzzer, AddressSanitizer), at most 4 KiB of input:

| Target | Executions | Findings |
| --- | ---: | --- |
| `request` | 30.6 million | none |
| `framing` | 8.0 million | none |
| `path` | 32.6 million | none |
| `response` | 13.1 million after the fix | one, fixed: the spelling of a repeated `Content-Length` |

**10,000 connections**, 10,000 requests/s through the proxy (70% `POST`), access log on, 3 rounds: 36.7 ms CPU per 1,000 requests (36.0-36.9), p99 0.38 ms (0.36-0.79), 137 MiB RSS or about 13 KiB per connection, no errors, no lost log lines. NGINX was not measured in this setup.

**Final build against NGINX**, scenarios A and B as below, median (range) of 5 rounds, no errors:

| Scenario | | NERO | nginx |
| --- | --- | ---: | ---: |
| A | CPU ms per 1,000 | 31.2 (31.0-32.4) | 40.2 (39.1-40.3) |
| | p99 ms | 0.26 (0.24-3.04) | 0.30 (0.27-0.30) |
| | RSS MiB | 10.6 | 26.3 |
| B | CPU ms per 1,000 | 67.7 (65.8-70.5) | 79.6 (77.2-80.7) |
| | p99 ms | 242.07 | 242.11 |
| | RSS MiB | 12.2 | 27.9 |

**Final build against the build before all performance work**, throughput, median (quartiles) of the ratio within each of 10 rounds. Absolute numbers varied by more than a factor of two during this run, so only the ratios are given:

| Static 1 KiB | with log | Static 64 KiB | Static 8 MiB | Proxy GET | with log | HTTPS 1 KiB | HTTPS 64 KiB | HTTPS 8 MiB |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 97% (93-104) | 113% (108-121) | 101% (100-105) | 100% (99-103) | 98% (95-100) | 113% (108-119) | 99% (97-102) | 101% (97-110) | 103% (102-104) |

## Rate limit, reload, and gzip (2026-12-31)

Same method and machine as the next section. The build with all three features (none of them configured) against the one before them, access log on, median (range) of 5 rounds, no errors:

| Scenario | | Before | After | nginx |
| --- | --- | ---: | ---: | ---: |
| A | CPU ms per 1,000 | 31.1 (29.9–32.3) | 31.3 (30.5–33.5) | 39.4 (38.8–39.6) |
| | p99 ms | 0.28 (0.26–0.99) | 0.28 (0.21–0.95) | 0.31 (0.26–0.79) |
| | RSS MiB | 10.0 | 10.8 | 26.4 |
| B | CPU ms per 1,000 | 71.5 (69.3–74.1) | 71.8 (71.3–74.6) | 83.9 (81.1–86.7) |
| | p99 ms | 242.07 | 242.04 | 242.10 |
| | RSS MiB | 11.5 | 12.2 | 28.4 |

Gzip at level 5, access log off, 32 connections back to back with `h2load --h1`, CPU ms per 1,000 requests, median (range) of 5 rounds:

| Response | NERO | nginx |
| --- | ---: | ---: |
| Static JavaScript, 100 KB | 11.6 (cached; the first round compressed for every request: 1,266) | 1,147 (1,109–1,169) |
| Proxied JSON, 2 KB | 54.4 (53.6–54.6) | **47.1** (46.0–49.0) |
| Proxied JSON, 8 KB | 118.7 (116.6–122.7) | **102.9** (100.8–107.2) |
| Proxied JSON, 100 KB | 1,217.9 (1,203–1,309) | 1,197.6 (1,184–1,217) |

nginx used `gzip on` without `gzip_static`. For small proxied responses NERO needs 15% more CPU than nginx. The table was measured just before the last change, which only affects static files that are not cached yet; medians of the final build were 12.3, 55.5, 120.6, and 1,217.3.

## Mixed GET/POST proxy after moving bodies to the fast path (2026-12-31)

Same method and machine as the section below, at `d500fb9`. "Before" is `43c210c`. CPU ms per 1,000 requests with the access log on, median (range) of 5 rounds; each row was measured with all its servers taking turns. No errors and no lost log lines in any run.

| Change | Scenario | Before the change | After | nginx | nginx, buffered log |
| --- | --- | ---: | ---: | ---: | ---: |
| Bodies on the fast path | A | 65.5 (63.0–67.0) | 38.1 (35.9–38.4) | 41.0 (40.0–43.8) | – |
| | B | 123.5 (119.1–126.3) | 76.4 (74.8–77.7) | 79.6 (77.0–86.0) | – |
| Access log | A | 36.5 (35.9–38.4) | 32.2 (31.1–32.5) | 40.6 (39.5–41.9) | 38.1 (36.6–39.7) |
| | B | 77.6 (75.7–81.8) | 71.4 (69.2–71.7) | 80.2 (75.2–84.2) | 78.4 (77.1–81.0) |

Final build against "Before" and nginx, access log on:

| Scenario | | Before | NERO | nginx |
| --- | --- | ---: | ---: | ---: |
| A | p99 ms | – | 0.25 (0.20–0.28) | 0.30 (0.26–0.33) |
| | RSS / PSS MiB | – | 9.9 / 7.7 | 26.0 / 6.6 |
| B | p99 ms | – | 242.10 (242.06–242.16) | 242.14 (242.10–242.16) |
| | RSS / PSS MiB | – | 11.4 / 9.1 | 28.0 / 8.5 |
| C (`--rate 0 --upstream-delay 250`) | CPU ms per 1,000 | 62.5 (60.9–67.5) | 27.9 (26.4–30.1) | 34.0 (33.0–36.0) |
| | p99 ms | 253.66 | 252.80 | 253.09 |
| | RSS / PSS MiB | 22.8 / 20.4 | 11.9 / 9.5 | 28.3 / 8.6 |
| Back to back, no delay (`--rate 0`) | requests/s | 71,343 | 132,438 | 112,872 |
| | CPU ms per 1,000 | 43.2 (43.0–47.5) | 19.1 (17.2–19.2) | 25.4 (24.4–25.6) |
| | p99 ms | 8.22 (7.17–17.13) | 3.90 (3.59–4.46) | 3.43 (3.27–4.59) |

At full load NERO's p99 is 14% higher than nginx's, with overlapping ranges.

Existing scenarios, 64 connections back to back, median requests/s of 5 rounds of 1 s, "Before" and the new build taking turns (`nero-bench`, HTTPS with `h2load --h1`):

| Scenario | Before | After | |
| --- | ---: | ---: | ---: |
| Static, 1 KiB | 295,211 | 300,231 | 102% |
| Static, 1 KiB, log on | 254,136 | 308,070 | 121% |
| Static, 64 KiB | 161,385 | 160,768 | 100% |
| Static, 8 MiB | 2,267 | 2,373 | 105% |
| Proxy `GET`, 1 KiB | 151,060 | 157,108 | 104% |
| Proxy `GET`, 1 KiB, log on | 135,464 | 151,365 | 112% |
| HTTPS, 1 KiB | 252,133 | 255,011 | 101% |
| HTTPS, 64 KiB | 43,867 | 44,550 | 102% |
| HTTPS, 8 MiB | 398 | 396 | 99% |

## Mixed GET/POST proxy, NERO vs nginx (2026-12-31)

> These numbers are from before request bodies moved to the fast path.

`bench/mixed.py`, 300 connections, 70% `POST`. NERO `43c210c`, nginx 1.30.9 (Fedora), Core i3-1215U, Linux 7.3.6, server on the 4 E-cores, client and upstream on the P-cores. Median (range) of 5 rounds of 2 s after 1 s warm-up; no errors and no lost log lines in any run.

**A: 5,000 requests/s, upstream answers at once** (`bench/mixed.py`)

| Server | CPU ms per 1,000 requests | p50 ms | p99 ms | PSS MiB | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| NERO, log off | 54.9 (53.7–55.5) | 0.15 | 0.31 (0.26–0.32) | 12.3 | 14.7 |
| nginx, log off | 48.6 (46.9–48.9) | 0.18 | 0.36 (0.36–3.06) | 7.2 | 28.4 |
| NERO, log on | 61.9 (59.9–63.7) | 0.15 | 0.29 (0.27–0.32) | 12.5 | 14.8 |
| nginx, log on | 54.7 (52.2–56.2) | 0.20 | 0.37 (0.36–0.37) | 7.2 | 28.4 |
| nginx, buffered log | 51.2 (50.6–52.9) | 0.20 | 0.37 (0.35–0.38) | 7.2 | 28.4 |

**B: 1,100 requests/s, upstream takes 240 ms** (`bench/mixed.py --rate 1100 --upstream-delay 240`)

| Server | CPU ms per 1,000 requests | p50 ms | p99 ms | PSS MiB | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| NERO, log off | 142.8 (133.2–143.4) | 241.32 | 242.21 (242.16–242.27) | 19.1 | 21.4 |
| nginx, log off | 102.1 (96.5–108.9) | 241.35 | 242.18 (242.16–242.19) | 8.9 | 29.9 |
| NERO, log on | 134.1 (131.9–138.9) | 241.27 | 242.14 (242.12–242.21) | 19.2 | 21.5 |
| nginx, log on | 106.7 (102.8–111.8) | 241.36 | 242.20 (242.14–242.26) | 8.9 | 29.9 |
| nginx, buffered log | 102.1 (101.8–104.5) | 241.36 | 242.16 (242.13–242.22) | 9.1 | 30.4 |

NERO uses more CPU than nginx in both: 13% in A and 26% in B with the log on. The cause is the general path. The same load with fewer `POST` requests, log off, at 5,000 requests/s:

| Share of `POST` | NERO | nginx |
| --- | ---: | ---: |
| 0% (fast path only) | 36.0 (29.1–36.8) | 45.5 (36.2–47.1) |
| 10% | 51.6 (49.9–52.9) | 48.2 (45.6–51.0) |
| 70% | 54.9 (53.7–55.5) | 48.6 (46.9–48.9) |

One `POST` moves its connection to the general path for good, so 10% `POST` already costs almost as much as 70%.

In B, the differences between log on and log off are within the variation of the runs.

## Remote comparison on instabox (NERO vs NGINX vs Caddy, 2026-12-29)

> **Outdated, and the proxy comparison is wrong.** These numbers predate the fast path. The NGINX configuration had no upstream `keepalive`, so NGINX opened a new connection per request; with it, NGINX was faster than NERO at that time (95,558 vs 66,146 RPS).

A second run on a dedicated Linux VM (instabox sandbox, NOT the local workstation) compares NERO against NGINX and Caddy with one identical harness. Raw artifacts were left on the sandbox; the durable numbers are below.

| | |
| --- | --- |
| Sandbox | instabox `sf-android` (Debian trixie, x86_64), AMD EPYC, 4 vCPU (1 thread/core), 8 GiB RAM |
| Kernel | `6.18.60-instabox-android` |
| NERO revision | `ec9f306` (release, `lto=thin`, `codegen-units=1`) |
| Toolchain | rustc 1.99.0 / cargo 1.99.0 |
| NGINX | `nginx:alpine` 1.31.11 in Docker (host network), `bench/nginx.conf` |
| Caddy | `caddy:2-alpine` 2.11.9 in Docker (host network), `bench/Caddyfile` |
| Load generator | in-repo `nero-bench`, same binary for all three engines, 64 keep-alive connections, 5 x 5 s measured after 1 s warm-up |
| Workload | `small` 1 KiB, `medium` 64 KiB, `large` 8 MiB, `proxy` 1 KiB through each engine's reverse proxy to its own static upstream |
| Logging | disabled/error-level on all engines |

Latency columns are the median of the 5 per-run percentiles; `RPS` is the median of the 5 runs (min-max in parentheses).

| Engine | small (1 KiB) | medium (64 KiB) | large (8 MiB) | proxy (1 KiB) |
| --- | --- | --- | --- | --- |
| NERO | 55,062 RPS (52,994-55,895), p99 2.79 ms | 36,085 (16,239-43,093), p99 4.90 ms | 672 (495-727), p99 124 ms | 41,841 (38,139-46,508), p99 3.24 ms |
| NGINX | 242,710 (204,163-245,492), p99 1.12 ms | 130,050 (123,577-135,088), p99 2.40 ms | 4,702 (1,885-4,915), p99 33.9 ms | 15,041 (14,547-15,301), p99 45.5 ms |
| Caddy | 55,465 (47,148-59,715), p99 6.81 ms | 36,042 (24,267-37,855), p99 9.97 ms | 720 (686-741), p99 325 ms | 22,172 (20,903-23,319), p99 9.90 ms |

NERO as a percentage of the other engines (median RPS):

| Scenario | vs NGINX | vs Caddy |
| --- | --- | --- |
| small static | 22.7% | 99.3% |
| medium static | 27.7% | 100.1% |
| large static | 14.3% | 93.3% |
| proxy | **278.2%** | **188.7%** |

All runs: 0 transport errors, 0 non-2xx responses. Key observations:

- **Static serving**: NERO matches Caddy and is far behind NGINX (which uses `sendfile`/`tcp_nopush`; NERO streams through a 64 KiB userspace buffer). The PRD MVP target of "at least 70% of NGINX" for static is **not met** on this workload; the documented reason is the buffered streaming path (`sendfile`/`io_uring` is a later phase). NERO beats Caddy on large-file p99 (124 ms vs 325 ms).
- **Reverse proxy**: NERO is the fastest of the three on this 1 KiB keep-alive proxy workload (278% of NGINX, 189% of Caddy), because it is a small in-process Rust proxy with pooled upstream connections, while NGINX/Caddy add their own connection management layers.
- **Host noise**: the medium-64 KiB NERO min of 16,239 RPS is a single outlier (other runs 27k-43k); the shared VM is burstable, so spreads on medium/large are wide. Rerun on an idle host before quoting the exact numbers.

### Per-request optimizations measured during this comparison

The first instabox run (before the optimizations below) gave NERO 28,563 RPS small / 19,827 medium / 364 large / 23,361 proxy. Three surgical changes were made and re-measured:

1. **Static metadata cache** (`src/static.rs`): resolved file metadata is kept for 1 s in a bounded (4096-entry) map so repeat requests skip `canonicalize` + `stat` blocking-pool hops; containment checks are still performed before caching. Small static: 28.6k -> 46.2k RPS; proxy: 23.4k -> 31.0k.
2. **Cached `Server` header value** (`src/http_util.rs`): the `nero/0.1.0` header value is built once instead of formatting a new string per response.
3. **Borrowed MIME types and lazy access log** (`src/http_util.rs`, `src/server.rs`): `mime_for_path` returns a `Cow<str>` (no allocation for built-ins), and the access-log record vec is not built at all when `access_log = false`.

Small static after all three: **55.1k RPS** (+93% vs the first run); medium 19.8k -> 36.1k; large 364 -> 672; proxy 23.4k -> 41.8k.

### 10,000 concurrent connections (instabox)

With `ulimit -n 65536`, `limits.max_connections = 20000`, logging off and a 1 KiB static file:

| Metric | Value |
| --- | --- |
| Connections | 10,000 keep-alive |
| RPS (5 s measured, 2 s warm-up) | 33,356 |
| Errors / non-2xx | **0 / 0** |
| Latency | avg 296 ms, p50 366 ms, p95 783 ms, p99 851 ms (closed-loop client) |
| Server RSS after load | 583,612 KiB (~570 MiB, ~58 KiB per active connection including buffers) |

This meets the "0 errors at 10,000 connections" MVP target on this VM; the per-connection figure is for *active* connections under closed-loop load, not idle ones, and is dominated by the client's own socket buffers sharing the same 8 GiB.

### Startup, idle RSS and soak on instabox

- **Startup** (spawn -> first successful TCP accept, 10 iterations): median **2.46 ms**, min 1.92 ms, max 4.26 ms.
- **Idle RSS** (admin disabled, 1 s after listener opens): **5,456 KiB** (~5.3 MiB), 6 threads (4 vCPU).
- **Soak smoke** (`SOAK_DURATION=20s`, 64 connections, access log off): 737,723 requests, 36,886 RPS, 0 errors; RSS baseline 11,672 KiB -> last 12,512 KiB (+840 KiB, +7.2%), PASS. Not a 72-hour soak.
- **Post-load RSS** after all four benchmark scenarios: 18,068 KiB, peak `VmHWM` 31,328 KiB.

### Instabox caveats

- The sandbox is shared with the harness client and, for NGINX/Caddy, a Docker container on the same host; all three engines were measured the same way, but this is still a single-host closed-loop setup (not the separate-load-generator methodology of Technical Design §11).
- NGINX/Caddy ran in Docker with `--network host`; Docker adds minimal overhead to the *server* side but the client (`nero-bench`) runs natively on the host, same for all three.
- The box was reused from a pre-existing sandbox (free-plan quota: 1 sandbox), not a fresh one; its kernel/CPU are as listed above.
- Only 64 connections were used for the engine comparison; the 10k test was NERO-only.

## Caveats

- **Single machine, loopback.** The `nero-bench` client, the NERO server, and (for `proxy`) the proxy and upstream all share 8 logical CPUs on one host. The client can itself be the bottleneck, especially for the small and proxy scenarios, and the large-file numbers are partly memory-bandwidth-bound. These are not capacity-planning numbers. The Technical Design requires a separate load-generator machine for publishable results.
- **Host contention during this run.** The host was shared with other build/test jobs: `/proc/loadavg` was 1.96 at the start and 28.49 at the end of the ~2-minute run. That explains the large spread and the drift in the medium/proxy/large sections; the numbers are genuine but noisy. Rerun `bench/run.sh` on an idle host before quoting.
- **NGINX/Caddy comparison**: the local baseline below has no comparison, but the separate instabox run above does (NERO ~23-28% of NGINX on static, ~99-100% of Caddy, for the old code; see the fast path comparison for current numbers).
- **Local 10,000-connection run**: not done locally (the harness used 64 connections); the instabox run above did 10,000 connections with 0 errors. New-connections-per-second (keep-alive off) and TLS throughput were not benchmarked (`nero-bench` is plain HTTP only).
- **No 72-hour soak.** Only the 20-second smoke above. 30-minute sustained CPU/memory runs, FD-exhaustion tests, and fuzzing were not run.
- **Short, closed-loop runs.** 5 s measured per run (1 s warm-up). `nero-bench` is closed-loop: high latencies are partly an artifact of the client sending the next request only after the previous response, and there is limited coordinated-omission coverage. Constant-rate latency at 70% of peak requires `wrk2` or `oha` on a separate host, per the Technical Design.
- **Logging is off** in the benchmark configs (`access_log = false`, `level = "warn"`). The default access-log path, with its bounded queue and stdout writer, was not measured under load.
- **No ARM64, no monitoring-overhead measurement.** ARM64 performance, the <2% monitoring overhead goal, and the 72-hour soak remain unmeasured. ARM64 is built and tested in CI only.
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
