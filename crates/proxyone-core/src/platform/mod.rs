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

// TUN 仅 Linux 实现。跨平台纯逻辑模块在其余平台没有调用方，这里对非 Linux
// 豁免 dead_code 以通过 `clippy -D warnings`；Linux 侧保持严格，未使用项必须清理。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// TUN 启用前置检查：与其他 TUN / VPN 的冲突判定（跨平台纯逻辑）。
pub mod tun_conflict;
/// TUN 路由管理：Linux rtnetlink 实现；其余平台 stub（TUN 数据面仅 Linux）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "linux")]
#[path = "tun_routes_linux.rs"]
pub mod tun_routes;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(not(target_os = "linux"))]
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

/// TUN 权限（cap_net_admin）检查与按需授权。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(target_os = "linux")]
#[path = "tun_auth_linux.rs"]
pub mod tun_auth;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(not(target_os = "linux"))]
#[path = "tun_auth_stub.rs"]
pub mod tun_auth;

/// TUN 运行环境探测与提示（/dev/net/tun、systemd-resolved、全局 IPv6）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod tun_env;

/// 命令行输出（Windows 发布版需要先附着父进程的控制台）。
pub mod console;
pub mod desktop;
// 目录约定已下沉到 `proxyone_types::paths`；这里保留 `platform::dirs` 别名，
// 后台/系统侧模块（autostart/sysproxy/instance/config）沿用原路径。
pub use proxyone_types::paths as dirs;
