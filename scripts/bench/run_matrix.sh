#!/usr/bin/env bash
# R4 基准矩阵：release 构建后跑本地 echo/CONNECT 场景（经 mock HTTP 上游）。
# 用法：scripts/bench/run_matrix.sh [输出目录]
# 可用环境变量覆盖：STREAMS_LIST="1 4" BYTES=16777216 WARMUP=2 ITERATIONS=10
#                    LOG_LIST="0 1" PIN_CPU="" SCENARIO=connect_echo
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${1:-$ROOT/target/bench}"
mkdir -p "$OUT"
cd "$ROOT"

STREAMS_LIST="${STREAMS_LIST:-1 4}"
BYTES="${BYTES:-16777216}"
WARMUP="${WARMUP:-2}"
ITERATIONS="${ITERATIONS:-10}"
LOG_LIST="${LOG_LIST:-0 1}"
PIN_CPU="${PIN_CPU:-}"
SCENARIO="${SCENARIO:-connect_echo}"

cargo build --release -p proxyone-core --example engine_bench
BIN="$ROOT/target/release/examples/engine_bench"

{
  echo "# engine_bench baseline"
  echo "date=$(date -Is)"
  echo "uname=$(uname -a)"
  echo "rustc=$(rustc --version)"
  echo "head=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  echo "loadavg=$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"
  echo "scenario=$SCENARIO"
  echo "streams_list=$STREAMS_LIST"
  echo "bytes=$BYTES"
  echo "warmup=$WARMUP"
  echo "iterations=$ITERATIONS"
  echo "forward_log_list=$LOG_LIST"
  echo "pin_cpu=${PIN_CPU:-none}"
} > "$OUT/env.txt"

for streams in $STREAMS_LIST; do
  for log in $LOG_LIST; do
    prefix=""
    if [ "$SCENARIO" != "connect_echo" ]; then
      prefix="${SCENARIO}_"
    fi
    tag="${prefix}streams${streams}_log${log}"
    extra=(--scenario "$SCENARIO")
    if [ "$log" = "1" ]; then
      extra+=(--forward-log)
    fi
    if [ -n "$PIN_CPU" ]; then
      extra+=(--pin-cpu "$PIN_CPU")
    fi
    "$BIN" \
      --streams "$streams" \
      --bytes "$BYTES" \
      --warmup "$WARMUP" \
      --iterations "$ITERATIONS" \
      --json-out "$OUT/$tag.jsonl" \
      "${extra[@]}" >"$OUT/$tag.log" 2>&1
    echo "== $tag =="
    grep '"event":"summary"' "$OUT/$tag.jsonl" || true
  done
done

echo "baseline written to $OUT"
