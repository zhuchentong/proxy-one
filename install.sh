#!/usr/bin/env bash
# proxyone Linux x86_64 安装脚本
#
# 一键安装:
#   curl -fsSL https://raw.githubusercontent.com/zhuchentong/proxy-one/main/install.sh | bash
#
# 本地执行:
#   ./install.sh                 # 安装到 ~/.local/bin
#   ./install.sh --system        # 安装到 /usr/local/bin（需要 sudo/root）
#   ./install.sh --prefix DIR    # 安装到 DIR/bin
#
# 说明:
#   - 从 GitHub Releases latest 直链下载 proxyone-linux-x64 与 .sha256（不走 API，无 rate limit）；
#   - 下载遵循 https_proxy / http_proxy 环境变量（curl/wget 原生行为）；
#   - 安装后用 ldd 冒烟检查缺失动态库（本程序需 glibc >= 2.35 与 OpenSSL 3）；
#   - 同时写入 XDG 桌面项（默认 ~/.local/share/applications/proxyone.desktop），
#     应用启动器（KRunner / rofi / wofi 等，Alt+Space 呼出）即可搜索到 proxyone；
#   - 自动尝试 setcap cap_net_admin,cap_net_raw+eip 授予 TUN 模式所需权限（失败会提示手动命令）；
#   - 检测到可用的 systemd 用户实例时生成并启用 proxyone.service（--daemon），
#     --no-service 可跳过；检测到旧 proxyone-headless.service 时只提示迁移，不擅自停机；
#   - 默认安装 Chrome 插件支持组件 proxyone-nmh 并写入用户级 Chrome Host 清单
#     （--no-browser 可跳过；Host 失败只告警，不影响桌面端安装）。
set -euo pipefail

REPO="zhuchentong/proxy-one"
ASSET="proxyone-linux-x64"
# 覆盖下载基地址（供测试 / 镜像使用），默认 GitHub latest release 直链
BASE="${PROXYONE_DOWNLOAD_BASE:-https://github.com/${REPO}/releases/latest/download}"

log() { printf '==> %s\n' "$*"; }
warn() { printf '警告: %s\n' "$*" >&2; }
die() { printf '错误: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<EOF
用法: install.sh [选项]

选项:
  --prefix DIR   安装到 DIR/bin/proxyone（默认 ~/.local）
  --system       安装到 /usr/local/bin（需要 sudo/root 权限）
  --no-setcap    跳过自动授予 TUN 权限（cap_net_admin,cap_net_raw）
  --no-service   跳过 systemd 用户服务（proxyone.service）的生成与启用
  --no-browser   跳过 Chrome 插件支持组件（proxyone-nmh）与 Chrome Host 清单安装
  -h, --help     显示本帮助

一键安装:
  curl -fsSL https://raw.githubusercontent.com/${REPO}/main/install.sh | bash
EOF
}

# ---------------------------------------------------------------- 参数解析
PREFIX=""
SYSTEM=0
SETCAP=1
SERVICE=1
BROWSER=1
while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      [ $# -ge 2 ] || { printf '错误: --prefix 需要一个目录参数\n\n' >&2; usage >&2; exit 2; }
      PREFIX="$2"; shift 2
      ;;
    --system) SYSTEM=1; shift ;;
    --no-setcap) SETCAP=0; shift ;;
    --no-service) SERVICE=0; shift ;;
    --no-browser) BROWSER=0; shift ;;
    -h | --help) usage; exit 0 ;;
    *)
      printf '错误: 未知参数 %s\n\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done
if [ "$SYSTEM" -eq 1 ]; then
  [ -z "$PREFIX" ] || die "--system 与 --prefix 不能同时使用"
  PREFIX="/usr/local"
fi
[ -n "$PREFIX" ] || PREFIX="$HOME/.local"
INSTALL_DIR="$PREFIX/bin"

# ---------------------------------------------------------------- 平台检查
[ "$(uname -s)" = "Linux" ] ||
  die "仅支持 Linux（当前: $(uname -s)）；Windows 请到 https://github.com/${REPO}/releases 手动下载 proxyone.exe"
[ "$(uname -m)" = "x86_64" ] ||
  die "仅支持 x86_64（当前: $(uname -m)）；其他架构请到 https://github.com/${REPO}/releases 手动下载"

# ---------------------------------------------------------------- 下载
command -v sha256sum >/dev/null 2>&1 || die "缺少 sha256sum（coreutils），请先安装"

fetch() { # fetch <url> <输出文件>
  if command -v curl >/dev/null 2>&1; then
    curl -fSL --retry 3 --retry-delay 1 --connect-timeout 15 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --tries=3 --timeout=15 -O "$2" "$1"
  else
    die "需要 curl 或 wget 之一，请先安装"
  fi
}

install_to() { # install_to <src> <dest_dir> <mode> <目标文件名>
  local src="$1" dir="$2" mode="$3" name="$4" sud=""
  if ! mkdir -p "$dir" 2>/dev/null; then
    [ "$(id -u)" -eq 0 ] || sud="sudo"
    log "${dir} 无法直接创建，改用 sudo"
    $sud mkdir -p "$dir"
  fi
  if [ ! -w "$dir" ] && [ "$(id -u)" -ne 0 ]; then
    sud="sudo"
  fi
  if [ -n "$sud" ]; then
    $sud install -m "$mode" "$src" "${dir}/${name}"
  else
    install -m "$mode" "$src" "${dir}/${name}"
  fi
}

TMP_DL="$(mktemp -d "${TMPDIR:-/tmp}/proxyone-install.XXXXXX")"
trap 'rm -rf "$TMP_DL"' EXIT

INSTALLED_MANIFESTS=()

# Chrome 用户配置根目录；以 root 执行 --system 时按 SUDO_USER 的原用户 home/config 定位
browser_config_root() {
  local sudo_user="${SUDO_USER:-}"
  if [ "$(id -u)" -eq 0 ] && [ "$SYSTEM" -eq 1 ]; then
    if [ -n "${CHROME_CONFIG_HOME:-}" ]; then
      printf '%s\n' "$CHROME_CONFIG_HOME"
      return 0
    fi
    if [ -z "$sudo_user" ] || [ "$sudo_user" = "root" ]; then
      return 1
    fi
    local user_home=""
    if command -v getent >/dev/null 2>&1; then
      user_home="$(getent passwd "$sudo_user" 2>/dev/null | cut -d: -f6 || true)"
    fi
    [ -n "$user_home" ] || user_home="/home/$sudo_user"
    printf '%s\n' "${XDG_CONFIG_HOME:-$user_home/.config}"
  elif [ -n "${CHROME_CONFIG_HOME:-}" ]; then
    printf '%s\n' "$CHROME_CONFIG_HOME"
  else
    printf '%s\n' "${XDG_CONFIG_HOME:-$HOME/.config}"
  fi
}

write_chrome_manifests() {
  local nmh="$INSTALL_DIR/proxyone-nmh"
  local manifest_tmp="$TMP_DL/com.zhuchentong.proxyone.json"
  local manifest_name="com.zhuchentong.proxyone.json"
  local config_root
  if ! config_root="$(browser_config_root)"; then
    warn "无法确定原用户的 Chrome 配置目录（直接以 root 运行且无 SUDO_USER），跳过 Chrome Host 清单写入"
    return 0
  fi
  if ! "$nmh" --print-manifest "$nmh" > "$manifest_tmp" 2>/dev/null || [ ! -s "$manifest_tmp" ]; then
    warn "生成 Chrome Host 清单失败（$nmh --print-manifest）"
    return 1
  fi
  local -a channel_dirs=()
  if [ -d "$config_root/google-chrome" ]; then
    channel_dirs=("$config_root/google-chrome")
  else
    local channel
    for channel in google-chrome-beta google-chrome-unstable; do
      if [ -d "$config_root/$channel" ]; then
        channel_dirs+=("$config_root/$channel")
      fi
    done
    if [ "${#channel_dirs[@]}" -eq 0 ]; then
      channel_dirs=("$config_root/google-chrome")
    fi
  fi
  local target_owner=""
  if [ "$(id -u)" -eq 0 ] && [ "$SYSTEM" -eq 1 ] && [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
    target_owner="${SUDO_USER}:$(id -gn "$SUDO_USER" 2>/dev/null || printf '%s' "$SUDO_USER")"
  fi
  local config_root_created=0
  [ -d "$config_root" ] || config_root_created=1
  # 先确保配置根目录存在，必要时在 root --system 路径下归还给原用户
  if [ "$config_root_created" -eq 1 ]; then
    if ! mkdir -p "$config_root"; then
      warn "无法创建 Chrome 配置目录: $config_root"
      return 1
    fi
    if [ -n "$target_owner" ]; then
      chown "$target_owner" "$config_root" 2>/dev/null || true
    fi
  fi
  local channel_dir manifest_dir manifest_file
  for channel_dir in "${channel_dirs[@]}"; do
    manifest_dir="$channel_dir/NativeMessagingHosts"
    manifest_file="$manifest_dir/$manifest_name"
    local channel_created=0 dir_created=0
    [ -d "$channel_dir" ] || channel_created=1
    [ -d "$manifest_dir" ] || dir_created=1
    if ! mkdir -p "$manifest_dir"; then
      warn "无法创建 Chrome Host 清单目录: $manifest_dir"
      return 1
    fi
    if [ -n "$target_owner" ]; then
      if [ "$channel_created" -eq 1 ]; then
        chown "$target_owner" "$channel_dir" 2>/dev/null || true
      fi
      if [ "$dir_created" -eq 1 ]; then
        chown "$target_owner" "$manifest_dir" 2>/dev/null || true
      fi
    fi
    if ! chmod 700 "$manifest_dir"; then
      warn "无法设置 Chrome Host 清单目录权限 0700: $manifest_dir"
      return 1
    fi
    if [ -n "$target_owner" ]; then
      if ! install -m 644 -o "${target_owner%%:*}" -g "${target_owner#*:}" "$manifest_tmp" "$manifest_file"; then
        warn "写入 Chrome Host 清单失败: $manifest_file"
        return 1
      fi
    else
      if ! install -m 644 "$manifest_tmp" "$manifest_file"; then
        warn "写入 Chrome Host 清单失败: $manifest_file"
        return 1
      fi
    fi
    INSTALLED_MANIFESTS+=("$manifest_file")
    log "已写入 Chrome Host 清单: $manifest_file"
  done
}

install_browser_support() {
  local asset="proxyone-nmh-linux-x64"
  log "下载 ${asset}（${BASE}）"
  fetch "${BASE}/${asset}" "${TMP_DL}/${asset}" || {
    warn "下载失败: ${BASE}/${asset}"
    return 1
  }
  fetch "${BASE}/${asset}.sha256" "${TMP_DL}/${asset}.sha256" || {
    warn "下载失败: ${BASE}/${asset}.sha256"
    return 1
  }
  log "校验 ${asset} sha256"
  if ! (cd "$TMP_DL" && sha256sum -c "${asset}.sha256" >/dev/null 2>&1); then
    warn "sha256 校验失败: ${asset}"
    return 1
  fi
  if ! install_to "${TMP_DL}/${asset}" "$INSTALL_DIR" 755 "proxyone-nmh"; then
    warn "安装 proxyone-nmh 失败"
    return 1
  fi
  write_chrome_manifests || return 1
}

log "下载 ${ASSET}（${BASE}）"
fetch "${BASE}/${ASSET}" "${TMP_DL}/${ASSET}" ||
  die "下载失败: ${BASE}/${ASSET}（网络受限时可设置 https_proxy 环境变量后重试）"
fetch "${BASE}/${ASSET}.sha256" "${TMP_DL}/${ASSET}.sha256" ||
  die "下载失败: ${BASE}/${ASSET}.sha256（网络受限时可设置 https_proxy 环境变量后重试）"

log "校验 sha256"
if ! (cd "$TMP_DL" && sha256sum -c "${ASSET}.sha256" >/dev/null 2>&1); then
  die "sha256 校验失败：下载内容不完整或被篡改，已中止安装"
fi

# ---------------------------------------------------------------- 安装
install_to "${TMP_DL}/${ASSET}" "$INSTALL_DIR" 755 "proxyone"
# 相对 --prefix 也要保证后续清单里的路径是绝对路径
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd)"

# ---------------------------------------------------------------- TUN 权限（cap_net_admin,cap_net_raw）
if [ "$SETCAP" -eq 1 ]; then
  log "授予 TUN 权限（cap_net_admin,cap_net_raw）"
  CAP_OK=0
  CAP_ERR=""
  if ! command -v setcap >/dev/null 2>&1; then
    CAP_ERR="未找到 setcap 命令（请安装 libcap）"
  elif [ "$(id -u)" -eq 0 ]; then
    if setcap cap_net_admin,cap_net_raw+eip "$INSTALL_DIR/proxyone" 2>/dev/null; then
      CAP_OK=1
    else
      CAP_ERR="setcap 执行失败（文件系统可能不支持扩展属性）"
    fi
  elif command -v sudo >/dev/null 2>&1; then
    if sudo setcap cap_net_admin,cap_net_raw+eip "$INSTALL_DIR/proxyone"; then
      CAP_OK=1
    else
      CAP_ERR="setcap 执行失败或已取消授权"
    fi
  else
    CAP_ERR="需要 root 或 sudo 才能授予能力"
  fi
  if [ "$CAP_OK" -eq 1 ]; then
    log "已授予 TUN 权限（cap_net_admin,cap_net_raw）"
  else
    printf '警告: 未能自动授予 TUN 权限（%s）；TUN 模式需要该能力，可手动执行:\n  sudo setcap cap_net_admin,cap_net_raw+eip %s\n' \
      "$CAP_ERR" "$INSTALL_DIR/proxyone" >&2
  fi
fi

# ---------------------------------------------------------------- 桌面项（应用启动器可搜索）
DESKTOP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
if [ "$SYSTEM" -eq 1 ]; then
  DESKTOP_DIR="/usr/local/share/applications"
fi
log "安装桌面项（可在应用启动器中搜索 proxyone）"
cat > "$TMP_DL/proxyone.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=proxyone
Comment=轻量级代理故障切换网关（proxy failover gateway）
Exec="$INSTALL_DIR/proxyone"
Terminal=false
Categories=Network;
Keywords=proxy;socks5;http;代理;
EOF
install_to "$TMP_DL/proxyone.desktop" "$DESKTOP_DIR" 644 "proxyone.desktop"

# ---------------------------------------------------------------- systemd 用户服务（proxyone.service）
SYSTEMD_USER_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
if [ "$SERVICE" -eq 0 ]; then
  log "跳过 systemd 用户服务安装（--no-service）"
elif ! command -v systemctl >/dev/null 2>&1 || ! systemctl --user show-environment >/dev/null 2>&1; then
  printf '警告: 未检测到可用的 systemd 用户实例，跳过 proxyone.service 生成与启用；可稍后手动创建 %s/proxyone.service（ExecStart="%s/proxyone" --daemon）并执行: systemctl --user daemon-reload && systemctl --user enable --now proxyone.service\n' \
    "$SYSTEMD_USER_DIR" "$INSTALL_DIR" >&2
else
  log "安装 systemd 用户服务（proxyone.service）"
  cat > "$TMP_DL/proxyone.service" <<EOF
[Unit]
Description=proxyone background proxy daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart="${INSTALL_DIR}/proxyone" --daemon
Restart=on-failure
RestartSec=1
RuntimeDirectory=proxyone
RuntimeDirectoryMode=0700
TimeoutStopSec=20
LimitNOFILE=65536

[Install]
WantedBy=default.target
EOF
  install_to "$TMP_DL/proxyone.service" "$SYSTEMD_USER_DIR" 644 "proxyone.service"
  OLD_SERVICE=0
  if [ -f "${SYSTEMD_USER_DIR}/proxyone-headless.service" ] || \
    systemctl --user is-enabled proxyone-headless.service >/dev/null 2>&1; then
    OLD_SERVICE=1
  fi
  if [ "$OLD_SERVICE" -eq 1 ]; then
    printf '警告: 检测到旧服务 proxyone-headless.service，未自动停止或启用新服务（避免中断当前代理）。请手动迁移:\n  systemctl --user disable --now proxyone-headless.service\n  systemctl --user daemon-reload\n  systemctl --user enable --now proxyone.service\n' >&2
  else
    if systemctl --user daemon-reload >/dev/null 2>&1 && \
      systemctl --user enable proxyone.service >/dev/null 2>&1 && \
      systemctl --user restart proxyone.service >/dev/null 2>&1; then
      log "已启用并启动 proxyone.service（后台 daemon，开机常驻）"
    else
      printf '警告: 生成 %s/proxyone.service 成功，但启用/启动失败；请手动执行: systemctl --user daemon-reload && systemctl --user enable --now proxyone.service\n' \
        "$SYSTEMD_USER_DIR" >&2
    fi
  fi
  if command -v loginctl >/dev/null 2>&1; then
    LINGER="$(loginctl show-user "${USER:-$(id -un)}" -p Linger 2>/dev/null || true)"
    if [ "$LINGER" = "Linger=no" ]; then
      printf '提示: 当前用户未开启 lingering，未登录桌面时后台服务不会随开机启动；可执行: loginctl enable-linger %s\n' "${USER:-$(id -un)}"
    fi
  fi
fi

# ---------------------------------------------------------------- Chrome 插件支持组件与 Host 清单
if [ "$BROWSER" -eq 1 ]; then
  if install_browser_support; then
    log "已安装插件支持组件: ${INSTALL_DIR}/proxyone-nmh"
  else
    warn "插件支持组件或 Chrome Host 清单安装失败；桌面端本身已正常安装，可稍后重新运行 install.sh 重试"
  fi
else
  log "跳过插件支持组件与 Chrome Host 清单安装（--no-browser）"
fi

# ---------------------------------------------------------------- 安装后检查
log "检查动态库依赖"
if command -v ldd >/dev/null 2>&1; then
  MISSING="$(ldd "${INSTALL_DIR}/proxyone" 2>/dev/null | grep -i 'not found' || true)"
  if [ -n "$MISSING" ]; then
    printf '警告: 缺少以下动态库，程序可能无法启动:\n%s\n' "$MISSING" >&2
    printf '本程序需要 glibc >= 2.35 与 OpenSSL 3 的较新发行版。\n' >&2
  fi
fi

case ":$PATH:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    # shellcheck disable=SC2016  # 刻意原样打印 $PATH 字面量，供用户复制
    printf '提示: %s 不在 PATH 中，请将下一行加入 ~/.bashrc 或 ~/.zshrc 后重新登录:\n  export PATH="%s:$PATH"\n' \
      "$INSTALL_DIR" "$INSTALL_DIR"
    ;;
esac

log "安装完成: ${INSTALL_DIR}/proxyone"
printf '后台服务: systemctl --user status proxyone.service（默认启用；安装时用 --no-service 可跳过）\n'
printf '启动界面: %s/proxyone（GUI）\n' "$INSTALL_DIR"
printf '后台守护: %s/proxyone --daemon（兼容旧参数 --headless）\n' "$INSTALL_DIR"
printf 'TUN 权限自检: %s/proxyone --check-tun-cap\n' "$INSTALL_DIR"
if [ "$BROWSER" -eq 1 ] && [ -x "${INSTALL_DIR}/proxyone-nmh" ]; then
  printf '插件支持组件: %s/proxyone-nmh\n' "$INSTALL_DIR"
  if [ "${#INSTALLED_MANIFESTS[@]}" -gt 0 ]; then
    for manifest in "${INSTALLED_MANIFESTS[@]}"; do
      printf 'Chrome Host 清单: %s\n' "$manifest"
    done
  fi
fi
printf '卸载: systemctl --user disable --now proxyone.service 2>/dev/null; rm -f %s/proxyone %s/proxyone.desktop %s/proxyone.service\n' \
  "$INSTALL_DIR" "$DESKTOP_DIR" "$SYSTEMD_USER_DIR"
if [ "$BROWSER" -eq 1 ] && [ -x "${INSTALL_DIR}/proxyone-nmh" ]; then
  printf '卸载插件支持组件: rm -f %s/proxyone-nmh\n' "$INSTALL_DIR"
  if [ "${#INSTALLED_MANIFESTS[@]}" -gt 0 ]; then
    for manifest in "${INSTALLED_MANIFESTS[@]}"; do
      printf '卸载 Chrome Host 清单: rm -f %s\n' "$manifest"
    done
  fi
fi
