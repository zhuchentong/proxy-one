//! 平台抽象层（后台/系统侧）：系统代理、开机启动、单实例与 TUN 的按平台实现。
//!
//! 约定：平台差异全部收在本层，统一用「模块级 `#[cfg]` + `#[path]` 文件对」
//! 切换（该模式在 rustc 1.95 下经双平台验证，autostart/sysproxy 即此形态）；
//! 业务层只面向 `platform::` 下的同名 API，不写 `#[cfg]` 分支。
//!
//!
//! 界面侧能力（托盘、窗口显隐、激活通道）在 `proxyone-gui` 的 `platform` 模块。

#[cfg(windows)]
#[path = "autostart_windows.rs"]
pub mod autostart;
#[cfg(not(windows))]
#[path = "autostart_linux.rs"]
pub mod autostart;

#[cfg(windows)]
#[path = "sysproxy_windows.rs"]
pub mod sysproxy;
#[cfg(not(windows))]
#[path = "sysproxy_linux.rs"]
pub mod sysproxy;

#[cfg(windows)]
#[path = "instance_windows.rs"]
pub mod instance;
#[cfg(not(windows))]
#[path = "instance_linux.rs"]
pub mod instance;

/// 拉起后台 daemon（GUI 启动时 / 断线页按钮 / 浏览器扩展 Host 共用）。
#[cfg(windows)]
#[path = "daemon_launch_windows.rs"]
pub mod daemon_launch;
#[cfg(not(windows))]
#[path = "daemon_launch_linux.rs"]
pub mod daemon_launch;

// TUN 数据面目前仅 Linux 全链路可用；Windows 侧路由/权限/环境探测已落地
// （S1），数据面与引擎接线（tun_setup 去 gate）在 S2。跨平台纯逻辑模块在其余
// 平台没有调用方，这里对非 Linux 豁免 dead_code 以通过 `clippy -D warnings`；
// Linux 侧保持严格，未使用项必须清理。
/// TUN 旁路表周期同步：Linux 实现对照 main 表同步策略表；Windows 为空壳（行为不变）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "linux")]
#[path = "tun_bypass_linux.rs"]
pub mod tun_bypass;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(not(target_os = "linux"))]
#[path = "tun_bypass_stub.rs"]
pub mod tun_bypass;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// TUN 启用前置检查：与其他 TUN / VPN 的冲突判定（跨平台纯逻辑）。
pub mod tun_conflict;
/// TUN 路由管理：Linux rtnetlink / Windows IP Helper；其余平台 stub。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "linux")]
#[path = "tun_routes_linux.rs"]
pub mod tun_routes;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "windows")]
#[path = "tun_routes_windows.rs"]
pub mod tun_routes;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[path = "tun_routes_stub.rs"]
pub mod tun_routes;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// TUN 路由安装规格与默认路由探测（跨平台纯逻辑）。
pub mod tun_routes_spec;

/// tun2proxy 数据面嵌入（TUN 模式转发内核）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod tun_embed;

/// TUN 上游出站豁免：本机回环上游的出站流量绕过 TUN（nftables 规则的自动识别与刷新）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod tun_exempt;

/// TUN 权限（cap_net_admin / Windows 管理员令牌）检查与授权。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "linux")]
#[path = "tun_auth_linux.rs"]
pub mod tun_auth;
#[cfg(target_os = "windows")]
#[path = "tun_auth_windows.rs"]
pub mod tun_auth;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[path = "tun_auth_stub.rs"]
pub mod tun_auth;

/// TUN 运行环境探测与提示（/dev/net/tun、systemd-resolved、全局 IPv6）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod tun_env;

/// TUN 期间的系统 DNS 接管（Windows：改 TUN 适配器 DNS + 缓存刷新）。
#[cfg(target_os = "windows")]
#[path = "tun_dns_windows.rs"]
pub mod tun_dns;

/// 上游进程节点 IP 嗅探（Windows：GetExtendedTcpTable OWNER_PID）。
#[cfg(target_os = "windows")]
#[path = "tun_peers_windows.rs"]
pub mod tun_peers;

/// 上游进程出站逐流拦截（Windows：按连接表属主识别并直连，防 TUN 环路）。
#[cfg(target_os = "windows")]
#[path = "tun_guard_windows.rs"]
pub mod tun_guard;

/// 命令行输出（Windows 发布版需要先附着父进程的控制台）。
pub mod console;
pub mod desktop;
pub mod fd_limit;
// 目录约定已下沉到 `proxyone_types::paths`；这里保留 `platform::dirs` 别名，
// 后台/系统侧模块（autostart/sysproxy/instance/config）沿用原路径。
pub use proxyone_types::paths as dirs;
