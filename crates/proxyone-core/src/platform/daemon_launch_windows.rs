//! 拉起后台 daemon：Windows 以当前可执行文件 `--daemon` 作为无窗口后台进程运行。
//!
//! 每用户一个实例，由 daemon 自身的单实例锁保证；这里只负责发起，
//! 就绪与否由调用方通过控制管道探测。

use std::io;
use std::path::PathBuf;

/// `CREATE_NO_WINDOW`：子进程不创建控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 当前可执行文件路径（取不到时回退 `proxyone.exe`）。
fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("proxyone.exe"))
}

/// 后台 daemon 的启动命令行（供日志/提示展示）。
pub fn daemon_command_line() -> String {
    format!("{} --daemon", current_exe().display())
}

/// 启动 `proxyone.exe --daemon [extra_args...]`（无窗口、不继承标准句柄、不等待）。
/// 例如更新交接时传 `["--updated"]`，让 daemon 耐心等待旧进程释放锁。
pub fn spawn_daemon(extra_args: &[&str]) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(current_exe())
        .arg("--daemon")
        .args(extra_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
}

/// 服务管理说明（用于提示文案）。
pub const SERVICE_HINT: &str = "proxyone.exe --daemon";
