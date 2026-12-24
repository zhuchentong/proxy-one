#!/usr/bin/env python3
"""交替运行多个 engine_bench 二进制做 A/B 对比。

本机负载或调频会造成明显的时间漂移，顺序连续跑两个变体容易把噪声当成收益。
本脚本按轮次交替（并轮换起始位置）执行各变体，把原始 JSONL/日志保存到 --out，
并汇总 mean/median/p95/stddev、connect、CPU、RSS 与相对基线变化。

用法：
  scripts/bench/ab_compare.py --out target/bench/ab --rounds 4 --iterations 10 \
      --streams 1,4 --bytes 16777216 --warmup 1 \
      base=/tmp/bench/base variant=/tmp/bench/variant
"""
import argparse
import json
import math
import os
import statistics
import subprocess


def percentile(sorted_values, p):
    if not sorted_values:
        return 0.0
    rank = math.ceil((p / 100.0) * len(sorted_values))
    idx = max(0, min(len(sorted_values) - 1, rank - 1))
    return sorted_values[idx]


def parse_variants(items):
    variants = {}
    for item in items:
        if "=" not in item:
            raise SystemExit(f"变体格式应为 name=path: {item}")
        name, path = item.split("=", 1)
        name = name.strip()
        if not name or not path or name in variants:
            raise SystemExit(f"变体名称非法或重复: {item}")
        if not os.path.isfile(path):
            raise SystemExit(f"找不到基准二进制: {path}")
        variants[name] = os.path.abspath(path)
    if len(variants) < 1:
        raise SystemExit("至少需要一个变体")
    return variants


def run_variant(binary, scenario, streams, bytes_, warmup, iterations, pin_cpu, json_path, log_path):
    cmd = [
        binary,
        "--scenario", scenario,
        "--streams", str(streams),
        "--bytes", str(bytes_),
        "--warmup", str(warmup),
        "--iterations", str(iterations),
        "--json-out", json_path,
    ]
    if pin_cpu:
        cmd += ["--pin-cpu", pin_cpu]
    with open(log_path, "w") as log:
        subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, check=True)
    with open(json_path) as f:
        lines = [json.loads(line) for line in f if line.strip()]
    iters = [
        x for x in lines
        if x.get("event") == "iteration" and x.get("phase") == "measure"
    ]
    summaries = [x for x in lines if x.get("event") == "summary"]
    if not iters or not summaries:
        raise SystemExit(f"基准输出缺少 iteration/summary: {json_path}")
    return iters, summaries[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", default="target/bench/ab", help="输出目录")
    parser.add_argument("--rounds", type=int, default=4, help="每个变体的交替轮次数")
    parser.add_argument("--iterations", type=int, default=10, help="每轮正式迭代次数")
    parser.add_argument("--warmup", type=int, default=1, help="每轮预热次数")
    parser.add_argument("--streams", default="1,4", help="逗号分隔的并发流数")
    parser.add_argument("--bytes", type=int, default=16 * 1024 * 1024, help="每流每轮字节数")
    parser.add_argument("--pin-cpu", default="", help="传给 engine_bench 的 --pin-cpu 规格")
    parser.add_argument("--scenario", default="connect_echo", help="传给 engine_bench 的场景")
    parser.add_argument("variants", nargs="+", help="name=path（第一个为基线）")
    args = parser.parse_args()

    variants = parse_variants(args.variants)
    names = list(variants)
    base_name = names[0]
    streams_list = [int(x) for x in args.streams.split(",") if x.strip()]
    if args.rounds <= 0 or args.iterations <= 0 or not streams_list:
        raise SystemExit("rounds/iterations/streams 必须大于 0")

    out = os.path.abspath(args.out)
    os.makedirs(out, exist_ok=True)
    records = {s: {name: [] for name in names} for s in streams_list}
    summaries = {s: {name: [] for name in names} for s in streams_list}

    for streams in streams_list:
        for r in range(args.rounds):
            order = names if r % 2 == 0 else list(reversed(names))
            shift = r % len(order)
            order = order[shift:] + order[:shift]
            for name in order:
                tag = f"s{streams}_{name}_r{r + 1}"
                json_path = os.path.join(out, tag + ".jsonl")
                log_path = os.path.join(out, tag + ".log")
                iters, summary = run_variant(
                    variants[name], args.scenario, streams, args.bytes, args.warmup,
                    args.iterations, args.pin_cpu, json_path, log_path,
                )
                records[streams][name].extend(iters)
                summaries[streams][name].append(summary)
                print(
                    f"[s={streams} r={r + 1}] {name}: "
                    f"mean={summary['throughput_mib_s']['mean']:.1f} "
                    f"median={summary['throughput_mib_s']['median']:.1f} "
                    f"connect_med={summary['connect_ms']['median']:.3f}ms "
                    f"cpu_ms={summary['cpu_ms']['mean']:.1f} "
                    f"rss={summary['rss_kb_max']}KB",
                    flush=True,
                )

    result = {
        "config": {
            "scenario": args.scenario,
            "rounds": args.rounds,
            "iterations": args.iterations,
            "warmup": args.warmup,
            "streams": streams_list,
            "bytes": args.bytes,
            "pin_cpu": args.pin_cpu or None,
            "base": base_name,
            "variants": variants,
        },
        "results": {},
    }
    print("\n=== AGGREGATE ===")
    for streams in streams_list:
        result["results"][str(streams)] = {}
        base_iters = records[streams][base_name]
        base_iter_med = statistics.median([x["throughput_mib_s"] for x in base_iters])
        base_round_med = statistics.median(
            [x["throughput_mib_s"]["median"] for x in summaries[streams][base_name]]
        )
        for name in names:
            iters = records[streams][name]
            tputs = [x["throughput_mib_s"] for x in iters]
            sorted_tputs = sorted(tputs)
            conns = [x["connect_ms"] for x in iters]
            conn_rates = [x.get("conns_per_s", 0.0) for x in iters]
            cpus = [x["cpu_ms"] for x in iters]
            round_meds = [x["throughput_mib_s"]["median"] for x in summaries[streams][name]]
            item = {
                "n": len(tputs),
                "failures_total": sum(x["failures"] for x in iters),
                "throughput_mean": round(statistics.mean(tputs), 2),
                "throughput_median": round(statistics.median(tputs), 2),
                "throughput_p95": round(percentile(sorted_tputs, 95.0), 2),
                "throughput_stddev": round(statistics.pstdev(tputs), 2),
                "round_medians": [round(x, 1) for x in round_meds],
                "vs_base_iter_median_pct": round((statistics.median(tputs) / base_iter_med - 1) * 100, 2),
                "vs_base_round_median_pct": round((statistics.median(round_meds) / base_round_med - 1) * 100, 2),
                "connect_median_ms": round(statistics.median(conns), 3),
                "connect_p95_ms": round(percentile(sorted(conns), 95.0), 3),
                "conns_per_s_median": round(statistics.median(conn_rates), 2),
                "conns_per_s_p95": round(percentile(sorted(conn_rates), 95.0), 2),
                "cpu_ms_mean": round(statistics.mean(cpus), 1),
                "rss_kb_max": max(x["rss_kb"] for x in iters),
            }
            result["results"][str(streams)][name] = item
            print(
                f"s={streams} {name:10s} n={item['n']:3d} "
                f"mean={item['throughput_mean']:7.2f} median={item['throughput_median']:7.2f} "
                f"p95={item['throughput_p95']:7.2f} stddev={item['throughput_stddev']:6.2f} "
                f"vs_base(iter_med)={item['vs_base_iter_median_pct']:+.2f}% "
                f"vs_base(round_med)={item['vs_base_round_median_pct']:+.2f}% "
                f"connect_med={item['connect_median_ms']:.3f}ms "
                f"conns_s={item['conns_per_s_median']:.1f} "
                f"cpu_ms={item['cpu_ms_mean']:.1f} rss_max={item['rss_kb_max']}KB "
                f"failed={item['failures_total']}"
            )

    summary_path = os.path.join(out, "summary.json")
    with open(summary_path, "w") as f:
        json.dump(result, f, indent=2)
    print(f"\nsummary written to {summary_path}")


if __name__ == "__main__":
    main()
