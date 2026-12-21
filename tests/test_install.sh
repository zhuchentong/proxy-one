#!/usr/bin/env bash
# install.sh 行为测试：无需 root，不触碰真实 ~/.local。
# 网络用例（真实 GitHub 下载）在无法访问时自动跳过；设 SKIP_NETWORK=1 可强制跳过。
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="$ROOT/install.sh"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/proxyone-install-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
# 隔离 HOME/XDG 目录与 systemctl/loginctl，避免测试触碰真实用户服务与配置
export HOME="$WORK/home"
export XDG_CONFIG_HOME="$WORK/xdg-config"
export XDG_DATA_HOME="$WORK/xdg"
export XDG_RUNTIME_DIR="$WORK/runtime"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR"
export FAKE_SYSTEMCTL_LOG="$WORK/systemctl.log"
: > "$FAKE_SYSTEMCTL_LOG"
common_bin="$WORK/common-bin"
mkdir -p "$common_bin"
cat > "$common_bin/systemctl" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${FAKE_SYSTEMCTL_LOG:-/dev/null}"
case " $* " in
  *" is-enabled proxyone-headless.service "*) exit 1 ;;
esac
exit 0
FAKE
cat > "$common_bin/loginctl" <<'FAKE'
#!/usr/bin/env bash
case " $* " in
  *" -p Linger "*) printf '%s\n' "${FAKE_LINGER:-Linger=yes}" ;;
esac
exit 0
FAKE
chmod +x "$common_bin/systemctl" "$common_bin/loginctl"
export PATH="$common_bin:$PATH"

pass=0
fail=0
ok()  { printf 'ok   - %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL - %s\n' "$1"; fail=$((fail + 1)); }

check() { # check <描述> <条件命令...>
  local desc="$1"; shift
  if "$@"; then ok "$desc"; else bad "$desc"; fi
}

# 生成一份假 release 资产：<dir>/{proxyone-linux-x64, proxyone-linux-x64.sha256}
make_fixture() {
  local dir="$1"
  mkdir -p "$dir"
  printf '#!/bin/sh\necho fixture-ok\n' > "$dir/proxyone-linux-x64"
  chmod +x "$dir/proxyone-linux-x64"
  (cd "$dir" && sha256sum proxyone-linux-x64 > proxyone-linux-x64.sha256)
}

# 篡改校验和的资产
make_bad_fixture() {
  local dir="$1"
  make_fixture "$dir"
  (cd "$dir" && sed -i 's/^\([0-9a-f]\)/0\1/;s/^\(0\)\{2,\}/00/' proxyone-linux-x64.sha256)
  # 确保与真实值不同
  (cd "$dir" && echo "0000000000000000000000000000000000000000000000000000000000000000  proxyone-linux-x64" > proxyone-linux-x64.sha256)
}

# ---------------------------------------------------------------- 前提
if [ ! -f "$SCRIPT" ]; then
  bad "install.sh 存在（$SCRIPT 不存在，先实现它）"
  printf '\n%d 通过, %d 失败\n' "$pass" "$fail"
  exit 1
fi
ok "install.sh 存在"

# ---------------------------------------------------------------- 用例 1: 正常安装（本地 fixture，--prefix）
dir="$WORK/fixture1"; dest="$WORK/dest1"; make_fixture "$dir"
PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" --no-setcap > "$WORK/out1" 2>&1
rc=$?
check "正常安装退出码 0" test "$rc" -eq 0
check "安装到 \$prefix/bin/proxyone" test -x "$dest/bin/proxyone"
[ -x "$dest/bin/proxyone" ] && check "安装产物可执行且内容正确" test "$("$dest/bin/proxyone")" = "fixture-ok"
check "成功输出包含安装路径" grep -qF "$dest/bin/proxyone" "$WORK/out1"
check "非 PATH 目录安装后给出 PATH 提示" grep -q "PATH" "$WORK/out1"

# ---------------------------------------------------------------- 用例 1b: 桌面项（launcher 可搜索）
desktop="$WORK/xdg/applications/proxyone.desktop"
check "桌面项已写入 XDG applications" test -f "$desktop"
check "桌面项 Exec 为安装绝对路径" grep -qF "$dest/bin/proxyone" "$desktop"
check "桌面项含 Keywords 关键字" grep -q "^Keywords=" "$desktop"
check "卸载提示包含桌面项" grep -q "proxyone.desktop" "$WORK/out1"

check "默认生成 systemd 用户服务 unit" test -f "$XDG_CONFIG_HOME/systemd/user/proxyone.service"
unit1="$XDG_CONFIG_HOME/systemd/user/proxyone.service"
check "unit ExecStart 指向安装路径并带 --daemon" grep -qF "ExecStart=\"$dest/bin/proxyone\" --daemon" "$unit1"
check "unit 使用 Restart=on-failure" grep -q "^Restart=on-failure$" "$unit1"
check "unit 设置 RuntimeDirectory=proxyone" grep -q "^RuntimeDirectory=proxyone$" "$unit1"
check "unit WantedBy=default.target" grep -q "^WantedBy=default.target$" "$unit1"
check "默认启用并启动 proxyone.service" grep -q "enable proxyone.service" "$FAKE_SYSTEMCTL_LOG"
check "默认重启 proxyone.service 应用新版本" grep -q "restart proxyone.service" "$FAKE_SYSTEMCTL_LOG"
check "输出包含已启用 proxyone.service" grep -q "已启用并启动 proxyone.service" "$WORK/out1"

# ---------------------------------------------------------------- 用例 1c: TUN 权限自动授予
dir="$WORK/fixture-setcap"; dest="$WORK/dest-setcap"; make_fixture "$dir"
fakebin="$WORK/fakebin"; mkdir -p "$fakebin"
log_setcap="$WORK/setcap.log"; : > "$log_setcap"
cat > "$fakebin/setcap" <<'EOF'
#!/usr/bin/env bash
printf 'setcap %s\n' "$*" >> "$FAKE_SETCAP_LOG"
EOF
cat > "$fakebin/sudo" <<'EOF'
#!/usr/bin/env bash
# 假 sudo：记下调用参数后直接执行后续命令
printf 'sudo %s\n' "$*" >> "$FAKE_SETCAP_LOG"
exec "$@"
EOF
chmod +x "$fakebin/setcap" "$fakebin/sudo"
PATH="$fakebin:$PATH" FAKE_SETCAP_LOG="$log_setcap" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" > "$WORK/out1c" 2>&1
rc=$?
check "setcap 授权路径退出码 0" test "$rc" -eq 0
check "安装后调用 setcap cap_net_admin+eip" grep -qF "setcap cap_net_admin+eip $dest/bin/proxyone" "$log_setcap"
check "成功输出包含已授予 TUN 权限" grep -q "已授予 TUN 权限" "$WORK/out1c"
check "输出包含 --check-tun-cap 自检提示" grep -q -- "--check-tun-cap" "$WORK/out1c"

# ---------------------------------------------------------------- 用例 2: sha256 校验失败
dir="$WORK/fixture2"; dest="$WORK/dest2"; make_bad_fixture "$dir"
PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" > "$WORK/out2" 2>&1
rc=$?
check "校验失败退出码非 0" test "$rc" -ne 0
check "校验失败时不落盘二进制" test ! -e "$dest/bin/proxyone"
check "校验失败输出中文错误（含「校验」）" grep -q "校验" "$WORK/out2"

# ---------------------------------------------------------------- 用例 3: 资产不存在（404 语义）
dir="$WORK/empty"; dest="$WORK/dest3"; mkdir -p "$dir"
PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" > "$WORK/out3" 2>&1
rc=$?
check "下载失败退出码非 0" test "$rc" -ne 0
check "下载失败时不落盘二进制" test ! -e "$dest/bin/proxyone"
check "下载失败输出中文错误（含「下载」）" grep -q "下载" "$WORK/out3"

# ---------------------------------------------------------------- 用例 4: 参数校验
bash "$SCRIPT" --bogus-flag > "$WORK/out4" 2>&1
check "未知参数退出码非 0" test $? -ne 0
bash "$SCRIPT" --system --prefix "$WORK/x" > "$WORK/out5" 2>&1
check "--system 与 --prefix 冲突退出码非 0" test $? -ne 0
bash "$SCRIPT" --help > "$WORK/out6" 2>&1
check "--help 退出码 0" test $? -eq 0
check "--help 说明 --prefix" grep -q -- "--prefix" "$WORK/out6"
check "--help 说明 --no-setcap" grep -q -- "--no-setcap" "$WORK/out6"
check "--help 说明 --no-service" grep -q -- "--no-service" "$WORK/out6"

# ---------------------------------------------------------------- 用例 5: 管道模式（模拟 curl | bash）
dir="$WORK/fixture1"; dest="$WORK/dest5"
PROXYONE_DOWNLOAD_BASE="file://$dir" bash -s -- --prefix "$dest" --no-setcap < "$SCRIPT" > "$WORK/out7" 2>&1
check "管道模式（stdin 执行 + 传参）安装成功" test -x "$dest/bin/proxyone"

# ---------------------------------------------------------------- 用例 5b: --no-service 跳过服务安装
rm -rf "$XDG_CONFIG_HOME/systemd"
: > "$FAKE_SYSTEMCTL_LOG"
dir="$WORK/fixture1"; dest="$WORK/dest5b"
PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" --no-setcap --no-service > "$WORK/out5b" 2>&1
check "--no-service 安装成功" test $? -eq 0
check "--no-service 不写 proxyone.service" test ! -e "$XDG_CONFIG_HOME/systemd/user/proxyone.service"
check "--no-service 不调用 systemctl 启用服务" bash -c "! grep -q 'enable proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "输出说明跳过服务安装" grep -q "跳过 systemd 用户服务安装" "$WORK/out5b"

# ---------------------------------------------------------------- 用例 5c: 旧 proxyone-headless.service 迁移提示（不擅自停机）
mkdir -p "$XDG_CONFIG_HOME/systemd/user"
echo "[Unit]" > "$XDG_CONFIG_HOME/systemd/user/proxyone-headless.service"
: > "$FAKE_SYSTEMCTL_LOG"
dir="$WORK/fixture1"; dest="$WORK/dest5c"
PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" --no-setcap > "$WORK/out5c" 2>&1
rc=$?
check "检测旧服务时安装仍退出 0" test "$rc" -eq 0
check "输出提示旧 proxyone-headless.service 迁移" grep -q "proxyone-headless.service" "$WORK/out5c"
check "旧服务存在时不自动 enable 新服务" bash -c "! grep -q 'enable proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "旧服务存在时不自动 restart 新服务" bash -c "! grep -q 'restart proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "旧服务存在时仍生成新 unit" grep -qF "ExecStart=\"$dest/bin/proxyone\" --daemon" "$XDG_CONFIG_HOME/systemd/user/proxyone.service"
rm -f "$XDG_CONFIG_HOME/systemd/user/proxyone-headless.service"

# ---------------------------------------------------------------- 用例 5d: 未开启 lingering 时给出提示
: > "$FAKE_SYSTEMCTL_LOG"
dir="$WORK/fixture1"; dest="$WORK/dest5d"
FAKE_LINGER="Linger=no" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" --no-setcap > "$WORK/out5d" 2>&1
check "Linger=no 时输出 enable-linger 提示" grep -q "enable-linger" "$WORK/out5d"

# ---------------------------------------------------------------- 用例 6: 真实 GitHub latest 下载（可达时执行）
if [ "${SKIP_NETWORK:-0}" = "1" ]; then
  printf 'skip - 真实下载用例（SKIP_NETWORK=1）\n'
elif curl -fsS -m 10 -o /dev/null https://github.com >/dev/null 2>&1; then
  dest="$WORK/dest-real"
  bash "$SCRIPT" --prefix "$dest" --no-setcap > "$WORK/out8" 2>&1
  rc=$?
  check "真实下载安装退出码 0" test "$rc" -eq 0
  check "真实二进制已落盘且可执行" test -x "$dest/bin/proxyone"
  if [ -x "$dest/bin/proxyone" ]; then
    size="$(stat -c %s "$dest/bin/proxyone" 2>/dev/null || echo 0)"
    check "真实二进制体积 > 1MB" test "$size" -gt 1000000
    check "本机动态库完整（ldd 无 not found）" bash -c "! ldd '$dest/bin/proxyone' 2>/dev/null | grep -q 'not found'"
  fi
else
  printf 'skip - 真实下载用例（GitHub 不可达）\n'
fi

# ---------------------------------------------------------------- 汇总
printf '\n%d 通过, %d 失败\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
