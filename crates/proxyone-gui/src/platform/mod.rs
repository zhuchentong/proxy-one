//! 界面侧平台能力：托盘、窗口显隐与 Sway 激活通道。
//!
//! 后台/系统侧能力（系统代理、开机启动、单实例、TUN）见 `proxyone_core::platform`。
//!
//! 托盘（tray.rs）是单文件形态：tray-icon 各平台 API 统一，无需按平台拆分
//! （详见该文件头说明）。

#[cfg(any(target_os = "linux", windows))]
pub mod gui_activation;
pub mod tray;
pub mod window_control;
