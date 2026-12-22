//! 拉起后台 daemon：Linux 由 systemd 用户服务托管。

use std::io;

/// 请求 systemd 启动 `proxyone.service`（异步，不等待就绪）。
/// `extra_args` 在 Linux 下忽略（systemd 单元固定命令行）。
pub fn spawn_daemon(_extra_args: &[&str]) -> io::Result<()> {
    std::process::Command::new("systemctl")
        .args(["--user", "start", "proxyone.service"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// 服务管理说明（用于提示文案）。
pub const SERVICE_HINT: &str = "systemctl --user start proxyone.service";
