//! 单实例锁（Linux）：`data_dir/<name>.lock` + `flock` 排他锁。
//!
//! flock 随进程存活，崩溃由内核自动释放，无陈旧锁问题；锁文件内容
//! 仅作排查用途（记录持有者 PID）。

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;

/// 锁守卫：持有文件描述符即持有锁，drop / 进程退出自动释放。
pub struct InstanceGuard {
    _file: File,
}

/// 尝试获取单实例锁；已被占用返回 `Err(())`。
pub fn acquire(name: &str) -> Result<InstanceGuard, ()> {
    let dir = crate::platform::dirs::data_dir().ok_or(())?;
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|_| ())?;
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        return Err(());
    }
    // 持锁后写入 PID（best-effort，仅排查用）
    let _ = file.set_len(0);
    use std::io::Write;
    let _ = writeln!((&file) as &File, "{}", std::process::id());
    Ok(InstanceGuard { _file: file })
}
