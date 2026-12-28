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
export XDG_STATE_HOME="$WORK/xdg-state"
export XDG_RUNTIME_DIR="$WORK/runtime"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"
export FAKE_SYSTEMCTL_LOG="$WORK/systemctl.log"
: > "$FAKE_SYSTEMCTL_LOG"
common_bin="$WORK/common-bin"
mkdir -p "$common_bin"
cat > "$common_bin/systemctl" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${FAKE_SYSTEMCTL_LOG:-/dev/null}"
case " $* " in
  *" is-enabled proxyone-headless.service "*) exit 1 ;;
  *" is-enabled proxyone.service "*)
    enabled_state="${FAKE_SERVICE_ENABLED:-enabled}"
    printf '%s\n' "$enabled_state"
    [ "$enabled_state" = "enabled" ] && exit 0 || exit 1
    ;;
  *" is-active --quiet proxyone.service "*)
    [ "${FAKE_SERVICE_ACTIVE:-1}" = "1" ] && exit 0 || exit 3
    ;;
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

# 生成一份假 release 资产：<dir>/{proxyone-linux-x64, proxyone-nmh-linux-x64 及各自 .sha256}
make_fixture() {
  local dir="$1"
  mkdir -p "$dir"
  printf '#!/bin/sh\necho fixture-ok\n' > "$dir/proxyone-linux-x64"
  chmod +x "$dir/proxyone-linux-x64"
  cat > "$dir/proxyone-nmh-linux-x64" <<'NMH'
#!/usr/bin/env bash
if [ "${1:-}" = "--print-manifest" ]; then
  [ $# -eq 2 ] || exit 2
  case "$2" in
    /*) ;;
    *) printf '错误: path 必须是绝对路径\n' >&2; exit 2 ;;
  esac
  printf '{"name":"com.zhuchentong.proxyone","description":"ProxyOne 本地代理控制通道（Chrome 插件 ↔ proxyone 后台服务）","path":"%s","type":"stdio","allowed_origins":["chrome-extension://hjdlajoblilabnkgmlfhddnnifnkknfa/"]}\n' "$2"
  exit 0
fi
echo nmh-fixture-ok
NMH
  chmod +x "$dir/proxyone-nmh-linux-x64"
  (cd "$dir" && sha256sum proxyone-linux-x64 > proxyone-linux-x64.sha256)
  (cd "$dir" && sha256sum proxyone-nmh-linux-x64 > proxyone-nmh-linux-x64.sha256)
}

# 只有桌面端、没有 Host 资产的 release fixture
make_fixture_without_nmh() {
  local dir="$1"
  make_fixture "$dir"
  rm -f "$dir/proxyone-nmh-linux-x64" "$dir/proxyone-nmh-linux-x64.sha256"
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

# ---------------------------------------------------------------- 用例 1a: Chrome 插件支持组件与 Host 清单
manifest_default="$XDG_CONFIG_HOME/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"
check "默认安装 proxyone-nmh 到 \$prefix/bin" test -x "$dest/bin/proxyone-nmh"
[ -x "$dest/bin/proxyone-nmh" ] && check "proxyone-nmh 假件可运行" test "$("$dest/bin/proxyone-nmh")" = "nmh-fixture-ok"
check "默认写入 Chrome Host 清单" test -f "$manifest_default"
check "清单 path 为实际安装绝对路径" grep -qF "\"path\":\"$dest/bin/proxyone-nmh\"" "$manifest_default"
check "清单 name 为 com.zhuchentong.proxyone" grep -qF '"name":"com.zhuchentong.proxyone"' "$manifest_default"
check "清单 type 为 stdio" grep -qF '"type":"stdio"' "$manifest_default"
check "清单 allowed_origins 指向真实扩展 ID" grep -qF 'chrome-extension://hjdlajoblilabnkgmlfhddnnifnkknfa/' "$manifest_default"
check "清单目录权限 0700" test "$(stat -c %a "$(dirname "$manifest_default")")" = "700"
check "清单文件权限 0644" test "$(stat -c %a "$manifest_default")" = "644"
check "输出包含插件支持组件路径" grep -qF "插件支持组件: $dest/bin/proxyone-nmh" "$WORK/out1"
check "输出包含 Chrome Host 清单路径" grep -qF "Chrome Host 清单: $manifest_default" "$WORK/out1"
check "输出包含 --uninstall 卸载提示" grep -qF "install.sh --uninstall" "$WORK/out1"
check "输出包含安装记录路径" grep -qF "安装记录: $XDG_STATE_HOME/proxyone/install-record" "$WORK/out1"
record_default="$XDG_STATE_HOME/proxyone/install-record"
check "已写入用户级安装记录" test -f "$record_default"
check "安装记录包含安装目录" grep -qF "INSTALL_DIR=$dest/bin" "$record_default"
check "安装记录包含 PREFIX" grep -qF "PREFIX=$dest" "$record_default"
check "安装记录包含桌面项路径" grep -qF "DESKTOP_FILE=$XDG_DATA_HOME/applications/proxyone.desktop" "$record_default"
check "安装记录包含 systemd unit 路径" grep -qF "UNIT_FILE=$XDG_CONFIG_HOME/systemd/user/proxyone.service" "$record_default"
check "安装记录包含 Chrome Host 清单路径" grep -qF "MANIFEST=$manifest_default" "$record_default"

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
check "安装后调用 setcap cap_net_admin,cap_net_raw+eip" grep -qF "setcap cap_net_admin,cap_net_raw+eip $dest/bin/proxyone" "$log_setcap"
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
check "--help 说明 --no-browser" grep -q -- "--no-browser" "$WORK/out6"
check "--help 说明 --uninstall" grep -q -- "--uninstall" "$WORK/out6"
check "--help 说明 --purge" grep -q -- "--purge" "$WORK/out6"
bash "$SCRIPT" --purge > "$WORK/out6p" 2>&1
check "--purge 未配合 --uninstall 时退出码非 0" test $? -ne 0

# ---------------------------------------------------------------- 用例 4a: 相对 --prefix 仍写绝对 path + CHROME_CONFIG_HOME 生效
dir="$WORK/fixture1"
rel_root="$WORK/rel-root"; mkdir -p "$rel_root"
chrome_rel="$WORK/chrome-rel-config"
(cd "$rel_root" && CHROME_CONFIG_HOME="$chrome_rel" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "rel-dest" --no-setcap --no-service > "$WORK/out4a" 2>&1)
rc=$?
manifest_rel="$chrome_rel/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"
check "相对 --prefix 安装退出码 0" test "$rc" -eq 0
check "相对 --prefix 安装成功" test -x "$rel_root/rel-dest/bin/proxyone"
check "相对 --prefix 清单 path 仍为绝对路径" grep -qF "\"path\":\"$rel_root/rel-dest/bin/proxyone-nmh\"" "$manifest_rel"
check "CHROME_CONFIG_HOME 优先生效（清单写入指定目录）" test -f "$manifest_rel"

# ---------------------------------------------------------------- 用例 4b: Beta / Unstable 通道目录
dir="$WORK/fixture1"
beta_cfg="$WORK/chrome-beta-config"
mkdir -p "$beta_cfg/google-chrome-beta" "$beta_cfg/google-chrome-unstable"
dest_beta="$WORK/dest-beta"
CHROME_CONFIG_HOME="$beta_cfg" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest_beta" --no-setcap --no-service > "$WORK/out4b" 2>&1
rc=$?
manifest_beta="$beta_cfg/google-chrome-beta/NativeMessagingHosts/com.zhuchentong.proxyone.json"
manifest_unstable="$beta_cfg/google-chrome-unstable/NativeMessagingHosts/com.zhuchentong.proxyone.json"
check "Beta/Unstable 通道安装退出码 0" test "$rc" -eq 0
check "存在 Beta 通道时写入 beta 清单" test -f "$manifest_beta"
check "存在 Unstable 通道时写入 unstable 清单" test -f "$manifest_unstable"
check "beta/unstable 清单 path 一致" bash -c "grep -qF '\"path\":\"$dest_beta/bin/proxyone-nmh\"' '$manifest_beta' && grep -qF '\"path\":\"$dest_beta/bin/proxyone-nmh\"' '$manifest_unstable'"
check "存在 beta/unstable 时不写 google-chrome 默认目录" test ! -e "$beta_cfg/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"

# ---------------------------------------------------------------- 用例 4c: --no-browser 跳过 Host 与清单
dir="$WORK/fixture1"
dest_nb="$WORK/dest-no-browser"
chrome_nb="$WORK/chrome-no-browser"
CHROME_CONFIG_HOME="$chrome_nb" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest_nb" --no-setcap --no-service --no-browser > "$WORK/out4c" 2>&1
rc=$?
check "--no-browser 安装退出码 0" test "$rc" -eq 0
check "--no-browser 仍安装 proxyone" test -x "$dest_nb/bin/proxyone"
check "--no-browser 不安装 proxyone-nmh" test ! -e "$dest_nb/bin/proxyone-nmh"
check "--no-browser 不写 Chrome Host 清单" test ! -e "$chrome_nb/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"
check "--no-browser 输出跳过说明" grep -q "跳过插件支持组件与 Chrome Host 清单安装" "$WORK/out4c"

# ---------------------------------------------------------------- 用例 4d: 清单可重复生成
dir="$WORK/fixture1"
dest_rep="$WORK/dest-repeat"
chrome_rep="$WORK/chrome-repeat-config"
manifest_rep="$chrome_rep/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"
CHROME_CONFIG_HOME="$chrome_rep" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest_rep" --no-setcap --no-service > "$WORK/out4d-1" 2>&1
rc1=$?
cp "$manifest_rep" "$WORK/manifest-first.json" 2>/dev/null || true
CHROME_CONFIG_HOME="$chrome_rep" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest_rep" --no-setcap --no-service > "$WORK/out4d-2" 2>&1
rc2=$?
check "清单首次生成退出码 0" test "$rc1" -eq 0
check "重复运行退出码 0" test "$rc2" -eq 0
check "重复运行后清单仍存在且内容一致" cmp -s "$WORK/manifest-first.json" "$manifest_rep"
check "重复运行后目录权限仍为 0700" test "$(stat -c %a "$(dirname "$manifest_rep")")" = "700"

# ---------------------------------------------------------------- 用例 4e: Host 下载失败只告警，桌面端仍正常安装
dir_nomh="$WORK/fixture-nomh"; make_fixture_without_nmh "$dir_nomh"
dest_nomh="$WORK/dest-nomh"
chrome_nomh="$WORK/chrome-nomh-config"
CHROME_CONFIG_HOME="$chrome_nomh" PROXYONE_DOWNLOAD_BASE="file://$dir_nomh" bash "$SCRIPT" --prefix "$dest_nomh" --no-setcap --no-service > "$WORK/out4e" 2>&1
rc=$?
check "Host 下载失败时安装仍退出 0" test "$rc" -eq 0
check "Host 下载失败时 proxyone 正常安装" test -x "$dest_nomh/bin/proxyone"
check "Host 下载失败时不落盘 proxyone-nmh" test ! -e "$dest_nomh/bin/proxyone-nmh"
check "Host 下载失败时不写清单" test ! -e "$chrome_nomh/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"
check "Host 下载失败输出警告" grep -q "警告: .*插件支持组件" "$WORK/out4e"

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
check "旧服务存在时提示本次升级未重启后台服务" grep -q "本次升级未重启后台服务" "$WORK/out5c"
check "旧服务存在时不自动 enable 新服务" bash -c "! grep -q 'enable proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "旧服务存在时不自动 restart 新服务" bash -c "! grep -q 'restart proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "旧服务存在时仍生成新 unit" grep -qF "ExecStart=\"$dest/bin/proxyone\" --daemon" "$XDG_CONFIG_HOME/systemd/user/proxyone.service"
rm -f "$XDG_CONFIG_HOME/systemd/user/proxyone-headless.service"

# ---------------------------------------------------------------- 用例 5d: 未开启 lingering 时给出提示
: > "$FAKE_SYSTEMCTL_LOG"
dir="$WORK/fixture1"; dest="$WORK/dest5d"
FAKE_LINGER="Linger=no" PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest" --no-setcap > "$WORK/out5d" 2>&1
check "Linger=no 时输出 enable-linger 提示" grep -q "enable-linger" "$WORK/out5d"

# ---------------------------------------------------------------- 用例 6: 覆盖升级、运行中 GUI 提示与原子替换
dir_v2="$WORK/fixture-v2"; make_fixture "$dir_v2"
printf '#!/bin/sh\necho fixture-v2\n' > "$dir_v2/proxyone-linux-x64"
chmod +x "$dir_v2/proxyone-linux-x64"
(cd "$dir_v2" && sha256sum proxyone-linux-x64 > proxyone-linux-x64.sha256)
dest_up="$WORK/dest-upgrade"; env_up="$WORK/env-upgrade"
mkdir -p "$env_up/config" "$env_up/data" "$env_up/state" "$env_up/chrome"
XDG_CONFIG_HOME="$env_up/config" XDG_DATA_HOME="$env_up/data" XDG_STATE_HOME="$env_up/state" \
  CHROME_CONFIG_HOME="$env_up/chrome" PROXYONE_DOWNLOAD_BASE="file://$dir" \
  bash "$SCRIPT" --prefix "$dest_up" --no-setcap --no-service > "$WORK/out6-1" 2>&1
check "升级前首次安装退出码 0" test $? -eq 0
# 用一个真实 ELF 进程模拟正在运行的旧 GUI（脚本假件是 shell 脚本，/proc/exe 指向解释器）。
cp "$(command -v sleep)" "$dest_up/bin/proxyone"
"$dest_up/bin/proxyone" 30 &
gui_pid=$!
sleep 0.2
XDG_CONFIG_HOME="$env_up/config" XDG_DATA_HOME="$env_up/data" XDG_STATE_HOME="$env_up/state" \
  CHROME_CONFIG_HOME="$env_up/chrome" PROXYONE_DOWNLOAD_BASE="file://$dir_v2" \
  bash "$SCRIPT" --prefix "$dest_up" --no-setcap --no-service > "$WORK/out6-2" 2>&1
rc=$?
kill "$gui_pid" 2>/dev/null || true
wait "$gui_pid" 2>/dev/null || true
check "覆盖升级退出码 0" test "$rc" -eq 0
check "升级后二进制内容为新版本" test "$("$dest_up/bin/proxyone")" = "fixture-v2"
check "升级检测到运行中的旧 GUI 并提示手动重启" grep -q "桌面界面仍在运行" "$WORK/out6-2"
check "升级提示完全退出后重新打开" grep -q "请完全退出后重新打开" "$WORK/out6-2"
check "原子替换后无临时文件残留" bash -c "! find '$dest_up/bin' -maxdepth 1 -name '.proxyone.new.*' | grep -q ."

# ---------------------------------------------------------------- 用例 6b: --no-setcap 升级旧带 TUN 能力文件给出丢失警告
cap_bin="$WORK/cap-bin"; mkdir -p "$cap_bin"
cat > "$cap_bin/getcap" <<'FAKE'
#!/usr/bin/env bash
printf '%s cap_net_admin,cap_net_raw=eip\n' "${1:-}"
FAKE
chmod +x "$cap_bin/getcap"
dest_cap="$WORK/dest-cap"; env_cap="$WORK/env-cap"
mkdir -p "$dest_cap/bin" "$env_cap/config" "$env_cap/data" "$env_cap/state"
printf '#!/bin/sh\necho old\n' > "$dest_cap/bin/proxyone"; chmod +x "$dest_cap/bin/proxyone"
PATH="$cap_bin:$PATH" XDG_CONFIG_HOME="$env_cap/config" XDG_DATA_HOME="$env_cap/data" \
  XDG_STATE_HOME="$env_cap/state" PROXYONE_DOWNLOAD_BASE="file://$dir" \
  bash "$SCRIPT" --prefix "$dest_cap" --no-setcap --no-service --no-browser > "$WORK/out6b" 2>&1
rc=$?
check "--no-setcap 覆盖旧带 cap 文件退出码 0" test "$rc" -eq 0
check "--no-setcap 升级提示旧 TUN 能力已清除" grep -q "旧文件原有的 TUN 能力已随替换清除" "$WORK/out6b"

# ---------------------------------------------------------------- 用例 6c: 已禁用服务升级时保持禁用
dest_dis="$WORK/dest-disabled"; env_dis="$WORK/env-disabled"
mkdir -p "$env_dis/config/systemd/user" "$env_dis/data" "$env_dis/state"
printf '[Unit]\nDescription=old\n' > "$env_dis/config/systemd/user/proxyone.service"
: > "$FAKE_SYSTEMCTL_LOG"
FAKE_SERVICE_ENABLED=disabled FAKE_SERVICE_ACTIVE=0 \
  XDG_CONFIG_HOME="$env_dis/config" XDG_DATA_HOME="$env_dis/data" XDG_STATE_HOME="$env_dis/state" \
  PROXYONE_DOWNLOAD_BASE="file://$dir" bash "$SCRIPT" --prefix "$dest_dis" --no-setcap --no-browser > "$WORK/out6c" 2>&1
rc=$?
check "已禁用服务升级退出码 0" test "$rc" -eq 0
check "已禁用服务升级后不自动 enable" bash -c "! grep -q -- '--user enable proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "已禁用且未运行的升级不自动 restart" bash -c "! grep -q -- '--user restart proxyone.service' '$FAKE_SYSTEMCTL_LOG'"
check "保持禁用时 unit 已更新 ExecStart" grep -qF "ExecStart=\"$dest_dis/bin/proxyone\" --daemon" "$env_dis/config/systemd/user/proxyone.service"
check "输出说明服务保持禁用" grep -q "禁用" "$WORK/out6c"

# ---------------------------------------------------------------- 用例 6d: --no-service 升级时提示手动重启正在运行的服务
dest_ns="$WORK/dest-nosvc"; env_ns="$WORK/env-nosvc"
mkdir -p "$env_ns/config/systemd/user" "$env_ns/data" "$env_ns/state"
printf '[Unit]\nDescription=old\n' > "$env_ns/config/systemd/user/proxyone.service"
: > "$FAKE_SYSTEMCTL_LOG"
FAKE_SERVICE_ACTIVE=1 XDG_CONFIG_HOME="$env_ns/config" XDG_DATA_HOME="$env_ns/data" \
  XDG_STATE_HOME="$env_ns/state" PROXYONE_DOWNLOAD_BASE="file://$dir" \
  bash "$SCRIPT" --prefix "$dest_ns" --no-setcap --no-service --no-browser > "$WORK/out6d" 2>&1
rc=$?
check "--no-service 升级退出码 0" test "$rc" -eq 0
check "--no-service 检测到运行中旧服务并提示手动重启" grep -q "正在运行旧版本" "$WORK/out6d"
check "--no-service 提示 restart 命令" grep -q "systemctl --user restart proxyone.service" "$WORK/out6d"

# ---------------------------------------------------------------- 用例 6e: 拒绝 sudo 整体运行（用户边界隔离）
fake_id_bin="$WORK/fake-id-bin"; mkdir -p "$fake_id_bin"
cat > "$fake_id_bin/id" <<'FAKE'
#!/usr/bin/env bash
if [ "${1:-}" = "-u" ]; then printf '0\n'; exit 0; fi
exec /usr/bin/id "$@"
FAKE
chmod +x "$fake_id_bin/id"
dest_sudo="$WORK/dest-sudo"
PATH="$fake_id_bin:$PATH" SUDO_USER=alice PROXYONE_DOWNLOAD_BASE="file://$dir" \
  bash "$SCRIPT" --system > "$WORK/out6e" 2>&1
rc=$?
check "sudo 整体运行被拒绝（退出码非 0）" test "$rc" -ne 0
check "sudo 拒绝提示以普通用户运行" grep -q "请勿使用 sudo 运行整个安装脚本" "$WORK/out6e"
check "sudo 拒绝时不落盘二进制" test ! -e "$dest_sudo/bin/proxyone"

# ---------------------------------------------------------------- 用例 7: 按安装记录卸载（保留用户数据）
dest_un="$WORK/dest-uninstall"; env_un="$WORK/env-uninstall"
mkdir -p "$env_un/config" "$env_un/data" "$env_un/state" "$env_un/chrome"
XDG_CONFIG_HOME="$env_un/config" XDG_DATA_HOME="$env_un/data" XDG_STATE_HOME="$env_un/state" \
  CHROME_CONFIG_HOME="$env_un/chrome" PROXYONE_DOWNLOAD_BASE="file://$dir" \
  bash "$SCRIPT" --prefix "$dest_un" --no-setcap > "$WORK/out7-1" 2>&1
check "卸载用例安装退出码 0" test $? -eq 0
manifest_un="$env_un/chrome/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json"
unit_un="$env_un/config/systemd/user/proxyone.service"
desktop_un="$env_un/data/applications/proxyone.desktop"
record_un="$env_un/state/proxyone/install-record"
mkdir -p "$env_un/data/proxyone"
printf 'keep-me\n' > "$env_un/data/proxyone/config.db"
: > "$FAKE_SYSTEMCTL_LOG"
XDG_CONFIG_HOME="$env_un/config" XDG_DATA_HOME="$env_un/data" XDG_STATE_HOME="$env_un/state" \
  CHROME_CONFIG_HOME="$env_un/chrome" bash "$SCRIPT" --uninstall > "$WORK/out7-2" 2>&1
rc=$?
check "按安装记录卸载退出码 0" test "$rc" -eq 0
check "卸载删除主程序" test ! -e "$dest_un/bin/proxyone"
check "卸载删除插件支持组件" test ! -e "$dest_un/bin/proxyone-nmh"
check "卸载删除桌面项" test ! -e "$desktop_un"
check "卸载删除 systemd unit" test ! -e "$unit_un"
check "卸载删除 Chrome Host 清单" test ! -e "$manifest_un"
check "卸载删除安装记录" test ! -e "$record_un"
check "卸载保留用户数据目录" test -f "$env_un/data/proxyone/config.db"
check "卸载输出说明保留用户数据" grep -q "已保留用户数据目录" "$WORK/out7-2"
check "卸载停止并禁用 systemd 用户服务" grep -q -- "--user disable --now proxyone.service" "$FAKE_SYSTEMCTL_LOG"

# ---------------------------------------------------------------- 用例 7b: --uninstall --purge 删除用户数据
dest_pg="$WORK/dest-purge"; env_pg="$WORK/env-purge"
mkdir -p "$env_pg/config" "$env_pg/data" "$env_pg/state"
XDG_CONFIG_HOME="$env_pg/config" XDG_DATA_HOME="$env_pg/data" XDG_STATE_HOME="$env_pg/state" \
  PROXYONE_DOWNLOAD_BASE="file://$dir" \
  bash "$SCRIPT" --prefix "$dest_pg" --no-setcap --no-service --no-browser > "$WORK/out7b-1" 2>&1
check "purge 用例安装退出码 0" test $? -eq 0
mkdir -p "$env_pg/data/proxyone" "$env_pg/config/proxyone"
printf 'db\n' > "$env_pg/data/proxyone/config.db"
printf 'legacy\n' > "$env_pg/config/proxyone/config.toml"
XDG_CONFIG_HOME="$env_pg/config" XDG_DATA_HOME="$env_pg/data" XDG_STATE_HOME="$env_pg/state" \
  bash "$SCRIPT" --uninstall --purge > "$WORK/out7b-2" 2>&1
rc=$?
check "--uninstall --purge 退出码 0" test "$rc" -eq 0
check "purge 删除用户数据目录" test ! -e "$env_pg/data/proxyone"
check "purge 删除用户配置目录" test ! -e "$env_pg/config/proxyone"
check "purge 仍删除主程序" test ! -e "$dest_pg/bin/proxyone"
check "purge 删除安装记录" test ! -e "$env_pg/state/proxyone/install-record"

# ---------------------------------------------------------------- 用例 8: 真实 GitHub latest 下载（可达时执行）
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
