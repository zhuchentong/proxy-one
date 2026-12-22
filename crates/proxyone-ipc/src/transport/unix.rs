//! Unix 平台实现：`UnixStream` / `UnixListener` 的薄包装。

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener as StdListener, UnixStream as StdStream};
use std::path::Path;
use std::time::Duration;

/// 阻塞式本地字节流（Unix：`UnixStream` 包装）。
#[derive(Debug)]
pub struct LocalStream(pub(super) StdStream);

impl LocalStream {
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        StdStream::connect(path).map(Self)
    }

    pub fn try_clone(&self) -> std::io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.0.set_write_timeout(timeout)
    }

    /// 双向关闭连接。
    pub fn shutdown(&self) -> std::io::Result<()> {
        self.0.shutdown(Shutdown::Both)
    }

    /// 服务端对端校验：对端有效 UID 与本进程相同（`SO_PEERCRED`）。
    pub fn peer_is_same_user(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let ret = unsafe {
            libc::getsockopt(
                self.0.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if ret != 0 {
            return false;
        }
        let my_uid = unsafe { libc::geteuid() };
        cred.uid == my_uid
    }

    /// 取消凭据：`cancel()` 对同一 socket 调 `shutdown(Both)`，解除任意
    /// 复制句柄上阻塞的读写（与 Windows 实现同形）。
    pub fn canceller(&self) -> std::io::Result<Canceller> {
        Ok(Canceller {
            stream: self.try_clone()?,
        })
    }
}

/// 连接级取消凭据（Unix：持有 socket 复制句柄，`cancel` 即 `shutdown`）。
pub struct Canceller {
    stream: LocalStream,
}

impl Canceller {
    /// 触发取消（幂等）。
    pub fn cancel(&self) {
        let _ = self.stream.shutdown();
    }
}

impl Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// 阻塞式本地监听端（Unix：`UnixListener` 包装）。
///
/// 调用方负责 socket 文件的目录权限与清理（现有 daemon 的约定）。
#[derive(Debug)]
pub struct LocalListener(pub(super) StdListener);

impl LocalListener {
    pub fn bind(path: &Path) -> std::io::Result<Self> {
        StdListener::bind(path).map(Self)
    }

    pub fn accept(&self) -> std::io::Result<LocalStream> {
        self.0.accept().map(|(stream, _)| LocalStream(stream))
    }
}
