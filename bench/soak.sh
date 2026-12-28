#!/usr/bin/env bash
# NERO soak harness: sustained keep-alive load against a static NERO instance,
# with periodic RSS / CPU sampling and a simple memory-stability check.
#
# The default duration is 72 hours. The full 72h soak has NOT been run in this
# repository's baseline environment; use a short duration as a smoke test:
#
#   SOAK_DURATION=60s bench/soak.sh
#   SOAK_DURATION=30m SOAK_SAMPLE_INTERVAL=10 bench/soak.sh
#   bench/soak.sh                         # 72h, 64 connections, sample every 60s
#
# Environment knobs:
#   SOAK_DURATION=72h            (accepts <number>[s|m|h])
#   SOAK_CONNECTIONS=64
#   SOAK_SAMPLE_INTERVAL=60      (seconds; shortened automatically for short runs)
#   SOAK_WARMUP=0                (seconds of nero-bench warm-up; added to wall time)
#   SOAK_PORT=18086
#   SOAK_MAX_GROWTH_MIB=16       (allowed RSS growth from first to last sample)
#   SOAK_MAX_GROWTH_PCT=10       (allowed RSS growth as a percentage of first RSS)
#   SOAK_RSS_SETTLE_SECONDS=10   (samples during the first N seconds are not used
#                                 as the growth baseline; set 0 to use the first sample)
#   OFFLINE=1 SKIP_BUILD=0
#
# Output: bench/results/soak-<UTC timestamp>/ with samples.csv, soak_summary.json,
# bench.json, server.log and a symlink bench/results/soak-latest.
#
# The server is configured with access_log=false and level="warn" so that the
# measurement reflects the request path (logging is covered by other tests).
# RSS is read from /proc/<pid>/status (VmRSS) and CPU from /proc/<pid>/stat.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SOAK_DURATION="${SOAK_DURATION:-72h}"
SOAK_CONNECTIONS="${SOAK_CONNECTIONS:-64}"
SOAK_SAMPLE_INTERVAL="${SOAK_SAMPLE_INTERVAL:-60}"
SOAK_WARMUP="${SOAK_WARMUP:-0}"
SOAK_PORT="${SOAK_PORT:-18086}"
SOAK_MAX_GROWTH_MIB="${SOAK_MAX_GROWTH_MIB:-16}"
SOAK_MAX_GROWTH_PCT="${SOAK_MAX_GROWTH_PCT:-10}"
SOAK_RSS_SETTLE_SECONDS="${SOAK_RSS_SETTLE_SECONDS:-10}"
OFFLINE="${OFFLINE:-0}"
SKIP_BUILD="${SKIP_BUILD:-0}"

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

[[ "$SOAK_DURATION" =~ ^([0-9]+)([smh]?)$ ]] || die "SOAK_DURATION must look like 60s, 30m or 72h (got \"$SOAK_DURATION\")"
SOAK_AMOUNT=$((10#${BASH_REMATCH[1]}))
case "${BASH_REMATCH[2]}" in
  '') SOAK_SECONDS=$SOAK_AMOUNT ;;
  s) SOAK_SECONDS=$SOAK_AMOUNT ;;
  m) SOAK_SECONDS=$((SOAK_AMOUNT * 60)) ;;
  h) SOAK_SECONDS=$((SOAK_AMOUNT * 3600)) ;;
esac
(( SOAK_SECONDS > 0 )) || die "SOAK_DURATION must be greater than zero"
(( SOAK_SECONDS <= 366 * 24 * 3600 )) || die "SOAK_DURATION is unreasonably long (limit 366 days)"
[[ "$SOAK_CONNECTIONS" =~ ^[0-9]+$ ]] && (( SOAK_CONNECTIONS >= 1 )) || die "SOAK_CONNECTIONS must be a positive integer"
[[ "$SOAK_SAMPLE_INTERVAL" =~ ^[0-9]+$ ]] && (( SOAK_SAMPLE_INTERVAL >= 1 )) || die "SOAK_SAMPLE_INTERVAL must be a positive integer"
[[ "$SOAK_PORT" =~ ^[0-9]+$ ]] && (( SOAK_PORT >= 1 && SOAK_PORT <= 65535 )) || die "SOAK_PORT must be in 1-65535"
[[ "$SOAK_WARMUP" =~ ^[0-9]+$ ]] || die "SOAK_WARMUP must be an integer number of seconds"
TOTAL_SECONDS=$((SOAK_WARMUP + SOAK_SECONDS))

# Keep enough samples for short runs: at least ~10 samples unless the interval
# is already small.
if (( SOAK_SAMPLE_INTERVAL * 10 > SOAK_SECONDS && SOAK_SECONDS >= 10 )); then
  SOAK_SAMPLE_INTERVAL=$((SOAK_SECONDS / 10))
fi
(( SOAK_SAMPLE_INTERVAL >= 1 )) || SOAK_SAMPLE_INTERVAL=1

command -v python3 >/dev/null 2>&1 || die "python3 is required (sampling and aggregation)"

# Port check.
python3 - "$SOAK_PORT" <<'PY' || die "port $SOAK_PORT is already in use; set SOAK_PORT"
import socket
import sys

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    sock.bind(("127.0.0.1", int(sys.argv[1])))
finally:
    sock.close()
PY

if [[ "$SKIP_BUILD" != "1" ]]; then
  build_args=(build --release --bin nero --bin nero-bench)
  if [[ "$OFFLINE" == "1" ]]; then build_args+=(--offline); fi
  say "building release binaries (cargo ${build_args[*]}) ..."
  "$CARGO" "${build_args[@]}" >&2
fi
[[ -x "$NERO" ]] || die "missing $NERO"
[[ -x "$BENCH" ]] || die "missing $BENCH"

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="$ROOT/bench/results/soak-$STAMP"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/nero-soak.XXXXXX")"
SITE="$WORK/site"
mkdir -p "$OUT" "$SITE"
printf 'NERO soak file\n' >"$SITE/soak.txt"

cat >"$WORK/soak.toml" <<EOF
config_version = 1

[logging]
level = "warn"
format = "json"
access_log = false

[admin]
enabled = false

[[servers]]
listen = ["127.0.0.1:$SOAK_PORT"]
server_names = ["127.0.0.1", "localhost"]

[[servers.routes]]
path_prefix = "/"
root = "$SITE"
EOF
"$NERO" check -c "$WORK/soak.toml" >/dev/null

{
  echo "date_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "uname: $(uname -a)"
  echo "nproc: $(nproc 2>/dev/null || echo unknown)"
  echo "rustc: $(rustc --version 2>/dev/null || true)"
  echo "nero: $("$NERO" version)"
  echo "soak_duration_s: $SOAK_SECONDS"
  echo "warmup_s: $SOAK_WARMUP (wall time $TOTAL_SECONDS s)"
  echo "connections: $SOAK_CONNECTIONS"
  echo "sample_interval_s: $SOAK_SAMPLE_INTERVAL"
  echo "port: $SOAK_PORT"
  echo "logging: access_log=false level=warn, admin disabled"
  echo "load: nero-bench GET /soak.txt over $SOAK_CONNECTIONS keep-alive connections"
} >"$OUT/soak.txt" 2>&1

SERVER_PID=""
BENCH_PID=""
cleanup() {
  local status=$?
  trap - EXIT INT TERM
  if [[ -n "$BENCH_PID" ]] && kill -0 "$BENCH_PID" 2>/dev/null; then
    kill -TERM "$BENCH_PID" 2>/dev/null || true
    wait "$BENCH_PID" 2>/dev/null || true
  fi
  if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    for _ in $(seq 1 50); do
      kill -0 "$SERVER_PID" 2>/dev/null || break
      sleep 0.2
    done
    if kill -0 "$SERVER_PID" 2>/dev/null; then kill -KILL "$SERVER_PID" 2>/dev/null || true; fi
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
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
sys.exit(1)
PY
}

say "soak: $SOAK_DURATION ($SOAK_SECONDS s), $SOAK_CONNECTIONS connections, sample every ${SOAK_SAMPLE_INTERVAL}s"
"$NERO" run -c "$WORK/soak.toml" >"$OUT/server.log" 2>&1 &
SERVER_PID=$!
if ! wait_port "$SOAK_PORT" || ! kill -0 "$SERVER_PID" 2>/dev/null; then
  say "server did not start; log follows:"
  tail -n 30 "$OUT/server.log" >&2 || true
  exit 1
fi

"$BENCH" --url "http://127.0.0.1:$SOAK_PORT" --path "/soak.txt" \
  --connections "$SOAK_CONNECTIONS" --duration "$SOAK_SECONDS" --warmup "$SOAK_WARMUP" \
  --json >"$OUT/bench.json" 2>"$OUT/bench.err" &
BENCH_PID=$!

say "sampling RSS/CPU (pid $SERVER_PID) ..."
python3 - "$SERVER_PID" "$BENCH_PID" "$SOAK_SAMPLE_INTERVAL" "$TOTAL_SECONDS" "$OUT/samples.csv" <<'PY'
import os
import sys
import time

server_pid = int(sys.argv[1])
bench_pid = int(sys.argv[2])
interval = int(sys.argv[3])
duration = int(sys.argv[4])
output = sys.argv[5]

TICKS_PER_SEC = os.sysconf("SC_CLK_TCK")


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def read_status(pid):
    values = {}
    with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
        for line in handle:
            key, _, value = line.partition(":")
            values[key] = value.strip()
    return values


def read_cpu_ticks(pid):
    with open(f"/proc/{pid}/stat", encoding="utf-8") as handle:
        data = handle.read()
    rest = data[data.rfind(")") + 2 :].split()
    return int(rest[11]) + int(rest[12])  # utime + stime


def utc_now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


started = time.monotonic()
last_ticks = None
last_time = None
with open(output, "w", encoding="utf-8") as handle:
    handle.write("timestamp_utc,elapsed_s,vm_rss_kib,vm_hwm_kib,threads,cpu_ticks_total,cpu_pct\n")
    while True:
        now = time.monotonic()
        elapsed = now - started
        try:
            status = read_status(server_pid)
            ticks = read_cpu_ticks(server_pid)
            rss = int(status.get("VmRSS", "0").split()[0])
            hwm = int(status.get("VmHWM", "0").split()[0])
            threads = int(status.get("Threads", "0"))
        except (OSError, ValueError, IndexError):
            break
        cpu_pct = ""
        if last_ticks is not None and last_time is not None and now > last_time:
            cpu_pct = f"{((ticks - last_ticks) / TICKS_PER_SEC) / (now - last_time) * 100.0:.2f}"
        last_ticks, last_time = ticks, now
        handle.write(f"{utc_now()},{elapsed:.1f},{rss},{hwm},{threads},{ticks},{cpu_pct}\n")
        handle.flush()
        if elapsed >= duration:
            break
        if not alive(server_pid) or not alive(bench_pid):
            break
        time.sleep(min(interval, max(0.1, duration - elapsed)))
PY

# Wait for the load generator to finish. It should exit on its own at the end
# of the configured duration; allow some slack for in-flight requests.
BENCH_DEADLINE=$((SECONDS + TOTAL_SECONDS + 120))
while kill -0 "$BENCH_PID" 2>/dev/null && (( SECONDS < BENCH_DEADLINE )); do
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    # The server died: stop the load generator instead of waiting for the
    # configured duration.
    kill -TERM "$BENCH_PID" 2>/dev/null || true
    break
  fi
  sleep 1
done
if kill -0 "$BENCH_PID" 2>/dev/null; then
  say "nero-bench did not exit in time; terminating it"
  kill -TERM "$BENCH_PID" 2>/dev/null || true
fi
BENCH_EXIT=0
wait "$BENCH_PID" 2>/dev/null || BENCH_EXIT=$?

SERVER_ALIVE=1
if ! kill -0 "$SERVER_PID" 2>/dev/null; then
  SERVER_ALIVE=0
fi

# Stop the server before analysis so no process is left behind.
if kill -0 "$SERVER_PID" 2>/dev/null; then
  kill -TERM "$SERVER_PID" 2>/dev/null || true
  for _ in $(seq 1 50); do
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.2
  done
  if kill -0 "$SERVER_PID" 2>/dev/null; then kill -KILL "$SERVER_PID" 2>/dev/null || true; fi
  wait "$SERVER_PID" 2>/dev/null || true
fi
SERVER_PID=""

python3 - "$OUT" "$SERVER_ALIVE" "$BENCH_EXIT" "$SOAK_MAX_GROWTH_MIB" "$SOAK_MAX_GROWTH_PCT" \
  "$SOAK_RSS_SETTLE_SECONDS" <<'PY'
import csv
import json
import os
import statistics
import sys

out = sys.argv[1]
server_alive = sys.argv[2] == "1"
bench_exit = int(sys.argv[3])
max_growth_mib = float(sys.argv[4])
max_growth_pct = float(sys.argv[5])
settle_seconds = float(sys.argv[6])

with open(os.path.join(out, "bench.json"), encoding="utf-8") as handle:
    bench = json.load(handle)
with open(os.path.join(out, "samples.csv"), encoding="utf-8") as handle:
    samples = list(csv.DictReader(handle))
if not samples:
    print("no RSS samples were collected", file=sys.stderr)
    sys.exit(1)

rss = [int(sample["vm_rss_kib"]) for sample in samples]
hwm = [int(sample["vm_hwm_kib"]) for sample in samples]
elapsed = [float(sample["elapsed_s"]) for sample in samples]
cpu = [float(sample["cpu_pct"]) for sample in samples if sample["cpu_pct"]]

baseline_candidates = [
    value for value, seconds in zip(rss, elapsed) if seconds >= settle_seconds
]
if not baseline_candidates:
    baseline_candidates = rss
baseline = baseline_candidates[0]
last = rss[-1]
growth_kib = last - baseline
growth_pct = growth_kib / baseline * 100.0 if baseline else 0.0
allowed_kib = max(max_growth_mib * 1024.0, baseline * max_growth_pct / 100.0)

reasons = []
if not server_alive:
    reasons.append("server process exited during the soak")
if bench_exit != 0:
    reasons.append(f"nero-bench exited with status {bench_exit}")
if bench.get("errors", 0) != 0:
    reasons.append(f"load generator reported {bench['errors']} errors")
if bench.get("non_2xx", 0) != 0:
    reasons.append(f"{bench['non_2xx']} non-2xx responses")
if float(bench.get("requests", 0)) == 0:
    reasons.append("no requests completed")
if growth_kib > allowed_kib:
    reasons.append(
        f"RSS grew by {growth_kib:.0f} KiB ({growth_pct:.1f}%), above the allowed "
        f"{allowed_kib:.0f} KiB"
    )

summary = {
    "duration_seconds": elapsed[-1],
    "samples": len(samples),
    "server_alive": server_alive,
    "bench_exit": bench_exit,
    "requests": bench.get("requests"),
    "rps": bench.get("rps"),
    "errors": bench.get("errors"),
    "non_2xx": bench.get("non_2xx"),
    "latency_ms": bench.get("latency_ms"),
    "rss_kib": {
        "baseline": baseline,
        "last": last,
        "min": min(rss),
        "max": max(rss),
        "median": statistics.median(rss),
        "hwm_max": max(hwm),
        "growth": growth_kib,
        "growth_pct": growth_pct,
    },
    "cpu_pct": {
        "avg": statistics.mean(cpu) if cpu else 0.0,
        "max": max(cpu) if cpu else 0.0,
    },
    "stability": {
        "settle_seconds": settle_seconds,
        "allowed_growth_kib": allowed_kib,
        "passed": not reasons,
        "reasons": reasons,
    },
}
with open(os.path.join(out, "soak_summary.json"), "w", encoding="utf-8") as handle:
    json.dump(summary, handle, indent=2)
    handle.write("\n")

print()
print(f"soak finished: {elapsed[-1]:.0f}s, {summary['samples']} samples")
print(f"  requests: {summary['requests']}  RPS: {summary['rps']}  errors: {summary['errors']}  non-2xx: {summary['non_2xx']}")
print(f"  RSS: baseline {baseline} KiB, last {last} KiB, min {min(rss)} KiB, max {max(rss)} KiB (VmHWM max {max(hwm)} KiB)")
print(f"  RSS growth: {growth_kib:+.0f} KiB ({growth_pct:+.1f}%), allowed {allowed_kib:.0f} KiB")
print(f"  CPU: avg {summary['cpu_pct']['avg']:.1f}%  max {summary['cpu_pct']['max']:.1f}%")
print(f"  result: {'PASS' if not reasons else 'FAIL'}")
for reason in reasons:
    print(f"    - {reason}")
print(f"  summary: {os.path.join(out, 'soak_summary.json')}")
sys.exit(0 if not reasons else 1)
PY

if [[ -e "$ROOT/bench/results/soak-latest" || -L "$ROOT/bench/results/soak-latest" ]]; then
  rm -f "$ROOT/bench/results/soak-latest"
fi
ln -s "$(basename "$OUT")" "$ROOT/bench/results/soak-latest"
say "done: $OUT"
