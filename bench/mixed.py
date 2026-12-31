#!/usr/bin/env python3
"""Mixed GET/POST reverse-proxy benchmark: NERO against nginx.

300 keep-alive connections send 70% POST (JSON, 200-1000 bytes) and 30% GET
through the server under test to a local JSON upstream, at a fixed total rate.
Both servers therefore do the same work, and CPU time per request is the result
that matters. The servers take turns, with a fresh process for every run.

Usage:
  bench/mixed.py                      # 5 rounds at 5,000 requests/s
  bench/mixed.py --rate 0             # back to back instead of a fixed rate
  bench/mixed.py --base old/nero --variants base:on,nero:on,nginx:on
  bench/mixed.py --help

See bench/README.md for the method and the output files.
"""

import argparse
import datetime
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TICKS = os.sysconf("SC_CLK_TCK")
PROXY_PORT = 18081
UPSTREAM_PORT = 18082

# What a browser sends, so that header handling costs what it does in practice.
REQUEST_HEADERS = [
    "User-Agent: Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
    "Accept: application/json, text/plain, */*",
    "Accept-Language: id,en-US;q=0.7,en;q=0.3",
    "Accept-Encoding: gzip, deflate, br",
    "Referer: http://127.0.0.1/exam/42",
    "Origin: http://127.0.0.1",
    "Cookie: session=0123456789abcdef0123456789abcdef0123456789abcdef; theme=light",
]

NERO_CONFIG = """\
config_version = 1
[runtime]
worker_threads = {workers}
[limits]
max_connections = 10000
[logging]
level = "warn"
format = "json"
access_log = {access_log}
[admin]
enabled = false
[[upstreams]]
name = "app"
targets = ["127.0.0.1:{upstream}"]
max_idle_connections = {keepalive}
[[servers]]
listen = ["127.0.0.1:{port}"]
server_names = ["127.0.0.1"]
[[servers.routes]]
path_prefix = "/"
proxy = "app"
"""

# The log format has the same fields as NERO's access log. `keepalive` is per
# worker process in nginx and per server in NERO; both are above the number of
# connections in use, so neither has to reconnect.
NGINX_CONFIG = """\
daemon off;
worker_processes {workers};
pid {dir}/nginx.pid;
error_log {dir}/error.log error;
events {{ worker_connections 1024; }}
http {{
    log_format access escape=json
        '{{"timestamp":"$time_iso8601","level":"info","event":"access",'
        '"request_id":"$connection-$connection_requests","client_ip":"$remote_addr",'
        '"host":"$http_host","method":"$request_method","path":"$request_uri",'
        '"status":$status,"bytes":$body_bytes_sent,"duration_ms":$request_time,'
        '"upstream":"$upstream_addr"}}';
    access_log {access_log};
    client_body_temp_path {dir}/client_body;
    proxy_temp_path {dir}/proxy;
    fastcgi_temp_path {dir}/fastcgi;
    uwsgi_temp_path {dir}/uwsgi;
    scgi_temp_path {dir}/scgi;
    tcp_nopush on;
    keepalive_timeout 65s;
    keepalive_requests 100000000;
    client_body_buffer_size 16k;
    proxy_buffers 8 8k;
    upstream app {{
        server 127.0.0.1:{upstream};
        keepalive {keepalive};
        keepalive_requests 100000000;
    }}
    server {{
        listen 127.0.0.1:{port} backlog=1024;
        server_name 127.0.0.1;
        location / {{
            proxy_pass http://app;
            proxy_http_version 1.1;
            proxy_set_header Connection "";
            proxy_set_header Host $http_host;
            proxy_set_header X-Forwarded-For $remote_addr;
            proxy_set_header X-Forwarded-Proto $scheme;
            proxy_set_header X-Forwarded-Host $http_host;
        }}
    }}
}}
"""


def die(message):
    sys.exit(f"error: {message}")


def cpu_list(text):
    cpus = set()
    for part in text.split(","):
        first, _, last = part.partition("-")
        cpus.update(range(int(first), int(last or first) + 1))
    return cpus


def default_cpus():
    """Separate CPUs for the server and for the client with the upstream.

    On hybrid Intel CPUs the server gets the E-cores: they are all alike and
    have no hyper-threads, so CPU time means the same thing in every run.
    """
    available = sorted(os.sched_getaffinity(0))
    try:
        atom = cpu_list(Path("/sys/devices/cpu_atom/cpus").read_text().strip())
        if atom < set(available):
            return atom, set(available) - atom
    except OSError:
        pass
    half = len(available) // 2
    if half == 0:
        return set(available), set(available)
    return set(available[half:]), set(available[:half])


def processes(root_pid):
    """The process and its children (nginx workers)."""
    pids = [root_pid]
    for task in Path(f"/proc/{root_pid}/task").iterdir():
        pids += [int(pid) for pid in (task / "children").read_text().split()]
    return pids


def cpu_seconds(pids):
    """Total CPU time, and the part of it spent in user mode.

    The total comes from the scheduler in nanoseconds. The split is only known
    in ticks of 10 ms, so it is applied to the total as a ratio by the caller.
    """
    total = user = system = 0
    for pid in pids:
        for task in Path(f"/proc/{pid}/task").iterdir():
            total += int((task / "schedstat").read_text().split()[0])
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        user += int(fields[11])
        system += int(fields[12])
    return total / 1e9, user / TICKS, system / TICKS


def field_kib(path, name):
    match = re.search(rf"^{name}:\s+(\d+) kB", Path(path).read_text(), re.M)
    return int(match.group(1)) if match else 0


def wait_for_port(port, process):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if process.poll() is not None:
            die(f"a server exited with status {process.returncode} during startup")
        try:
            socket.create_connection(("127.0.0.1", port), 0.2).close()
            return
        except OSError:
            time.sleep(0.02)
    die(f"nothing listens on port {port}")


def stop(process):
    if process.poll() is None:
        process.send_signal(signal.SIGTERM)
        try:
            process.wait(10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def server_command(variant, args, work):
    log = work / "access.log"
    values = {
        "workers": args.workers,
        "upstream": UPSTREAM_PORT,
        "port": PROXY_PORT,
        "keepalive": args.keepalive,
        "dir": work,
    }
    engine, _, logging = variant.partition(":")
    if engine in ("nero", "base"):
        values["access_log"] = "false" if logging == "off" else "true"
        config = work / "nero.toml"
        config.write_text(NERO_CONFIG.format(**values))
        return [getattr(args, engine), "run", "-c", config]
    values["access_log"] = {
        "off": "off",
        "on": f"{log} access",
        "buffered": f"{log} access buffer=32k flush=1s",
    }[logging]
    config = work / "nginx.conf"
    config.write_text(NGINX_CONFIG.format(**values))
    return [args.nginx, "-p", work, "-e", work / "error.log", "-c", config]


def run_once(variant, args, server_cpus, client_cpus):
    with tempfile.TemporaryDirectory(prefix="nero-mixed-") as directory:
        work = Path(directory)
        log = work / "access.log"
        command = server_command(variant, args, work)
        # NERO logs to standard output, nginx to the file named in its config.
        output = open(work / "out" if variant.startswith("nginx") else log, "wb")
        server = subprocess.Popen(
            command,
            stdout=output,
            stderr=subprocess.STDOUT,
            preexec_fn=lambda: os.sched_setaffinity(0, server_cpus),
        )
        try:
            wait_for_port(PROXY_PORT, server)
            time.sleep(0.1)
            pids = processes(server.pid)
            before = cpu_seconds(pids)
            client = subprocess.Popen(
                [
                    args.bench, "--json",
                    "--url", f"http://127.0.0.1:{PROXY_PORT}",
                    "--path", "/api/answers?exam=42",
                    "--connections", str(args.connections),
                    "--rate", str(args.rate),
                    "--post-percent", str(args.post_percent),
                    "--duration", str(args.duration),
                    "--warmup", str(args.warmup),
                    *(part for h in REQUEST_HEADERS for part in ("--header", h)),
                ],
                stdout=subprocess.PIPE,
                text=True,
                preexec_fn=lambda: os.sched_setaffinity(0, client_cpus),
            )
            # Memory is read once, late in the run, while all connections are open.
            time.sleep(args.warmup + args.duration * 0.8)
            pss = sum(field_kib(f"/proc/{pid}/smaps_rollup", "Pss") for pid in pids)
            rss = sum(field_kib(f"/proc/{pid}/status", "VmRSS") for pid in pids)
            result = json.loads(client.communicate(timeout=60)[0])
            time.sleep(0.1)  # let the log writer finish
            after = cpu_seconds(pids)
            peak = sum(field_kib(f"/proc/{pid}/status", "VmHWM") for pid in pids)
        finally:
            stop(server)
            output.close()
        requests = result["requests_with_warmup"]
        lines = 0
        if not variant.endswith(":off"):
            with open(log, "rb") as handle:
                lines = sum(1 for line in handle if b'"access"' in line)
        total, user, system = (b - a for a, b in zip(before, after))
        user_share = user / (user + system)
        return {
            "variant": variant,
            "requests": requests,
            "rps": result["rps"],
            "cpu_ms_per_1k": total * 1e6 / requests,
            "user_ms_per_1k": total * user_share * 1e6 / requests,
            "sys_ms_per_1k": total * (1 - user_share) * 1e6 / requests,
            "p50_ms": result["latency_ms"]["p50"],
            "p99_ms": result["latency_ms"]["p99"],
            "pss_mib": pss / 1024,
            "rss_mib": rss / 1024,
            "peak_rss_mib": peak / 1024,
            "errors": result["errors"] + result["non_2xx"],
            # The client may give up on one request per connection at the end.
            "log_lines_missing": 0 if variant.endswith(":off") else requests - lines,
        }


def summarize(runs, variants):
    summary = {}
    for variant in variants:
        rows = [run for run in runs if run["variant"] == variant]
        summary[variant] = {
            key: {
                "median": statistics.median(row[key] for row in rows),
                "min": min(row[key] for row in rows),
                "max": max(row[key] for row in rows),
            }
            for key in rows[0]
            if key != "variant"
        }
    return summary


def print_table(summary):
    columns = [
        ("req/s", "rps", 0),
        ("CPU ms/1k", "cpu_ms_per_1k", 1),
        ("user", "user_ms_per_1k", 1),
        ("sys", "sys_ms_per_1k", 1),
        ("p50 ms", "p50_ms", 2),
        ("p99 ms", "p99_ms", 2),
        ("PSS MiB", "pss_mib", 1),
        ("RSS MiB", "rss_mib", 1),
        ("errors", "errors", 0),
        ("log lost", "log_lines_missing", 0),
    ]
    lines = [
        "| Server | " + " | ".join(name for name, _, _ in columns) + " |",
        "| --- |" + " ---: |" * len(columns),
    ]
    for variant, values in summary.items():
        cells = []
        for _, key, digits in columns:
            value = values[key]
            if key in ("errors", "log_lines_missing"):
                cells.append(f"{value['max']:.0f}")
            else:
                cells.append(
                    f"{value['median']:.{digits}f} "
                    f"({value['min']:.{digits}f}–{value['max']:.{digits}f})"
                )
        lines.append(f"| {variant} | " + " | ".join(cells) + " |")
    print("\n".join(lines))
    return "\n".join(lines) + "\n"


def main():
    release = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "release"
    parser = argparse.ArgumentParser(
        description="Mixed GET/POST proxy benchmark: NERO against nginx."
    )
    parser.add_argument("--nero", default=str(release / "nero"))
    parser.add_argument("--base", help="an older NERO build for the engine name `base`")
    parser.add_argument("--bench", default=str(release / "nero-bench"))
    parser.add_argument("--nginx", default=shutil.which("nginx"))
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--duration", type=int, default=2, help="measured seconds per run")
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--connections", type=int, default=300)
    parser.add_argument("--rate", type=int, default=5000, help="requests/s, 0: back to back")
    parser.add_argument("--post-percent", type=int, default=70)
    parser.add_argument("--workers", type=int, help="default: number of server CPUs")
    parser.add_argument("--keepalive", type=int, default=512, help="idle upstream connections")
    parser.add_argument(
        "--upstream-delay", type=int, default=0, help="milliseconds the upstream takes to answer"
    )
    parser.add_argument("--server-cpus", help="for example 4-7")
    parser.add_argument("--client-cpus", help="for example 0-3")
    parser.add_argument(
        "--variants",
        default="nero:off,nginx:off,nero:on,nginx:on,nginx:buffered",
        help="engine:access-log pairs (default: %(default)s)",
    )
    args = parser.parse_args()

    variants = args.variants.split(",")
    if any(variant.startswith("nginx") for variant in variants) and not args.nginx:
        die("nginx is not installed; pass --nginx PATH or --variants nero:off,nero:on")
    if any(variant.startswith("base") for variant in variants) and not args.base:
        die("the engine name `base` needs --base PATH")
    for binary in filter(None, (args.nero, args.base, args.bench)):
        if not os.access(binary, os.X_OK):
            die(f"missing {binary}; run cargo build --release first")
    server_cpus, client_cpus = default_cpus()
    if args.server_cpus:
        server_cpus = cpu_list(args.server_cpus)
    if args.client_cpus:
        client_cpus = cpu_list(args.client_cpus)
    args.workers = args.workers or len(server_cpus)
    for port in (PROXY_PORT, UPSTREAM_PORT):
        with socket.socket() as probe:
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                probe.bind(("127.0.0.1", port))
            except OSError as error:
                die(f"port {port} is not available: {error}")

    upstream = subprocess.Popen(
        [
            args.bench, "--serve", f"127.0.0.1:{UPSTREAM_PORT}",
            "--serve-delay", str(args.upstream_delay),
        ],
        preexec_fn=lambda: os.sched_setaffinity(0, client_cpus),
    )
    runs = []
    try:
        wait_for_port(UPSTREAM_PORT, upstream)
        for index in range(args.rounds):
            # Rotate the order so that no variant always follows the same one.
            shift = index % len(variants)
            for variant in variants[shift:] + variants[:shift]:
                run = run_once(variant, args, server_cpus, client_cpus)
                runs.append(run)
                print(
                    f"round {index + 1} {variant:15} {run['cpu_ms_per_1k']:6.1f} CPU ms/1k"
                    f"  p99 {run['p99_ms']:.2f} ms  {run['rss_mib']:.1f} MiB",
                    file=sys.stderr,
                )
    finally:
        stop(upstream)

    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    output = ROOT / "bench" / "results" / f"mixed-{stamp}"
    output.mkdir(parents=True)
    summary = summarize(runs, variants)
    settings = {
        **vars(args),
        "server_cpus": sorted(server_cpus),
        "client_cpus": sorted(client_cpus),
        "load_average": os.getloadavg(),
        "kernel": os.uname().release,
    }
    (output / "results.json").write_text(
        json.dumps({"settings": settings, "summary": summary, "runs": runs}, indent=2)
    )
    (output / "summary.md").write_text(print_table(summary))
    print(f"results: {output}", file=sys.stderr)


if __name__ == "__main__":
    main()
