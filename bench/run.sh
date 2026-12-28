#!/usr/bin/env bash
# NERO benchmark harness: static small/medium/large + reverse proxy.
#
# Usage:
#   bench/run.sh                 # 5 runs x 5 s, 64 keep-alive connections
#   RUNS=3 DURATION=5 bench/run.sh
#   CONNECTIONS=100 DURATION=10 WARMUP=2 bench/run.sh
#   SKIP_BUILD=1 bench/run.sh    # reuse the already-built release binaries
#
# Every knob can be overridden through the environment:
#   DATA_PORT=18080 ADMIN_PORT=18090 PROXY_PORT=18081 UPSTREAM_PORT=18082
#   CONNECTIONS=64 DURATION=5 WARMUP=1 RUNS=5 STARTUP_ITERATIONS=10
#   OFFLINE=1 (pass --offline to cargo; use it when the crates are already cached)
#   OFFLINE=0 (default: cargo may fetch crates)
#   SKIP_BUILD=0 KEEP=0
#
# Output is written to bench/results/<UTC timestamp>/ and the latest run is
# pointed to by bench/results/latest. Benchmarks run the client and the server
# on the same machine: treat the numbers as a local regression baseline, not
# as a comparison with NGINX or Caddy (see bench/README.md).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

DATA_PORT="${DATA_PORT:-18080}"
ADMIN_PORT="${ADMIN_PORT:-18090}"
PROXY_PORT="${PROXY_PORT:-18081}"
UPSTREAM_PORT="${UPSTREAM_PORT:-18082}"
STARTUP_PORT="${STARTUP_PORT:-18083}"

CONNECTIONS="${CONNECTIONS:-64}"
DURATION="${DURATION:-5}"
WARMUP="${WARMUP:-1}"
RUNS="${RUNS:-5}"
STARTUP_ITERATIONS="${STARTUP_ITERATIONS:-10}"
OFFLINE="${OFFLINE:-0}"
SKIP_BUILD="${SKIP_BUILD:-0}"
KEEP="${KEEP:-0}"

CARGO="${CARGO:-cargo}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in
  /*) ;;
  *) TARGET_DIR="$ROOT/$TARGET_DIR" ;;
esac
NERO="$TARGET_DIR/release/nero"
BENCH="$TARGET_DIR/release/nero-bench"

say() { printf '%s\n' "$*" >&2; }
die() {
  say "error: $*"
  exit 1
}

for value in "$DATA_PORT" "$ADMIN_PORT" "$PROXY_PORT" "$UPSTREAM_PORT" "$STARTUP_PORT"; do
  case "$value" in
    ''|*[!0-9]*) die "port \"$value\" is not a number" ;;
  esac
  if (( value < 1 || value > 65535 )); then
    die "port \"$value\" is out of range (1-65535)"
  fi
done
if [[ "$DATA_PORT" == "$ADMIN_PORT" || "$DATA_PORT" == "$PROXY_PORT" ||
      "$DATA_PORT" == "$UPSTREAM_PORT" || "$DATA_PORT" == "$STARTUP_PORT" ||
      "$ADMIN_PORT" == "$PROXY_PORT" || "$ADMIN_PORT" == "$UPSTREAM_PORT" ||
      "$ADMIN_PORT" == "$STARTUP_PORT" || "$PROXY_PORT" == "$UPSTREAM_PORT" ||
      "$PROXY_PORT" == "$STARTUP_PORT" || "$UPSTREAM_PORT" == "$STARTUP_PORT" ]]; then
  die "all of DATA_PORT, ADMIN_PORT, PROXY_PORT, UPSTREAM_PORT and STARTUP_PORT must differ"
fi
[[ "$RUNS" =~ ^[0-9]+$ ]] || die "RUNS must be a positive integer"
[[ "$DURATION" =~ ^[0-9]+$ ]] || die "DURATION must be a positive integer"
(( RUNS >= 1 )) || die "RUNS must be at least 1"
(( DURATION >= 1 )) || die "DURATION must be at least 1 second"
[[ "$CONNECTIONS" =~ ^[0-9]+$ ]] || die "CONNECTIONS must be a positive integer"
(( CONNECTIONS >= 1 )) || die "CONNECTIONS must be at least 1"
[[ "$STARTUP_ITERATIONS" =~ ^[0-9]+$ ]] || die "STARTUP_ITERATIONS must be an integer"

command -v python3 >/dev/null 2>&1 || die "python3 is required (aggregation and port checks)"

port_in_use() {
  python3 - "$1" <<'PY'
import socket
import sys
port = int(sys.argv[1])
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    sock.bind(("127.0.0.1", port))
except OSError as exc:
    print(f"port {port} is not available: {exc}", file=sys.stderr)
    sys.exit(1)
finally:
    sock.close()
PY
}

for port in "$DATA_PORT" "$ADMIN_PORT" "$PROXY_PORT" "$UPSTREAM_PORT" "$STARTUP_PORT"; do
  port_in_use "$port" || die "port $port is already in use; choose another port via the environment (e.g. DATA_PORT=...)"
done

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------
if [[ "$SKIP_BUILD" != "1" ]]; then
  build_args=(build --release --bin nero --bin nero-bench)
  if [[ "$OFFLINE" == "1" ]]; then
    build_args+=(--offline)
  fi
  say "building release binaries (cargo ${build_args[*]}) ..."
  "$CARGO" "${build_args[@]}" >&2
fi
[[ -x "$NERO" ]] || die "missing $NERO (run without SKIP_BUILD or build with cargo build --release --bin nero)"
[[ -x "$BENCH" ]] || die "missing $BENCH (run without SKIP_BUILD or build with cargo build --release --bin nero-bench)"

# ---------------------------------------------------------------------------
# Work directory, data files, configurations
# ---------------------------------------------------------------------------
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="$ROOT/bench/results/$STAMP"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/nero-bench.XXXXXX")"
SITE="$WORK/site"
mkdir -p "$OUT/raw" "$OUT/logs" "$SITE"

python3 - "$SITE" <<'PY'
import os
import sys

site = sys.argv[1]


def write(name, size, unit):
    data = (unit * (size // len(unit) + 1))[:size]
    with open(os.path.join(site, name), "wb") as handle:
        handle.write(data)


write("small.txt", 1024, b"NERO small static file\n")
write("medium.bin", 64 * 1024, b"0123456789abcdef")
write("large.bin", 8 * 1024 * 1024, b"NERO-LARGE-FILE-0123456789abcdef\n")
PY

write_config() {
  # write_config <path> <listen-port> <admin-port> <root|-> <upstream-port|->
  local path="$1" listen_port="$2" admin_port="$3" root_dir="$4" upstream_port="$5"
  {
    printf 'config_version = 1\n\n'
    printf '[logging]\nlevel = "warn"\nformat = "json"\naccess_log = false\n\n'
    if [[ "$admin_port" == "-" ]]; then
      printf '[admin]\nenabled = false\n\n'
    else
      printf '[admin]\nenabled = true\nlisten = "127.0.0.1:%s"\n\n' "$admin_port"
    fi
    if [[ "$upstream_port" != "-" ]]; then
      printf '[[upstreams]]\nname = "site"\ntargets = ["127.0.0.1:%s"]\n\n' "$upstream_port"
    fi
    printf '[[servers]]\nlisten = ["127.0.0.1:%s"]\nserver_names = ["127.0.0.1", "localhost"]\n\n' "$listen_port"
    if [[ -n "$root_dir" && "$root_dir" != "-" ]]; then
      printf '[[servers.routes]]\npath_prefix = "/"\nroot = "%s"\nindex = ["index.html"]\n' "$root_dir"
    else
      printf '[[servers.routes]]\npath_prefix = "/"\nproxy = "site"\n'
    fi
  } >"$path"
}

write_config "$WORK/main.toml" "$DATA_PORT" "$ADMIN_PORT" "$SITE" "-"
write_config "$WORK/upstream.toml" "$UPSTREAM_PORT" "-" "$SITE" "-"
write_config "$WORK/proxy.toml" "$PROXY_PORT" "-" "-" "$UPSTREAM_PORT"
write_config "$WORK/startup.toml" "$STARTUP_PORT" "-" "$SITE" "-"

# Refuse to benchmark a configuration NERO would reject.
"$NERO" check -c "$WORK/main.toml" >/dev/null
"$NERO" check -c "$WORK/upstream.toml" >/dev/null
"$NERO" check -c "$WORK/proxy.toml" >/dev/null
"$NERO" check -c "$WORK/startup.toml" >/dev/null

# ---------------------------------------------------------------------------
# System information
# ---------------------------------------------------------------------------
{
  echo "date_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "hostname: $(hostname 2>/dev/null || echo unknown)"
  echo "uname: $(uname -a)"
  echo "nproc: $(nproc 2>/dev/null || echo unknown)"
  echo "rustc: $("$CARGO" --version 2>/dev/null || true) / $(rustc --version 2>/dev/null || true)"
  echo "nero: $("$NERO" version)"
  echo "build_profile: release (Cargo profile: lto=thin, codegen-units=1, panic=unwind)"
  echo "loadavg_at_start: $(cat /proc/loadavg 2>/dev/null || echo unknown)"
  echo
  echo "--- lscpu ---"
  lscpu 2>/dev/null || true
  echo
  echo "--- memory ---"
  if command -v free >/dev/null 2>&1; then free -h; fi
  if [[ -r /proc/meminfo ]]; then head -n 5 /proc/meminfo; fi
  echo
  echo "--- harness settings ---"
  echo "connections=$CONNECTIONS duration_s=$DURATION warmup_s=$WARMUP runs=$RUNS startup_iterations=$STARTUP_ITERATIONS"
  echo "ports: data=$DATA_PORT admin=$ADMIN_PORT proxy=$PROXY_PORT upstream=$UPSTREAM_PORT startup=$STARTUP_PORT"
  echo "logging: access_log=false level=warn (all benchmark instances)"
  echo "client: nero-bench (in-repo keep-alive HTTP/1.1 load generator, no TLS)"
} >"$OUT/system.txt" 2>&1

# ---------------------------------------------------------------------------
# Process management
# ---------------------------------------------------------------------------
SERVER_PIDS=()

cleanup() {
  local status=$?
  trap - EXIT INT TERM
  if ((${#SERVER_PIDS[@]})); then
    kill -TERM "${SERVER_PIDS[@]}" 2>/dev/null || true
    local deadline=$((SECONDS + 10))
    while ((SECONDS < deadline)); do
      local alive=0 pid
      for pid in "${SERVER_PIDS[@]}"; do
        if kill -0 "$pid" 2>/dev/null; then alive=1; fi
      done
      if ((alive == 0)); then break; fi
      sleep 0.2
    done
    local pid
    for pid in "${SERVER_PIDS[@]}"; do
      kill -KILL "$pid" 2>/dev/null || true
    done
    wait "${SERVER_PIDS[@]}" 2>/dev/null || true
    SERVER_PIDS=()
  fi
  if [[ "$KEEP" == "1" ]]; then
    say "kept temporary directory: $WORK"
  else
    rm -rf "$WORK"
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

wait_port() {
  python3 - "$1" <<'PY'
import socket
import sys
import time

port = int(sys.argv[1])
deadline = time.time() + 15
while time.time() < deadline:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.2):
            sys.exit(0)
    except OSError:
        time.sleep(0.02)
print(f"port {port} did not accept connections within 15s", file=sys.stderr)
sys.exit(1)
PY
}

# Start a server in the background and wait until its port accepts connections.
# Sets STARTED_PID in the current shell (do not call this in a command
# substitution: the background process would be owned by the subshell).
start_server() {
  # start_server <name> <config> <port>
  local name="$1" config="$2" port="$3"
  "$NERO" run -c "$config" >>"$OUT/logs/$name.log" 2>&1 &
  STARTED_PID=$!
  SERVER_PIDS+=("$STARTED_PID")
  if ! wait_port "$port"; then
    say "server $name did not become ready; log follows:"
    tail -n 30 "$OUT/logs/$name.log" >&2 || true
    return 1
  fi
  if ! kill -0 "$STARTED_PID" 2>/dev/null; then
    say "server $name exited during startup; log follows:"
    tail -n 30 "$OUT/logs/$name.log" >&2 || true
    return 1
  fi
}

# ---------------------------------------------------------------------------
# Startup time: spawn -> first successful TCP accept (admin disabled)
# ---------------------------------------------------------------------------
say "measuring startup time ($STARTUP_ITERATIONS iterations) ..."
STARTUP_PORT="$STARTUP_PORT" STARTUP_ITERATIONS="$STARTUP_ITERATIONS" \
  python3 - "$NERO" "$WORK/startup.toml" "$OUT/startup.json" <<'PY'
import json
import os
import socket
import subprocess
import sys
import time

nero, config, output = sys.argv[1], sys.argv[2], sys.argv[3]
port = int(os.environ["STARTUP_PORT"])
iterations = int(os.environ["STARTUP_ITERATIONS"])
samples = []
for _ in range(iterations):
    started = time.perf_counter()
    proc = subprocess.Popen(
        [nero, "run", "-c", config],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    ready = False
    try:
        while time.perf_counter() - started < 5.0:
            if proc.poll() is not None:
                break
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    ready = True
                    break
            except OSError:
                time.sleep(0.001)
        elapsed_ms = (time.perf_counter() - started) * 1000.0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    if not ready:
        print(f"startup iteration failed (port {port} never became ready)", file=sys.stderr)
        sys.exit(1)
    samples.append(round(elapsed_ms, 3))
    time.sleep(0.05)  # let the listener socket leave TIME_WAIT/SO_REUSEADDR state

ordered = sorted(samples)
median = ordered[len(ordered) // 2] if len(ordered) % 2 else (ordered[len(ordered) // 2 - 1] + ordered[len(ordered) // 2]) / 2
result = {
    "unit": "milliseconds, spawn to first successful TCP connect",
    "iterations": iterations,
    "samples_ms": samples,
    "median_ms": median,
    "min_ms": min(samples),
    "max_ms": max(samples),
}
with open(output, "w", encoding="utf-8") as handle:
    json.dump(result, handle, indent=2)
    handle.write("\n")
print(f"  startup median {median:.2f} ms (min {min(samples):.2f}, max {max(samples):.2f})", file=sys.stderr)
PY

# ---------------------------------------------------------------------------
# Idle RSS (admin disabled, no traffic)
# ---------------------------------------------------------------------------
say "measuring idle RSS ..."
"$NERO" run -c "$WORK/startup.toml" >"$OUT/logs/idle.log" 2>&1 &
IDLE_PID=$!
SERVER_PIDS+=("$IDLE_PID")
wait_port "$STARTUP_PORT"
sleep 1
if kill -0 "$IDLE_PID" 2>/dev/null; then
  python3 - "$IDLE_PID" "$OUT/idle_rss.json" <<'PY'
import json
import sys

pid, output = sys.argv[1], sys.argv[2]
status = {}
with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
    for line in handle:
        key, _, value = line.partition(":")
        status[key] = value.strip()
result = {
    "measurement": "VmRSS after startup with admin disabled and no traffic, 1s after the listener opened",
    "pid": int(pid),
    "vm_rss_kib": int(status.get("VmRSS", "0").split()[0]),
    "vm_hwm_kib": int(status.get("VmHWM", "0").split()[0]),
    "threads": int(status.get("Threads", "0")),
}
with open(output, "w", encoding="utf-8") as handle:
    json.dump(result, handle, indent=2)
    handle.write("\n")
print(f"  idle RSS {result['vm_rss_kib']} KiB, threads {result['threads']}", file=sys.stderr)
PY
else
  say "idle server exited unexpectedly; see $OUT/logs/idle.log"
  exit 1
fi
kill -TERM "$IDLE_PID" 2>/dev/null || true
wait "$IDLE_PID" 2>/dev/null || true
# Remove the idle process from the list of live servers.
NEW_PIDS=()
for pid in "${SERVER_PIDS[@]}"; do
  if [[ "$pid" != "$IDLE_PID" ]]; then NEW_PIDS+=("$pid"); fi
done
SERVER_PIDS=("${NEW_PIDS[@]}")

# ---------------------------------------------------------------------------
# Start the benchmarked servers
# ---------------------------------------------------------------------------
say "starting NERO instances ..."
start_server main "$WORK/main.toml" "$DATA_PORT"
MAIN_PID="$STARTED_PID"
start_server upstream "$WORK/upstream.toml" "$UPSTREAM_PORT"
UPSTREAM_PID="$STARTED_PID"
start_server proxy "$WORK/proxy.toml" "$PROXY_PORT"
PROXY_PID="$STARTED_PID"
say "  main pid=$MAIN_PID (data :$DATA_PORT, admin :$ADMIN_PORT)"
say "  upstream pid=$UPSTREAM_PID (:$UPSTREAM_PORT), proxy pid=$PROXY_PID (:$PROXY_PORT)"

# ---------------------------------------------------------------------------
# Scenarios
# ---------------------------------------------------------------------------
run_scenario() {
  # run_scenario <name> <port> <request-path>
  local name="$1" port="$2" request_path="$3" run rps
  for ((run = 1; run <= RUNS; run++)); do
    if ! "$BENCH" --url "http://127.0.0.1:$port" --path "$request_path" \
      --connections "$CONNECTIONS" --duration "$DURATION" --warmup "$WARMUP" \
      --json >"$OUT/raw/${name}-${run}.json"; then
      say "benchmark $name run $run failed"
      exit 1
    fi
    rps="$(python3 -c 'import json,sys; print("%.1f" % json.load(open(sys.argv[1]))["rps"])' "$OUT/raw/${name}-${run}.json")"
    say "  $name run $run/$RUNS: $rps req/s"
  done
}

say "running scenarios (${RUNS} x ${DURATION}s measured, ${WARMUP}s warm-up, ${CONNECTIONS} connections) ..."
run_scenario small "$DATA_PORT" "/small.txt"
run_scenario medium "$DATA_PORT" "/medium.bin"
run_scenario large "$DATA_PORT" "/large.bin"
run_scenario proxy "$PROXY_PORT" "/small.txt"

{
  echo
  echo "--- after runs ---"
  echo "loadavg_at_end: $(cat /proc/loadavg 2>/dev/null || echo unknown)"
  echo "finished_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
} >>"$OUT/system.txt"

# RSS of the main instance after the load (admin + access log disabled? no:
# access log disabled, admin enabled for main.toml).
if kill -0 "$MAIN_PID" 2>/dev/null; then
  python3 - "$MAIN_PID" "$OUT/post_load_rss.json" <<'PY'
import json
import sys

pid, output = sys.argv[1], sys.argv[2]
status = {}
with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
    for line in handle:
        key, _, value = line.partition(":")
        status[key] = value.strip()
result = {
    "measurement": "VmRSS of the main instance after all four scenarios (admin enabled, access_log disabled)",
    "pid": int(pid),
    "vm_rss_kib": int(status.get("VmRSS", "0").split()[0]),
    "vm_hwm_kib": int(status.get("VmHWM", "0").split()[0]),
    "threads": int(status.get("Threads", "0")),
}
with open(output, "w", encoding="utf-8") as handle:
    json.dump(result, handle, indent=2)
    handle.write("\n")
print(f"  post-load RSS {result['vm_rss_kib']} KiB, peak {result['vm_hwm_kib']} KiB", file=sys.stderr)
PY
fi

# Stop the benchmarked servers before aggregating so the run leaves nothing
# behind even if aggregation fails.
if ((${#SERVER_PIDS[@]})); then
  kill -TERM "${SERVER_PIDS[@]}" 2>/dev/null || true
  deadline=$((SECONDS + 10))
  while ((SECONDS < deadline)); do
    alive=0
    for pid in "${SERVER_PIDS[@]}"; do
      if kill -0 "$pid" 2>/dev/null; then alive=1; fi
    done
    if ((alive == 0)); then break; fi
    sleep 0.2
  done
  for pid in "${SERVER_PIDS[@]}"; do kill -KILL "$pid" 2>/dev/null || true; done
  wait "${SERVER_PIDS[@]}" 2>/dev/null || true
  SERVER_PIDS=()
fi

# ---------------------------------------------------------------------------
# Aggregate: median, min, max and spread over the runs
# ---------------------------------------------------------------------------
say "aggregating results ..."
python3 - "$OUT" <<'PY'
import glob
import json
import os
import statistics
import sys

out = sys.argv[1]
scenarios = ["small", "medium", "large", "proxy"]


def stats(values):
    return {
        "median": statistics.median(values),
        "min": min(values),
        "max": max(values),
        "spread": max(values) - min(values),
    }


summary = {"scenarios": {}}
rows = []
for name in scenarios:
    files = sorted(glob.glob(os.path.join(out, "raw", f"{name}-*.json")))
    if not files:
        print(f"missing raw results for scenario {name}", file=sys.stderr)
        sys.exit(1)
    runs = [json.load(open(path, encoding="utf-8")) for path in files]
    rps = stats([run["rps"] for run in runs])
    lat = {
        key: stats([run["latency_ms"][key] for run in runs])
        for key in ("avg", "p50", "p95", "p99")
    }
    bounds = [run["latency_ms"]["p99"] for run in runs]
    entry = {
        "runs": len(runs),
        "requests_per_run": [run["requests"] for run in runs],
        "rps": rps,
        "rps_spread_pct_of_median": (
            rps["spread"] / rps["median"] * 100.0 if rps["median"] else 0.0
        ),
        "latency_ms": lat,
        "p99_ms": stats(bounds),
        "errors": sum(run["errors"] for run in runs),
        "non_2xx": sum(run["non_2xx"] for run in runs),
        "body_bytes_median": statistics.median([run["bytes"] for run in runs]),
        "body_mib_per_s_median": statistics.median(
            [run["body_bytes_per_second"] / (1024.0 * 1024.0) for run in runs]
        ),
        "latency_samples_stored_per_run": [run["latency_samples_stored"] for run in runs],
        "raw_files": [os.path.basename(path) for path in files],
    }
    summary["scenarios"][name] = entry
    rows.append(
        {
            "scenario": name,
            "runs": len(runs),
            "rps_median": rps["median"],
            "rps_min": rps["min"],
            "rps_max": rps["max"],
            "rps_spread_pct": entry["rps_spread_pct_of_median"],
            "p50_ms_median": lat["p50"]["median"],
            "p95_ms_median": lat["p95"]["median"],
            "p99_ms_median": lat["p99"]["median"],
            "p99_ms_min": lat["p99"]["min"],
            "p99_ms_max": lat["p99"]["max"],
            "avg_ms_median": lat["avg"]["median"],
            "errors": entry["errors"],
            "non_2xx": entry["non_2xx"],
            "body_bytes_median": entry["body_bytes_median"],
            "body_mib_per_s_median": entry["body_mib_per_s_median"],
        }
    )

with open(os.path.join(out, "summary.json"), "w", encoding="utf-8") as handle:
    json.dump(summary, handle, indent=2)
    handle.write("\n")

columns = list(rows[0].keys())
with open(os.path.join(out, "summary.tsv"), "w", encoding="utf-8") as handle:
    handle.write("\t".join(columns) + "\n")
    for row in rows:
        handle.write(
            "\t".join(
                f"{row[key]:.3f}" if isinstance(row[key], float) else str(row[key])
                for key in columns
            )
            + "\n"
        )

header = f"{'scenario':<8} {'runs':>4} {'RPS median':>11} {'RPS min':>10} {'RPS max':>10} {'spread':>7} {'p50 ms':>8} {'p95 ms':>8} {'p99 ms':>8} {'errors':>6} {'non-2xx':>7}"
print()
print(header)
print("-" * len(header))
for row in rows:
    print(
        f"{row['scenario']:<8} {row['runs']:>4} {row['rps_median']:>11.1f} {row['rps_min']:>10.1f} {row['rps_max']:>10.1f} "
        f"{row['rps_spread_pct']:>6.1f}% {row['p50_ms_median']:>8.3f} {row['p95_ms_median']:>8.3f} {row['p99_ms_median']:>8.3f} "
        f"{row['errors']:>6} {row['non_2xx']:>7}"
    )
print()
print(f"results: {out}")
PY

if [[ -e "$ROOT/bench/results/latest" || -L "$ROOT/bench/results/latest" ]]; then
  rm -f "$ROOT/bench/results/latest"
fi
ln -s "$STAMP" "$ROOT/bench/results/latest"

say "done: $OUT"
