//! 命令行输出。
//!
//! Windows 发布版是窗口子系统程序（`windows_subsystem = "windows"`），从终端启动时
//! 默认没有控制台、标准句柄无效。这里在标准句柄写不出来时附着到启动它的控制台，
//! 再用 `WriteConsoleW` 输出 UTF-16（不依赖代码页），中文不会变乱码。
//! 双击启动（没有父控制台）时无处可写，静默丢弃——命令行命令的成败以退出码为准。

use std::io::Write;

/// 往标准输出打印一行。
pub fn print_line(text: &str) {
    write_line(text, false);
}

/// 往标准错误打印一行。
pub fn print_error(text: &str) {
    write_line(text, true);
}

#[cfg(not(windows))]
fn write_line(text: &str, stderr: bool) {
    // 管道被提前关闭（例如接了 `head`）不算错误。
    if stderr {
        let _ = writeln!(std::io::stderr().lock(), "{text}");
    } else {
        let _ = writeln!(std::io::stdout().lock(), "{text}");
    }
}

#[cfg(windows)]
fn write_line(text: &str, stderr: bool) {
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, WriteConsoleW,
    };

    // 标准句柄可用（调试版、或输出被重定向到文件/管道）时直接写。
    let mut sink: Box<dyn Write> = if stderr {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::stdout())
    };
    if writeln!(sink, "{text}").is_ok() {
        return;
    }

    // 窗口子系统：附着到启动它的控制台，再往它的输出缓冲区写。
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let console = CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if console == INVALID_HANDLE_VALUE {
            return;
        }
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(b'\n' as u16);
        let mut written = 0u32;
        WriteConsoleW(
            console,
            units.as_ptr(),
            units.len() as u32,
            &mut written,
            std::ptr::null(),
        );
        CloseHandle(console);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_output_never_panics() {
        print_line("已导出配置：/tmp/config.toml");
        print_error("导入失败");
        print_line("");
    }
}
