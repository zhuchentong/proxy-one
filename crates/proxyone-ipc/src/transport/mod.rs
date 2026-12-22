//! 平台本地流（transport）抽象：在 Unix 与 Windows 上提供同形接口的阻塞式
//! 本地字节流，供 `Session` / `DirectClient` / daemon 接受循环 / nmh 复用。
//!
//! - Unix：`UnixStream` / `UnixListener` 的薄包装；
//! - Windows：命名管道（`\\.\pipe\...`），overlapped 句柄 + 同步等待
//!   （细节与设计理由见 `windows` 模块文档）：
//!   - 服务端 `CreateNamedPipeW` 字节模式 + `PIPE_REJECT_REMOTE_CLIENTS`；
//!     首个实例加 `FILE_FLAG_FIRST_PIPE_INSTANCE` 防止同名管道被抢注；
//!     DACL 仅授予当前进程 token 的用户 SID（SDDL），拒绝其他本地用户访问；
//!   - 每个监听端常备一个空闲实例：`accept` 取到连接后立即补建下一个，
//!     把并发客户端撞上 `ERROR_PIPE_BUSY` 的窗口压到最小；
//!   - 客户端 `OpenOptions` 直开；`ERROR_PIPE_BUSY` 时经 `WaitNamedPipeW`
//!     短暂等待后重试；
//!   - 读写各自可设超时；连接级「取消事件」可从任意线程解除阻塞中的
//!     I/O（`shutdown` / [`Canceller`]）。
//!
//! 错误映射：打开不存在的管道 → `ErrorKind::NotFound`（上层映射为
//! `ConnectError::DaemonNotRunning`）；无权访问 → `ErrorKind::PermissionDenied`
//! （上层映射为 `ConnectError::Unauthorized`）。

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{Canceller, LocalListener, LocalStream};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Canceller, LocalListener, LocalStream, activation_pipe_path, control_pipe_path};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
