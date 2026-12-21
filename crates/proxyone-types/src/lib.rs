//! ProxyOne 共享数据模型：配置结构、引擎可观测状态、目录约定与版本号。
//!
//! 只依赖 `serde` 与标准库，不含引擎、持久化或 GUI 运行时，
//! 供 `proxyone-protocol`、`proxyone-ipc` 等轻量 crate 直接引用。

pub mod config;
pub mod engine;
pub mod paths;
pub mod version;
