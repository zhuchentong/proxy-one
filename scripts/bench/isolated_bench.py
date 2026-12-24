#!/usr/bin/env python3
"""多进程隔离基准：echo / upstream / engine / client 各自独立进程并可绑核。

与单进程 `engine_bench --role all` 相比：
- 客户端、echo、mock 上游与引擎进程隔离，客户端测量不受引擎同进程调度影响；
- 通过 /proc/<engine_pid> 独立采集引擎进程的 CPU、RSS、FD、线程数；
- 汇总单连接 connect_ms 的 p50/p95/p99/p999，用于高并发尾延迟验证。

用法：
  scripts/bench/isolated_bench.py --out target/bench/isolated \
    --streams 1,4,16,64 --bytes 1048576 --warmup 2 --iterations 10 --rounds 3 \
    --engine-cpu 2 --echo-cpu 3 --upstream-cpu 4 --client-cpu 5
"""
import argparse
import json
import os
import statistics

from orch_common import Harness, ProcessSampler, resolve_binary


def median(values):
    return round(statistics.median(values), 3) if values else 0.0


def aggregate_rounds(records):
    summaries = [r["client_summary"] for r in records]
    tput_med = [s["throughput_mib_s"]["median"] for s in summaries]
    tput_p95 = [s["throughput_mib_s"]["p95"] for s in summaries]
    round_conn_p95 = [s["connect_ms"]["p95"] for s in summaries]
    all_conn = [s.get("connect_ms_all") or {} for s in summaries]
    conn_med = [c.get("median", 0.0) for c in all_conn]
    conn_p95 = [c.get("p95", 0.0) for c in all_conn]
    conn_p99 = [c.get("p99", 0.0) for c in all_conn]
    conn_p999 = [c.get("p999", 0.0) for c in all_conn]
    conn_max = [c.get("max", c.get("p999", 0.0)) for c in all_conn]
    eng = [r["engine_process"] for r in records]
    return {
        "rounds": len(records),
        "failed_iterations": sum(s.get("failed_iterations", 0) for s in summaries),
        "connect_samples": sum(s.get("connect_samples", 0) for s in summaries),
        "throughput_mib_s_round_median": median(tput_med),
        "throughput_mib_s_round_p95": median(tput_p95),
        "round_connect_max_p95_ms": median(round_conn_p95),
        "connect_ms_all_median": median(conn_med),
        "connect_ms_all_p95": median(conn_p95),
        "connect_ms_all_p99": median(conn_p99),
        "connect_ms_all_p999": median(conn_p999),
        "connect_ms_all_p999_max": round(max(conn_max), 3) if conn_max else 0.0,
        "engine_cpu_pct_median": median([e["cpu_pct"] for e in eng]),
        "engine_cpu_ms_median": median([e["cpu_ms"] for e in eng]),
        "engine_rss_kb_max": max(e["rss_kb_max"] for e in eng),
        "engine_rss_kb_mean": round(statistics.mean(e["rss_kb_mean"] for e in eng), 1),
        "engine_fd_max": max(e["fd_max"] for e in eng),
        "engine_threads_max": max(e["threads_max"] for e in eng),
    }


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--binary", default=None, help="engine_bench 二进制路径")
    parser.add_argument("--out", default="target/bench/isolated", help="输出目录")
    parser.add_argument("--scenarios", default="connect_echo", help="逗号分隔场景")
    parser.add_argument("--streams", default="1,4,16,64", help="逗号分隔并发流数")
    parser.add_argument("--bytes", type=int, default=1024 * 1024, help="每流每轮字节数")
    parser.add_argument("--warmup", type=int, default=2)
    parser.add_argument("--iterations", type=int, default=10)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--engine-cpu", default="", help="engine 进程绑核规格")
    parser.add_argument("--echo-cpu", default="", help="echo 进程绑核规格")
    parser.add_argument("--upstream-cpu", default="", help="upstream 进程绑核规格")
    parser.add_argument("--client-cpu", default="", help="client 进程绑核规格")
    parser.add_argument("--forward-log", action="store_true", help="引擎开启 forward_log")
    parser.add_argument("--task-timeout-secs", type=int, default=60)
    parser.add_argument("--client-timeout-secs", type=int, default=300)
    args = parser.parse_args()

    binary = resolve_binary(args.binary)
    out = os.path.abspath(args.out)
    os.makedirs(out, exist_ok=True)
    scenarios = [s.strip() for s in args.scenarios.split(",") if s.strip()]
    streams_list = [int(x) for x in args.streams.split(",") if x.strip()]
    if not scenarios or not streams_list or args.rounds <= 0 or args.iterations <= 0:
        raise SystemExit("scenarios/streams/rounds/iterations 不能为空或 <=0")

    pins = {
        "engine": args.engine_cpu or None,
        "echo": args.echo_cpu or None,
        "upstream": args.upstream_cpu or None,
        "client": args.client_cpu or None,
    }
    engine_args = ["--health-interval-secs", "3600"]
    if args.forward_log:
        engine_args.append("--forward-log")

    all_records = []
    aggregate = {}
    for scenario in scenarios:
        aggregate[scenario] = {}
        for streams in streams_list:
            records = []
            for round_idx in range(1, args.rounds + 1):
                prefix = f"{scenario}_s{streams}_r{round_idx}"
                stats_path = os.path.join(out, prefix + "_engine_stats.jsonl")
                harness = Harness(
                    binary,
                    out,
                    prefix,
                    pins=pins,
                    engine_args=engine_args,
                    upstream_modes=[{"mode": "normal"}],
                )
                harness.start(stats_out=stats_path)
                sampler = ProcessSampler(harness.engine.proc.pid, interval=0.05).start()
                try:
                    summary, recovery, errors = harness.run_client(
                        scenario,
                        "client",
                        [
                            "--streams", str(streams),
                            "--bytes", str(args.bytes),
                            "--warmup", str(args.warmup),
                            "--iterations", str(args.iterations),
                            "--task-timeout-secs", str(args.task_timeout_secs),
                        ],
                        timeout=args.client_timeout_secs,
                    )
                finally:
                    engine_process = sampler.stop()
                    harness.stop()
                record = {
                    "scenario": scenario,
                    "streams": streams,
                    "round": round_idx,
                    "engine_process": engine_process,
                    "client_summary": summary,
                    "errors": len(errors),
                    "recovery": recovery,
                }
                records.append(record)
                all_records.append(record)
                print(
                    f"[{scenario} s={streams} r={round_idx}] "
                    f"tput_med={summary['throughput_mib_s']['median']:.1f}MiB/s "
                    f"conn_p99={summary['connect_ms_all']['p99']:.3f}ms "
                    f"engine_rss={engine_process['rss_kb_max']}KB "
                    f"engine_fd={engine_process['fd_max']} "
                    f"engine_cpu={engine_process['cpu_pct']:.1f}% "
                    f"failed={summary['failed_iterations']}",
                    flush=True,
                )
            agg = aggregate_rounds(records)
            aggregate[scenario][str(streams)] = agg
            print(
                f"== {scenario} s={streams} AGG == "
                f"tput_med={agg['throughput_mib_s_round_median']:.1f}MiB/s "
                f"connect_all p50={agg['connect_ms_all_median']:.3f} "
                f"p95={agg['connect_ms_all_p95']:.3f} "
                f"p99={agg['connect_ms_all_p99']:.3f} "
                f"p999={agg['connect_ms_all_p999']:.3f}ms "
                f"engine_rss_max={agg['engine_rss_kb_max']}KB "
                f"engine_fd_max={agg['engine_fd_max']} "
                f"engine_cpu={agg['engine_cpu_pct_median']:.1f}% "
                f"failed={agg['failed_iterations']}",
                flush=True,
            )

    result = {
        "config": {
            "binary": binary,
            "scenarios": scenarios,
            "streams": streams_list,
            "bytes": args.bytes,
            "warmup": args.warmup,
            "iterations": args.iterations,
            "rounds": args.rounds,
            "pins": pins,
            "forward_log": args.forward_log,
        },
        "aggregate": aggregate,
        "records": all_records,
    }
    summary_path = os.path.join(out, "summary.json")
    with open(summary_path, "w") as f:
        json.dump(result, f, indent=2)
    print(f"\nsummary written to {summary_path}")


if __name__ == "__main__":
    main()
