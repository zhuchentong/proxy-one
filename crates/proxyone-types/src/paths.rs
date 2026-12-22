//! 平台目录约定：用户数据/配置目录与 XDG 基目录解析。
//!
//! 此前该逻辑在 config.rs、sysproxy_linux.rs、autostart_linux.rs 三处各写一份，
//! 现统一收敛到这里，语义不变。
//!
//! 后台/GUI 侧沿用 `platform::dirs::…` 路径（`proxyone_core::platform` 对本模块的
//! re-export）；不依赖 core 的 crate 直接用 `proxyone_types::paths`。

use std::path::PathBuf;

/// Windows：当前进程 token 的用户 SID 字符串（如 `S-1-5-21-...`）。
///
/// 用于把机器级命名对象（命名管道、互斥量）按用户隔离：
/// `\\.\pipe\proxyone-<SID>`、`Global\proxyone-<SID>`。
/// 查询失败返回 `"unknown"`（调用方应回退到系统默认安全描述符）。
#[cfg(windows)]
pub fn user_sid() -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const UNKNOWN: &str = "unknown";
    unsafe {
        let mut token: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return UNKNOWN.into();
        }
        // usize 数组保证 ≥8 字节对齐：TOKEN_USER 首字段是指针。
        let mut buf = [0usize; 128];
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut returned,
        );
        CloseHandle(token);
        if ok == 0 {
            return UNKNOWN.into();
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut str_sid: windows_sys::core::PWSTR = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut str_sid) == 0 || str_sid.is_null() {
            return UNKNOWN.into();
        }
        let mut len = 0usize;
        while *str_sid.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(str_sid, len));
        LocalFree(str_sid as HLOCAL);
        s
    }
}

/// 用户级数据目录（日志与状态文件）。
/// Windows: `%LOCALAPPDATA%\proxyone`；Linux: `$XDG_DATA_HOME/proxyone`（默认 `~/.local/share`）。
/// exe 位于 Program Files 等只读目录时，这是配置与日志的唯一可写落点。
pub fn data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .map(|d| d.join("proxyone"))
    }
    #[cfg(not(windows))]
    {
        xdg_base("XDG_DATA_HOME", ".local/share").map(|d| d.join("proxyone"))
    }
}

/// 用户配置目录（仅 Linux 独立存在）：`$XDG_CONFIG_HOME/proxyone`（默认 `~/.config`）。
/// Windows 的配置目录即 [`data_dir`]（`%LOCALAPPDATA%\proxyone`），调用方直接用它。
#[cfg(not(windows))]
pub fn config_dir() -> Option<PathBuf> {
    xdg_base("XDG_CONFIG_HOME", ".config").map(|d| d.join("proxyone"))
}

/// Linux XDG 配置基目录（`$XDG_CONFIG_HOME`，默认 `~/.config`），
/// 供 environment.d、autostart 等按规范挂在本目录下的子目录拼接。
#[cfg(not(windows))]
pub fn xdg_config_home() -> Option<PathBuf> {
    xdg_base("XDG_CONFIG_HOME", ".config")
}

/// XDG 基目录解析：环境变量优先，回退 `$HOME/<suffix>`；空值一律视为未设置。
#[cfg(not(windows))]
fn xdg_base(var: &str, default_suffix: &str) -> Option<PathBuf> {
    std::env::var(var)
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(default_suffix))
        })
}
