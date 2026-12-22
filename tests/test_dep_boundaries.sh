#!/usr/bin/env bash
# crate 分层门禁：用 cargo tree 断言依赖方向，防止底层反向依赖上层。
#
# 分层（自下而上）：types <- { protocol <- ipc, store } <- core <- { daemon, client <- gui } <- 根二进制 proxyone
# 在仓库根目录运行：bash tests/test_dep_boundaries.sh
# 任一断言失败即退出码 1；cargo tree 自身失败同样计为失败（避免被空输出误判为通过）。
set -u

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2

pass=0
fail=0

# forbid <crate> <禁止出现的包正则> <说明> [target]
forbid() {
  local crate="$1" pat="$2" why="$3" target="${4:-}" out hits
  if ! out=$(cargo tree -p "$crate" -e normal ${target:+--target "$target"} 2>&1); then
    printf 'FAIL - %s: cargo tree 执行失败\n%s\n' "$crate" "$out"
    fail=$((fail + 1))
    return
  fi
  hits=$(printf '%s\n' "$out" | grep -E "$pat" || true)
  if [ -n "$hits" ]; then
    printf 'FAIL - %s 不得依赖 %s：\n%s\n' "$crate" "$why" "$hits"
    fail=$((fail + 1))
  else
    printf 'ok   - %s 不依赖 %s\n' "$crate" "$why"
    pass=$((pass + 1))
  fi
}

# GUI 依赖一旦进入后台/协议层，daemon 与未来的 Native Messaging Host 就会被迫链接 eframe。
GUI='eframe|egui|tray-icon|proxyone-gui'
# 自身那一行也会出现在 cargo tree 输出里，正则只列「下层以外」的 crate。
for target in "" x86_64-pc-windows-msvc; do
  [ -n "$target" ] && printf -- '--- target: %s ---\n' "$target"
  forbid proxyone-types 'proxyone-(protocol|ipc|store|core|daemon|client|gui)|tokio' '其他 proxyone crate / tokio' $target
  forbid proxyone-protocol 'proxyone-(ipc|store|core|daemon|client|gui)|'"$GUI"'|tokio' 'store / core / client / GUI / tokio' $target
  forbid proxyone-ipc 'proxyone-(store|core|daemon|client|gui)|'"$GUI"'|tokio' 'store / core / client / GUI / tokio' $target
  # 存储层只认识数据模型，不得反过来依赖协议、引擎或任何上层。
  forbid proxyone-store 'proxyone-(protocol|ipc|core|daemon|client|gui)|'"$GUI"'|tokio' '其他 proxyone crate / GUI / tokio' $target
  forbid proxyone-core 'proxyone-(ipc|protocol|daemon|client|gui)|'"$GUI" 'client / daemon / GUI' $target
  forbid proxyone-daemon 'proxyone-client|'"$GUI" 'client / GUI' $target
  forbid proxyone-client 'proxyone-(daemon|gui)|'"$GUI" 'daemon / GUI' $target
  forbid proxyone-gui 'proxyone-daemon' 'daemon' $target
  # Native Messaging Host 只做控制通道桥接，不得拉入引擎、GUI 或网络/异步运行时。
  forbid proxyone-nmh 'proxyone-(core|client|gui|daemon)|'"$GUI"'|tokio|native-tls' \
    'core / client / daemon / GUI / tokio / native-tls' $target
done

# Chrome 扩展版本必须与 workspace 版本一致（发版时一起升）。
ws_version="$(grep -A8 '^\[workspace\.package\]' Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)"
ext_version="$(sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' extension/package.json | head -1)"
if [ -n "$ws_version" ] && [ "$ws_version" = "$ext_version" ]; then
  printf 'ok   - extension/package.json 版本与 workspace 一致（%s）\n' "$ext_version"
  pass=$((pass + 1))
else
  printf 'FAIL - 版本不一致：Cargo.toml=[%s] extension/package.json=[%s]\n' "$ws_version" "$ext_version"
  fail=$((fail + 1))
fi

printf '\n依赖门禁：%d 通过，%d 失败\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
