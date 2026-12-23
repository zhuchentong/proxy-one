//! proxyone 后台核心：配置持久化、代理引擎、更新，以及后台/系统侧的平台能力。
//!
//! 不含界面（`proxyone-gui`）与 daemon 进程编排（`proxyone-daemon`）。数据类型与
//! 目录约定在 `proxyone-types`；本 crate 的 `config` / `engine` 模块 re-export 对应
//! 类型，调用方沿用 `config::Config`、`engine::Snapshot` 等路径。

pub mod config;
pub mod engine;
#[cfg(not(target_os = "linux"))]
mod headless;
pub mod platform;
pub mod split;
pub mod store;
pub mod update;
pub mod util;

// 最小 HTTPS 客户端：仅 update 与 CF 优选池在 crate 内使用。
mod httpc;

#[cfg(not(target_os = "linux"))]
pub use headless::run_headless;

// daemon 与 GUI 客户端共享的配置变更描述（定义在 `config`）。
pub use config::{IncidentalChange, ReloadInfo};
