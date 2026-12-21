//! proxyone 桌面界面：eframe 应用、页面与交互（`ui`）、界面侧平台能力
//! （托盘 / 窗口显隐 / Sway 激活通道，`platform`），以及 GUI 进程入口
//! （[`run_gui_local`] / [`run_gui_remote`]）。
//!
//! 后台常驻（daemon、无界面模式）与系统侧能力不在这里，见 `proxyone-daemon` /
//! `proxyone-core`；界面经 `proxyone-client` 的 `Backend` 访问进程内引擎（非 Linux）
//! 或本地 daemon（Linux IPC）。本 crate 不被 daemon / client / core 依赖。

mod platform;
mod runner;
mod ui;

/// 桌面模式（非 Linux 本地进程内引擎后端）：加载中文字体与主题后进入 GUI。
#[cfg(not(target_os = "linux"))]
pub use runner::run_gui_local;
/// Linux 桌面 GUI：连接后台 daemon；daemon 不可用时保持窗口可见显示连接错误页。
#[cfg(target_os = "linux")]
pub use runner::run_gui_remote;

/// GUI 单实例的激活通道：根二进制在启动界面前先 `bind()` 监听，
/// 第二实例拿不到锁时用 `notify_existing()` 唤起已有窗口。
#[cfg(target_os = "linux")]
pub use platform::gui_activation;

// 根二进制的 `main` 以 eframe 的错误类型作为返回值：这里 re-export，
// 使根 crate 不必直接依赖 eframe（版本与 features 统一在本 crate 声明）。
pub use eframe;
