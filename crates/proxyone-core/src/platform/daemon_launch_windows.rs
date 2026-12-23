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

/// 以管理员身份启动 daemon（UAC runas）：TUN 数据面需要提升令牌。
///
/// 经 `ShellExecuteW("runas")` + `cmd /c start /min` 发起：控制台窗口最小化
/// （daemon 的日志输出可见，便于定位启用失败阶段）；单实例锁由 daemon 自身
/// 保证，调用方需先停止现有的非提权实例。
pub fn spawn_daemon_elevated(extra_args: &[&str]) -> io::Result<()> {
    let exe = current_exe();
    let params = format!(
        "/c start \"proxyone-daemon\" /min \"{}\" --daemon{}",
        exe.display(),
        if extra_args.is_empty() {
            String::new()
        } else {
            format!(" {}", extra_args.join(" "))
        }
    );
    shell_runas("cmd.exe", &params)
}

fn shell_runas(file: &str, params: &str) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;

    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let verb = wide("runas");
    let file_w = wide(file);
    let params_w = wide(params);
    // SW_MINIMIZE = 6
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file_w.as_ptr(),
            params_w.as_ptr(),
            std::ptr::null(),
            6,
        )
    };
    // >32 = 成功（SEELL 常规语义）
    if rc as isize > 32 {
        Ok(())
    } else {
        Err(io::Error::other(
            "UAC 提权被取消或失败（TUN 需要管理员运行后台服务）",
        ))
    }
}
