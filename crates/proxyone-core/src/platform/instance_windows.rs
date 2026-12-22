//! 单实例锁（Windows）：命名互斥量。
//!
//! 互斥量句柄随进程存活，崩溃由内核自动回收，无陈旧锁问题。
//!
//! - [`acquire`]：`Global\<name>-<用户SID>`，按用户隔离（与命名管道的命名规则
//!   一致：每用户一个 daemon / GUI）；
//! - [`acquire_legacy_global`]：`Global\<name>`，即 v0.3 及之前版本使用的机器级
//!   锁。新版 daemon 启动时同时获取它：既避免与仍在运行的旧版本形成双引擎，
//!   也阻止旧版本在本版本运行期间启动。

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

/// 锁守卫：持有互斥量句柄即持有锁，drop 时关闭句柄。
pub struct InstanceGuard {
    handle: HANDLE,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

fn create_mutex(name: &str) -> Option<InstanceGuard> {
    let wide: Vec<u16> = format!("{name}\0").encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, wide.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(InstanceGuard { handle })
}

/// 尝试获取按用户隔离的单实例锁；已被占用（或互斥量创建失败）返回 `None`。
pub fn acquire(name: &str) -> Option<InstanceGuard> {
    create_mutex(&format!(
        "Global\\{name}-{}",
        proxyone_types::paths::user_sid()
    ))
}

/// 尝试获取旧版（v0.3 及之前）机器级单实例锁 `Global\<name>`。
pub fn acquire_legacy_global(name: &str) -> Option<InstanceGuard> {
    create_mutex(&format!("Global\\{name}"))
}
