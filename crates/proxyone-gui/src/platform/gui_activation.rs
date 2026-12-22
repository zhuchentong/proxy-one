//! 桌面 GUI 单实例激活通道：独立于 daemon 控制通道的本地点对点通道。
//!
//! - 已有 GUI 持有 `proxyone-gui` 锁并监听该通道；
//! - 第二实例获取锁失败后连接发送 `Show\n` 即退出；
//! - Linux：`$XDG_RUNTIME_DIR/proxyone-gui.sock`，权限 `0600`，
//!   服务端用 `SO_PEERCRED` 校验对端 UID 与当前用户一致；
//! - Windows：命名管道 `\\.\pipe\proxyone-gui-<用户SID>`，DACL 仅当前用户。
//!
//! 传输层复用 `proxyone_ipc::transport`，两端接口同形。

use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use proxyone_ipc::transport::{LocalListener, LocalStream};

/// 激活通道路径。
#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(rt).join("proxyone-gui.sock");
    }
    proxyone_types::paths::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("proxyone-gui.sock")
}

/// 激活通道路径（Windows：按用户 SID 隔离的命名管道）。
#[cfg(windows)]
pub fn socket_path() -> PathBuf {
    proxyone_ipc::transport::activation_pipe_path()
}

/// 绑定激活通道（调用方已持有 GUI 单实例锁）：清理陈旧 socket、权限 `0600`。
#[cfg(unix)]
pub fn bind() -> std::io::Result<LocalListener> {
    let path = socket_path();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = LocalListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// 绑定激活通道（Windows：命名管道，首个实例独占）。
#[cfg(windows)]
pub fn bind() -> std::io::Result<LocalListener> {
    LocalListener::bind(&socket_path())
}

/// 在后台线程接受激活请求并调用 `notify`（由 App 调用 `show_window`）。
pub fn serve(listener: LocalListener, notify: impl Fn() + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("proxyone-gui-activation".into())
        .spawn(move || {
            loop {
                let stream = match listener.accept() {
                    Ok(s) => s,
                    Err(_) => break,
                };
                if !stream.peer_is_same_user() {
                    continue;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if matches!(reader.read_line(&mut line), Ok(n) if n > 0) && line.trim() == "Show" {
                    notify();
                }
            }
        });
}

/// 退出前尽力清理激活 socket（下次启动也会清理陈旧文件）。
#[cfg(unix)]
pub fn cleanup_socket() {
    let _ = std::fs::remove_file(socket_path());
}

/// Windows：命名管道随进程退出自动消失，无需清理。
#[cfg(windows)]
pub fn cleanup_socket() {}

/// 第二实例通知已有 GUI 显示主窗口；短暂重试覆盖新实例刚绑定通道的窗口。
pub fn notify_existing() -> bool {
    let path = socket_path();
    let deadline = Instant::now() + Duration::from_millis(800);
    loop {
        match LocalStream::connect(&path) {
            Ok(mut stream) => {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let ok = stream.write_all(b"Show\n").is_ok() && stream.flush().is_ok();
                return ok;
            }
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return false,
        }
    }
}
