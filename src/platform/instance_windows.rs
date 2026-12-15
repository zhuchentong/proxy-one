//! 单实例锁（Windows）：命名互斥量 `Global\<name>`。
//!
//! 互斥量句柄随进程存活，崩溃由内核自动回收，无陈旧锁问题。

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::CreateMutexW;

/// 锁守卫：持有互斥量句柄即持有锁，drop 时关闭句柄。
pub struct InstanceGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

/// 尝试获取单实例锁；已被占用返回 `Err(())`。
pub fn acquire(name: &str) -> Result<InstanceGuard, ()> {
    let wide: Vec<u16> = format!("Global\\{name}\0").encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, wide.as_ptr()) };
    if handle.is_null() {
        return Err(());
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return Err(());
    }
    Ok(InstanceGuard { handle })
}
