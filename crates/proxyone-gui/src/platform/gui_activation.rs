//! 桌面 GUI 单实例激活通道：独立于 daemon 的 `%t/proxyone-gui.sock`。
//!
//! - 已有 GUI 持有 `proxyone-gui` 锁并监听该 socket；
//! - 第二实例获取锁失败后连接发送 `Show\n` 即退出；
//! - socket 权限 `0600`，服务端用 `SO_PEERCRED` 校验对端 UID 与当前用户一致。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// GUI 激活 socket 路径：`$XDG_RUNTIME_DIR/proxyone-gui.sock`；
/// 无 `XDG_RUNTIME_DIR` 时回退数据目录下同名文件，避免落在 daemon 的
/// `RuntimeDirectory=proxyone` 内被 systemd 停止时清理。
pub fn socket_path() -> PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(rt).join("proxyone-gui.sock");
    }
    proxyone_types::paths::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("proxyone-gui.sock")
}

fn peer_uid_allowed(stream: &UnixStream) -> bool {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::geteuid() }
}

/// 绑定激活 socket（调用方已持有 GUI 单实例锁）：清理陈旧 socket、权限 `0600`。
pub fn bind() -> std::io::Result<UnixListener> {
    let path = socket_path();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// 在后台线程接受激活请求并调用 `notify`（由 App 调用 `show_window`）。
pub fn serve(listener: UnixListener, notify: impl Fn() + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("proxyone-gui-activation".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                if !peer_uid_allowed(&stream) {
                    continue;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if matches!(reader.read_line(&mut line), Ok(n) if n > 0) && line.trim() == "Show" {
                    notify();
                }
            }
        });
}

/// 退出前尽力清理激活 socket（下次启动也会清理陈旧文件）。
pub fn cleanup_socket() {
    let _ = std::fs::remove_file(socket_path());
}

/// 第二实例通知已有 GUI 显示主窗口；短暂重试覆盖新实例刚绑定 socket 的窗口。
pub fn notify_existing() -> bool {
    let path = socket_path();
    let deadline = Instant::now() + Duration::from_millis(800);
    loop {
        match UnixStream::connect(&path) {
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
