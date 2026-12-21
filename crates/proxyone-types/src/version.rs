//! 版本号的唯一来源。
//!
//! workspace 内各 crate 的 `version` 均继承自根 `Cargo.toml` 的 `[workspace.package]`，
//! 因此这里的 `CARGO_PKG_VERSION` 与最终二进制的版本恒等；
//! 根 crate 以编译期断言守住这一点（见根 `src/main.rs`）。

/// 当前程序版本（如 `0.2.0`），与 `Cargo.toml` 的 `version` 一致。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
