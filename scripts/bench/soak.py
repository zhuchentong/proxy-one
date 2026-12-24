#!/usr/bin/env python3
"""资源泄漏与长稳 soak：单引擎进程持续承受混合流量并采样 RSS/FD/线程。

每轮循环覆盖：
- connect_echo / socks5_echo 大流量
- connect_churn / socks5_churn 高频新建连接
- http_echo 明文 HTTP 转发
- limit_reject / socks5_limit_reject 连接上限拒绝与恢复
- handshake_timeout 首字节嗅探超时与许可释放

用法（长稳建议 600–1800 秒）：
  scripts/bench/soak.py --out target/bench/soak --duration-secs 90
"""
import argparse
import json
import os
import statistics
import threading
import time

from orch_common import (
    Harness,
    _read_proc_snapshot,
    resolve_binary,
)


def sample_proc(pid):
    snap = _read_proc_snapshot(pid)
    if snap:
        snap["t"] = round(time.monotonic(), 3)
    return snap


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--binary", default=None)
    parser.add_argument("--out", default="target/bench/soak")
    parser.add_argument("--duration-secs", type=int, default=60)
    parser.add_argument("--engine-cpu", default="")
    parser.add_argument("--echo-cpu", default="")
    parser.add_argument("--upstream-cpu", default="")
    parser.add_argument("--client-cpu", default="")
    parser.add_argument("--max-connections", type=int, default=64)
    args = parser.parse_args()

    binary = resolve_binary(args.binary)
    out = os.path.abspath(args.out)
    os.makedirs(out, exist_ok=True)
    pins = {
        "engine": args.engine_cpu or None,
        "echo": args.echo_cpu or None,
        "upstream": args.upstream_cpu or None,
        "client": args.client_cpu or None,
    }
    stats_path = os.path.join(out, "engine_stats.jsonl")
    harness = Harness(
        binary,
        out,
        "soak",
        pins=pins,
        engine_args=[
            "--health-interval-secs", "2",
            "--health-timeout-secs", "1",
            "--health-fail-threshold", "1",
            "--health-success-threshold", "1",
            "--max-connections", str(args.max_connections),
            "--handshake-timeout-secs", "1",
        ],
        upstream_modes=[{"mode": "normal"}],
    )
    harness.start(stats_out=stats_path)
    pid = harness.engine.proc.pid
    timeline = []
    stop_sampling = threading.Event()

    def sampler_loop():
        while not stop_sampling.is_set():
            snap = sample_proc(pid)
            if snap:
                timeline.append(snap)
            stop_sampling.wait(0.5)

    sampler = threading.Thread(target=sampler_loop, daemon=True)
    sampler.start()

    cycles = 0
    client_runs = 0
    failures = []
    cycle_records = []
    started = time.monotonic()
    deadline = started + args.duration_secs
    scenario_specs = [
        ("echo", "connect_echo", [
            "--streams", "4", "--bytes", "1048576", "--warmup", "0", "--iterations", "3",
        ]),
        ("socks5_echo", "socks5_echo", [
            "--streams", "2", "--bytes", "1048576", "--warmup", "0", "--iterations", "3",
        ]),
        ("churn", "connect_churn", [
            "--streams", "16", "--bytes", "256", "--warmup", "0", "--iterations", "10",
        ]),
        ("socks5_churn", "socks5_churn", [
            "--streams", "8", "--bytes", "256", "--warmup", "0", "--iterations", "10",
        ]),
        ("http_echo", "http_echo", [
            "--streams", "8", "--bytes", "256", "--warmup", "0", "--iterations", "5",
        ]),
        ("limit", "limit_reject", [
            "--max-connections", str(args.max_connections),
            "--streams", "8", "--bytes", "64", "--warmup", "0", "--iterations", "2",
            "--task-timeout-secs", "10",
        ]),
        ("socks5_limit", "socks5_limit_reject", [
            "--max-connections", str(args.max_connections),
            "--streams", "8", "--bytes", "64", "--warmup", "0", "--iterations", "2",
            "--task-timeout-secs", "10",
        ]),
        ("handshake_timeout", "handshake_timeout", [
            "--streams", "2", "--bytes", "64", "--warmup", "0", "--iterations", "1",
            "--task-timeout-secs", "10",
        ]),
    ]

    try:
        while time.monotonic() < deadline:
            cycles += 1
            for label, scenario, extra in scenario_specs:
                if time.monotonic() >= deadline:
                    break
                tag = f"c{cycles}_{label}"
                try:
                    summary, recovery, errors = harness.run_client(
                        scenario, tag, extra + ["--task-timeout-secs", "10"],
                        timeout=30,
                    )
                    client_runs += 1
                    ok = summary["failed_iterations"] == 0
                    if scenario.endswith("limit_reject"):
                        ok = ok and summary.get("recovery_ok") is True
                    if errors or not ok:
                        failures.append(
                            f"cycle {cycles} {scenario}: failed_iterations="
                            f"{summary['failed_iterations']} recovery_ok="
                            f"{summary.get('recovery_ok')} errors={len(errors)}"
                        )
                    record = {
                        "cycle": cycles,
                        "label": label,
                        "scenario": scenario,
                        "failed_iterations": summary["failed_iterations"],
                        "recovery_ok": summary.get("recovery_ok"),
                        "connect_ms_p95": (
                            summary.get("connect_ms_all") or {}
                        ).get("p95"),
                        "throughput_mib_s_median": (
                            summary.get("throughput_mib_s") or {}
                        ).get("median"),
                    }
                    cycle_records.append(record)
                except Exception as exc:
                    failures.append(f"cycle {cycles} {scenario}: {exc}")
                    print(f"[cycle {cycles}] {scenario} ERROR: {exc}", flush=True)
            if cycles % 5 == 0 or time.monotonic() >= deadline:
                snap = sample_proc(pid)
                rss = snap["rss_kb"] if snap else 0
                fds = snap["fds"] if snap else 0
                print(
                    f"[+{time.monotonic() - started:.1f}s] cycles={cycles} "
                    f"runs={client_runs} engine_rss={rss}KB fds={fds} "
                    f"failures={len(failures)}",
                    flush=True,
                )
    finally:
        stop_sampling.set()
        sampler.join(timeout=2.0)
        final_snap = sample_proc(pid)
        if final_snap:
            timeline.append(final_snap)
        harness.stop()

    elapsed = time.monotonic() - started
    rss_values = [s["rss_kb"] for s in timeline]
    fd_values = [s["fds"] for s in timeline]
    threads_values = [s["threads"] for s in timeline]
    rss_first = rss_values[0] if rss_values else 0
    rss_last = rss_values[-1] if rss_values else 0
    fd_first = fd_values[0] if fd_values else 0
    fd_last = fd_values[-1] if fd_values else 0
    fd_max = max(fd_values) if fd_values else 0
    rss_max = max(rss_values) if rss_values else 0
    if rss_last > rss_first + 16384:
        failures.append(f"RSS 持续增长: first={rss_first}KB last={rss_last}KB")
    if rss_max > rss_first + 32768:
        failures.append(f"RSS 峰值过高: first={rss_first}KB max={rss_max}KB")
    if fd_last > fd_first + 32:
        failures.append(f"FD 未回收: first={fd_first} last={fd_last}")
    if fd_max > fd_first + args.max_connections + 128:
        failures.append(
            f"FD 峰值过高: first={fd_first} max={fd_max} "
            f"limit={args.max_connections}"
        )

    stats_lines = []
    if os.path.isfile(stats_path):
        with open(stats_path) as f:
            for line in f:
                line = line.strip()
                if line:
                    try:
                        stats_lines.append(json.loads(line))
                    except Exception:
                        pass
    last_stats = stats_lines[-1] if stats_lines else None
    if last_stats and last_stats.get("upstreams"):
        ups = last_stats["upstreams"]
        if any(u.get("checks_failed", 0) > 0 for u in ups):
            failures.append("正常运行期间健康检查出现失败计数")

    result = {
        "config": {
            "duration_secs": args.duration_secs,
            "max_connections": args.max_connections,
            "pins": pins,
        },
        "elapsed_secs": round(elapsed, 2),
        "cycles": cycles,
        "client_runs": client_runs,
        "engine_process": {
            "rss_kb_first": rss_first,
            "rss_kb_last": rss_last,
            "rss_kb_max": rss_max,
            "rss_kb_median": round(statistics.median(rss_values), 1) if rss_values else 0.0,
            "fd_first": fd_first,
            "fd_last": fd_last,
            "fd_max": fd_max,
            "threads_max": max(threads_values) if threads_values else 0,
            "samples": len(timeline),
        },
        "engine_stats_last": last_stats,
        "timeline": timeline,
        "cycle_records": cycle_records,
        "assertion_failures": failures,
    }
    summary_path = os.path.join(out, "summary.json")
    with open(summary_path, "w") as f:
        json.dump(result, f, indent=2)
    print(
        f"\nSOAK RESULT elapsed={elapsed:.1f}s cycles={cycles} runs={client_runs} "
        f"rss={rss_first}->{rss_last}KB (max {rss_max}) "
        f"fd={fd_first}->{fd_last} (max {fd_max}) "
        f"threads_max={result['engine_process']['threads_max']} "
        f"failures={len(failures)}",
        flush=True,
    )
    print(f"summary written to {summary_path}")
    if failures:
        print("FAILED:")
        for item in failures:
            print(f" - {item}")
        raise SystemExit(1)
    print("SOAK PASSED")


if __name__ == "__main__":
    main()
