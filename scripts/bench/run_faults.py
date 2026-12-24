#!/usr/bin/env python3
"""故障、超时、健康检查与连接上限场景基准化。

覆盖：
- connect_timeout：上游接受连接但不响应，验证拨号超时后返回 502；
- connect_failover：主上游拒连、备用健康，验证优先级链故障切换；
- health_flap：主上游健康检查周期性失败/恢复，验证状态切换与流量迁移；
- limit_reject / socks5_limit_reject：占满连接上限后验证 503 / 0xFF 拒绝与恢复；
- handshake_timeout：客户端只连不发，验证首字节嗅探超时关闭并释放许可。

用法：
  scripts/bench/run_faults.py --out target/bench/faults
"""
import argparse
import json
import os
import time

from orch_common import Harness, ProcessSampler, read_jsonl, resolve_binary


def read_stats(path):
    return read_jsonl(path)


def run_case(binary, out, name, upstream_modes, engine_args, client_runs,
             pins=None, settle_secs=0.2):
    prefix = name
    stats_path = os.path.join(out, prefix + "_engine_stats.jsonl")
    harness = Harness(
        binary,
        out,
        prefix,
        pins=pins or {},
        engine_args=engine_args,
        upstream_modes=upstream_modes,
    )
    harness.start(stats_out=stats_path)
    sampler = ProcessSampler(harness.engine.proc.pid, interval=0.05).start()
    results = {}
    try:
        for tag, scenario, args_list, timeout in client_runs:
            summary, recovery, errors = harness.run_client(
                scenario, tag, args_list, timeout=timeout
            )
            results[tag] = {
                "summary": summary,
                "recovery": recovery,
                "failed_round_events": len(errors),
            }
        if settle_secs > 0:
            time.sleep(settle_secs)
    finally:
        engine_process = sampler.stop()
        harness.stop()
    stats = read_stats(stats_path)
    return {
        "name": name,
        "clients": results,
        "engine_process": engine_process,
        "engine_stats_last": stats[-1] if stats else None,
        "engine_stats_lines": len(stats),
    }, stats


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--binary", default=None)
    parser.add_argument("--out", default="target/bench/faults")
    parser.add_argument("--engine-cpu", default="")
    parser.add_argument("--echo-cpu", default="")
    parser.add_argument("--upstream-cpu", default="")
    parser.add_argument("--client-cpu", default="")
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

    records = {}
    failures = []

    def check(cond, message):
        if not cond:
            failures.append(message)
            print(f"  ASSERT FAIL: {message}", flush=True)

    # 1. 上游接受连接但不响应 -> 2s 拨号超时后 502
    rec, _ = run_case(
        binary, out, "connect_timeout",
        upstream_modes=[{"mode": "hang"}],
        engine_args=["--health-interval-secs", "3600", "--health-timeout-secs", "1"],
        client_runs=[(
            "timeout", "connect_timeout",
            ["--streams", "4", "--bytes", "64", "--warmup", "0",
             "--iterations", "3", "--task-timeout-secs", "10"],
            60,
        )],
        pins=pins,
    )
    records["connect_timeout"] = rec
    s = rec["clients"]["timeout"]["summary"]
    conn_med = s["connect_ms_all"]["median"]
    print(f"[connect_timeout] failures={s['failed_iterations']} "
          f"connect_all p50={conn_med:.1f}ms p95={s['connect_ms_all']['p95']:.1f}ms", flush=True)
    check(s["failed_iterations"] == 0, "connect_timeout 有失败轮次")
    check(1500 <= conn_med <= 5000,
          f"connect_timeout 超时中位应约 2000ms，实际 {conn_med:.1f}ms")

    # 2. 主上游拒连、备用健康 -> 优先级链故障切换
    rec, _ = run_case(
        binary, out, "connect_failover",
        upstream_modes=[{"mode": "closed"}, {"mode": "normal"}],
        engine_args=["--health-interval-secs", "3600", "--health-timeout-secs", "1"],
        client_runs=[(
            "failover", "connect_failover",
            ["--streams", "1", "--bytes", "256", "--warmup", "0",
             "--iterations", "6", "--task-timeout-secs", "10"],
            60,
        )],
        pins=pins,
        settle_secs=0.3,
    )
    records["connect_failover"] = rec
    s = rec["clients"]["failover"]["summary"]
    last = rec["engine_stats_last"]
    ups = last["upstreams"] if last else []
    print(f"[connect_failover] failures={s['failed_iterations']} "
          f"connect p50={s['connect_ms_all']['median']:.3f}ms "
          f"primary_status={ups[0]['status'] if ups else 'N/A'} "
          f"backup_conns={ups[1]['conns'] if len(ups) > 1 else 'N/A'}", flush=True)
    check(s["failed_iterations"] == 0, "connect_failover 有失败轮次")
    check(len(ups) == 2, "connect_failover 缺少引擎上游状态")
    if len(ups) == 2:
        check(ups[0]["status"] == "Down", "主上游拒连后应标记 Down")
        check(ups[1]["conns"] >= 6, "备用上游应承接全部 6 次连接")

    # 3. 健康检查周期性失败/恢复 -> 状态切换与流量迁移
    flap_stats_path = os.path.join(out, "health_flap_engine_stats.jsonl")
    rec, stats = run_case(
        binary, out, "health_flap",
        upstream_modes=[
            {"mode": "flaky", "healthy_ms": 1200, "unhealthy_ms": 1200},
            {"mode": "normal"},
        ],
        engine_args=[
            "--health-interval-secs", "1",
            "--health-timeout-secs", "1",
            "--health-fail-threshold", "1",
            "--health-success-threshold", "1",
            "--health-test-url", "http://health.bench/health",
        ],
        client_runs=[(
            "load", "connect_echo",
            ["--streams", "2", "--bytes", "4194304", "--warmup", "1",
             "--iterations", "1", "--duration-secs", "8",
             "--task-timeout-secs", "30"],
            60,
        )],
        pins=pins,
        settle_secs=0.3,
    )
    prim_statuses = []
    prim_conns = []
    backup_conns = []
    for line in stats:
        ups = line.get("upstreams") or []
        if len(ups) >= 2:
            prim_statuses.append(ups[0]["status"])
            prim_conns.append(ups[0]["conns"])
            backup_conns.append(ups[1]["conns"])
    up_to_down = sum(
        1 for a, b in zip(prim_statuses, prim_statuses[1:])
        if a != "Down" and b == "Down"
    )
    down_to_up = sum(
        1 for a, b in zip(prim_statuses, prim_statuses[1:])
        if a == "Down" and b != "Down"
    )
    transitions = sum(
        1 for a, b in zip(prim_statuses, prim_statuses[1:]) if a != b
    )
    rec["health_transitions"] = {
        "up_to_down": up_to_down,
        "down_to_up": down_to_up,
        "total": transitions,
        "statuses": prim_statuses,
    }
    records["health_flap"] = rec
    s = rec["clients"]["load"]["summary"]
    p_conns = prim_conns[-1] if prim_conns else 0
    b_conns = backup_conns[-1] if backup_conns else 0
    print(f"[health_flap] failures={s['failed_iterations']} "
          f"iterations={s['iterations']} transitions={transitions} "
          f"(down={up_to_down}, up={down_to_up}) "
          f"primary_conns={p_conns} backup_conns={b_conns}", flush=True)
    check(s["failed_iterations"] == 0, "health_flap 流量有失败轮次")
    check(up_to_down >= 1, "健康检查未观察到主上游 Up->Down 切换")
    check(down_to_up >= 1, "健康检查未观察到主上游 Down->Up 恢复")
    check(p_conns > 0 and b_conns > 0, "健康震荡期间流量未同时经过主/备上游")

    # 4. 连接上限拒绝与恢复（HTTP 503 / SOCKS5 0xFF）
    for name, scenario in [
        ("limit_reject", "limit_reject"),
        ("socks5_limit_reject", "socks5_limit_reject"),
    ]:
        rec, _ = run_case(
            binary, out, name,
            upstream_modes=[{"mode": "normal"}],
            engine_args=["--max-connections", "16", "--health-interval-secs", "3600"],
            client_runs=[(
                "limit", scenario,
                ["--max-connections", "16", "--streams", "8", "--bytes", "64",
                 "--warmup", "1", "--iterations", "5", "--task-timeout-secs", "10"],
                60,
            )],
            pins=pins,
        )
        records[name] = rec
        s = rec["clients"]["limit"]["summary"]
        recovery = rec["clients"]["limit"]["recovery"]
        rej_med = s["connect_ms_all"]["median"] if s.get("connect_ms_all") else 0.0
        print(f"[{name}] failures={s['failed_iterations']} "
              f"reject_p50={rej_med:.3f}ms "
              f"rejection_p95={s['connect_ms_all']['p95']:.3f}ms "
              f"recovery_ok={s.get('recovery_ok')}", flush=True)
        check(s["failed_iterations"] == 0, f"{name} 拒绝轮次有失败")
        check(s.get("recovery_ok") is True, f"{name} 释放后恢复连接失败")
        check(recovery is not None and recovery.get("ok") is True,
              f"{name} 缺少 recovery 成功事件")
        check(rej_med < 50.0, f"{name} 拒绝延迟中位过高: {rej_med:.3f}ms")

    # 5. 首字节嗅探超时 + 恢复
    rec, _ = run_case(
        binary, out, "handshake_timeout",
        upstream_modes=[{"mode": "normal"}],
        engine_args=["--handshake-timeout-secs", "2", "--health-interval-secs", "3600"],
        client_runs=[
            (
                "slow", "handshake_timeout",
                ["--streams", "8", "--bytes", "64", "--warmup", "0",
                 "--iterations", "3", "--task-timeout-secs", "10"],
                60,
            ),
            (
                "recovery", "connect_churn",
                ["--streams", "2", "--bytes", "64", "--warmup", "0",
                 "--iterations", "2", "--task-timeout-secs", "10"],
                30,
            ),
        ],
        pins=pins,
    )
    records["handshake_timeout"] = rec
    slow = rec["clients"]["slow"]["summary"]
    recovery = rec["clients"]["recovery"]["summary"]
    hs_med = slow["connect_ms_all"]["median"]
    print(f"[handshake_timeout] failures={slow['failed_iterations']} "
          f"close_p50={hs_med:.1f}ms "
          f"recovery_failures={recovery['failed_iterations']}", flush=True)
    check(slow["failed_iterations"] == 0, "handshake_timeout 有失败轮次")
    check(1700 <= hs_med <= 3500,
          f"handshake_timeout 关闭中位应约 2000ms，实际 {hs_med:.1f}ms")
    check(recovery["failed_iterations"] == 0, "handshake_timeout 后恢复流量失败")

    result = {
        "config": {"pins": pins},
        "records": records,
        "assertion_failures": failures,
    }
    summary_path = os.path.join(out, "summary.json")
    with open(summary_path, "w") as f:
        json.dump(result, f, indent=2)
    print(f"\nsummary written to {summary_path}")
    if failures:
        print(f"FAILED: {len(failures)} assertions")
        for item in failures:
            print(f" - {item}")
        raise SystemExit(1)
    print("ALL FAULT SCENARIOS PASSED")


if __name__ == "__main__":
    main()
