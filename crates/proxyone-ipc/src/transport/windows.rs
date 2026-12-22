//! Windows 平台实现：命名管道（`\\.\pipe\...`）+ Overlapped I/O。
//!
//! 为什么必须 Overlapped：同步（非 overlapped）文件对象在同一时刻只允许一个
//! 同步 I/O 挂起——I/O 管理器用文件对象级锁串行化，而 `DuplicateHandle`
//! 出来的句柄共享同一文件对象。读线程阻塞在 `ReadFile` 时持有该锁，另一线程
//! 对复制句柄 `WriteFile` 就会等锁：客户端自己把自己锁死（实测复现）。
//! overlapped 句柄不走该锁，读写可真正并发；超时与取消用事件实现，顺带得到
//! 真正的写超时。
//!
//! 取消模型：同一连接（同一文件对象的所有复制句柄）共享一个「取消事件」。
//! 等待方用 `WaitForMultipleObjects([完成事件, 取消事件])`；被取消时对**自己的**
//! OVERLAPPED 调 `CancelIoEx(&ov)`（同线程、精确指针），再等 IRP 真正完成。
//! 不依赖跨线程 `CancelIoEx(NULL)`——对 overlapped 句柄它可能返回成功却不唤醒。

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE,
    ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, GetLastError, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, ResetEvent, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};

/// 控制管道基础名（实际管道名追加 `-<用户SID>`）。
pub const PIPE_BASE_NAME: &str = "proxyone";

/// 测试专用：覆盖控制管道名（不含 `\\.\pipe\` 前缀），作用等同 Linux 的
/// `XDG_RUNTIME_DIR`——让 Host/GUI 测试把默认端点指向假 daemon。
/// 管道仍受仅当前用户 SID 的 DACL 保护。
pub const PIPE_NAME_ENV: &str = "PROXYONE_PIPE_NAME";

/// 管道缓冲区（双向）。控制通道最大载荷是日志快照/大 JSON 行，
/// 4 MiB 足够覆盖现有协议并留余量。
const PIPE_BUFFER_BYTES: u32 = 4 * 1024 * 1024;
/// `ERROR_PIPE_BUSY` 时的重试预算：约 5 秒（100 × 50ms）。
const BUSY_WAIT_ATTEMPTS: usize = 100;
const BUSY_WAIT_MS: u32 = 50;
/// `WaitForSingleObject` 的「无限等待」。
const WAIT_FOREVER: u32 = u32::MAX;

type Handle = windows_sys::Win32::Foundation::HANDLE;

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// 控制管道完整路径：`\\.\pipe\proxyone-<用户SID>`，按用户隔离。
pub fn control_pipe_path() -> PathBuf {
    if let Some(name) = std::env::var_os(PIPE_NAME_ENV)
        && !name.is_empty()
    {
        return PathBuf::from(format!(r"\\.\pipe\{}", name.to_string_lossy()));
    }
    PathBuf::from(format!(
        r"\\.\pipe\{PIPE_BASE_NAME}-{}",
        proxyone_types::paths::user_sid()
    ))
}

/// GUI 激活管道完整路径（同一命名规则，独立命名空间）。
pub fn activation_pipe_path() -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\{PIPE_BASE_NAME}-gui-{}",
        proxyone_types::paths::user_sid()
    ))
}

fn open_client(path: &Path) -> std::io::Result<File> {
    let name = wide(path.as_os_str());
    let mut last: Option<io::Error> = None;
    for _ in 0..BUSY_WAIT_ATTEMPTS {
        match OpenOptions::new()
            .read(true)
            .write(true)
            // 必须是 overlapped 句柄：见模块文档。
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(e) => {
                // Win32 调用失败后立刻捕获错误码（任何中间调用都可能覆盖）。
                let code = e.raw_os_error().unwrap_or(0);
                if code == ERROR_PIPE_BUSY as i32 {
                    // 所有实例都忙：等下一个实例出现（最多 BUSY_WAIT_MS）。
                    unsafe {
                        WaitNamedPipeW(name.as_ptr(), BUSY_WAIT_MS);
                    }
                    last = Some(e);
                    continue;
                }
                return Err(map_open_error(e, code));
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from_raw_os_error(ERROR_PIPE_BUSY as i32)))
}

fn map_open_error(e: io::Error, code: i32) -> io::Error {
    let kind = if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_PATH_NOT_FOUND as i32 {
        io::ErrorKind::NotFound
    } else if code == ERROR_ACCESS_DENIED as i32 {
        io::ErrorKind::PermissionDenied
    } else {
        e.kind()
    };
    io::Error::new(kind, e.to_string())
}

/// 手动重置事件句柄。
struct Event(Handle);

unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// 创建手动重置、初始无信号的事件。
fn new_event() -> io::Result<Event> {
    let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(Event(h))
}

/// 连接级取消凭据：同一文件对象的所有复制句柄共享；触发后唤醒该连接上
/// 所有等待中的 I/O（读与写），由各等待方自行精确取消并退出。
pub struct Canceller {
    event: Arc<Event>,
    /// 复制句柄，用于尽力而为的 `CancelIoEx(NULL)`。
    handle: Handle,
}

unsafe impl Send for Canceller {}
unsafe impl Sync for Canceller {}

impl Clone for Canceller {
    fn clone(&self) -> Self {
        Self {
            event: Arc::clone(&self.event),
            handle: self.handle,
        }
    }
}

impl Drop for Canceller {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

impl Canceller {
    /// 触发取消（幂等）。
    pub fn cancel(&self) {
        unsafe {
            SetEvent(self.event.0);
            CancelIoEx(self.handle, std::ptr::null());
        }
    }
}

/// 阻塞式本地字节流（Windows：命名管道，overlapped 句柄 + 同步等待）。
pub struct LocalStream {
    file: File,
    /// 本流的 I/O 完成事件（同一流同一时刻只有一个 I/O 挂起：
    /// 读走 `&mut`，写在互斥锁内）。
    event: Event,
    /// 连接级共享取消事件。
    cancel: Arc<Event>,
    /// 服务端实例：`shutdown` 时额外 `DisconnectNamedPipe`。
    is_server: bool,
    read_timeout: Cell<Option<Duration>>,
    write_timeout: Cell<Option<Duration>>,
}

impl std::fmt::Debug for LocalStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalStream")
            .field("is_server", &self.is_server)
            .finish()
    }
}

impl LocalStream {
    fn new(file: File, cancel: Arc<Event>, is_server: bool) -> io::Result<Self> {
        Ok(Self {
            file,
            event: new_event()?,
            cancel,
            is_server,
            read_timeout: Cell::new(None),
            write_timeout: Cell::new(None),
        })
    }

    fn connect_inner(file: File) -> io::Result<Self> {
        Self::new(file, Arc::new(new_event()?), false)
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        Self::connect_inner(open_client(path)?)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let mut dup: Handle = std::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.file.as_raw_handle() as Handle,
                GetCurrentProcess(),
                &mut dup,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || dup.is_null() {
            return Err(io::Error::last_os_error());
        }
        let stream = Self::new(
            unsafe { File::from_raw_handle(dup as RawHandle) },
            Arc::clone(&self.cancel),
            self.is_server,
        );
        if let Ok(s) = &stream {
            s.read_timeout.set(self.read_timeout.get());
            s.write_timeout.set(self.write_timeout.get());
        }
        stream
    }

    /// 取消凭据：供其它线程（如 `Session` 的关闭路径）触发本连接的取消，
    /// 不需要拿到底层流的互斥锁。
    pub fn canceller(&self) -> io::Result<Canceller> {
        let mut dup: Handle = std::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.file.as_raw_handle() as Handle,
                GetCurrentProcess(),
                &mut dup,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || dup.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Canceller {
            event: Arc::clone(&self.cancel),
            handle: dup,
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.read_timeout.set(timeout);
        Ok(())
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.write_timeout.set(timeout);
        Ok(())
    }

    /// 触发连接级取消并（服务端实例）断开管道：读线程会以
    /// `ErrorKind::BrokenPipe` 返回并退出，写线程同样解除阻塞。
    pub fn shutdown(&self) -> io::Result<()> {
        unsafe {
            SetEvent(self.cancel.0);
            CancelIoEx(self.handle(), std::ptr::null());
            if self.is_server {
                DisconnectNamedPipe(self.handle());
            }
        }
        Ok(())
    }

    /// 服务端对端校验：命名管道创建时已用仅含当前用户 SID 的 DACL 限制访问，
    /// 其他用户无法打开实例；无需再校验。
    pub fn peer_is_same_user(&self) -> bool {
        true
    }

    fn handle(&self) -> Handle {
        self.file.as_raw_handle() as Handle
    }

    /// 发起一次 overlapped I/O 并同步等待完成、取消或（写）超时。
    /// `ptr` 对读是可写缓冲，对写是只读数据（内核按 `is_read` 解释）。
    fn transfer(&self, is_read: bool, ptr: *mut u8, len: usize) -> io::Result<usize> {
        let handle = self.handle();
        let event = self.event.0;
        let cancel = self.cancel.0;
        let len = len.min(u32::MAX as usize) as u32;
        let mut transferred = 0u32;
        // 事件在每次 I/O 开始前显式复位，避免复用上一次的信号。
        unsafe {
            ResetEvent(event);
            let mut ov = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            let ok = if is_read {
                ReadFile(handle, ptr, len, &mut transferred, &mut ov)
            } else {
                WriteFile(handle, ptr, len, &mut transferred, &mut ov)
            };
            if ok != 0 {
                return Ok(transferred as usize);
            }
            // 立刻捕获错误码（任何中间调用都可能覆盖 last-error）。
            let err = GetLastError();
            if err != ERROR_IO_PENDING {
                return Err(map_io_error(is_read, err));
            }
            let wait_ms = match (is_read, self.write_timeout.get()) {
                (false, Some(t)) => t.as_millis().clamp(1, WAIT_FOREVER as u128 - 1) as u32,
                _ => WAIT_FOREVER,
            };
            let handles = [event, cancel];
            let w = WaitForMultipleObjects(2, handles.as_ptr(), 0, wait_ms);
            if w == WAIT_OBJECT_0 {
                // I/O 完成。
                let mut got = 0u32;
                if GetOverlappedResult(handle, &ov, &mut got, 0) == 0 {
                    return Err(map_io_error(is_read, GetLastError()));
                }
                return Ok(got as usize);
            }
            // 取消或超时：精确取消本次操作，并等 IRP 真正完成
            // （OVERLAPPED 必须保持有效直到内核不再引用它）。
            CancelIoEx(handle, &ov);
            let _ = WaitForSingleObject(event, WAIT_FOREVER);
            let mut got = 0u32;
            let _ = GetOverlappedResult(handle, &ov, &mut got, 0);
            if w == WAIT_TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    if is_read {
                        "读取超时"
                    } else {
                        "写入超时"
                    },
                ));
            }
            if w == WAIT_OBJECT_0 + 1 {
                // 注意不能是 Interrupted：`read_until` 等会把 Interrupted 当作
                // 「请重试」，而取消事件保持触发，会变成热循环。
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "连接已被本端关闭",
                ));
            }
            Err(io::Error::last_os_error())
        }
    }
}

/// 读端对端断开按 EOF（与 std 对 `ERROR_BROKEN_PIPE` 的处理一致）；
/// 管道关闭/取消按 `BrokenPipe`（不可重试：见 `transfer` 中的说明）。
fn map_io_error(is_read: bool, err: u32) -> io::Error {
    if is_read
        && matches!(
            err,
            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_HANDLE_EOF
        )
    {
        return io::Error::new(io::ErrorKind::UnexpectedEof, "对端已关闭");
    }
    let kind = match err {
        ERROR_NO_DATA | ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED => {
            io::ErrorKind::BrokenPipe
        }
        _ => return io::Error::from_raw_os_error(err as i32),
    };
    io::Error::new(kind, io::Error::from_raw_os_error(err as i32))
}

impl Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.transfer(true, buf.as_mut_ptr(), buf.len()) {
            Ok(n) => Ok(n),
            // 对端关闭：按 std 惯例读返回 0（EOF），让上层读循环正常退出。
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
            Err(e) => Err(e),
        }
    }
}

impl Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(false, buf.as_ptr() as *mut u8, buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 仅授予当前用户 SID 的安全描述符（SDDL：`D:P(A;;GA;;;<sid>)`）。
struct PipeSecurity {
    desc: PSECURITY_DESCRIPTOR,
    attr: SECURITY_ATTRIBUTES,
}

// 创建后只读；跨线程共享是安全的。
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    fn for_current_user() -> Option<Self> {
        let sid = proxyone_types::paths::user_sid();
        if sid == "unknown" {
            return None;
        }
        let sddl = format!("D:P(A;;GA;;;{sid})");
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut desc: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut desc,
                std::ptr::null_mut(),
            ) == 0
                || desc.is_null()
            {
                return None;
            }
        }
        Some(Self {
            desc,
            attr: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: desc,
                bInheritHandle: 0,
            },
        })
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.desc as HLOCAL);
        }
    }
}

/// 可跨线程传递的原始句柄包装（监听端需要移动到 acceptor 线程）。
struct PipeHandle(Handle);

unsafe impl Send for PipeHandle {}
unsafe impl Sync for PipeHandle {}

/// 阻塞式本地监听端（Windows：命名管道服务端，overlapped 句柄）。
///
/// - `bind` 时用 `FILE_FLAG_FIRST_PIPE_INSTANCE` 创建第一个实例：同名管道已
///   存在时立即报错，防止抢注；
/// - `accept` 在拿到连接**之后**才补建下一个空闲实例（实例自
///   `CreateNamedPipe` 起就接受连接，先补建会让客户端连到新实例上，
///   本实例的 `ConnectNamedPipe` 永久阻塞）；
/// - 客户端断开后，服务端该实例的读返回 EOF，由上层按断连处理。
pub struct LocalListener {
    path: PathBuf,
    security: Option<PipeSecurity>,
    first: AtomicBool,
    /// 备用的未连接管道实例（`bind` 与每次 `accept` 后补建）。
    pending: Mutex<Option<PipeHandle>>,
}

impl std::fmt::Debug for LocalListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalListener")
            .field("path", &self.path)
            .field("has_pending", &self.pending.lock().map(|p| p.is_some()))
            .finish()
    }
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        if let Some(h) = self.pending.lock().unwrap().take() {
            unsafe {
                DisconnectNamedPipe(h.0);
                CloseHandle(h.0);
            }
        }
    }
}

impl LocalListener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let listener = Self {
            path: path.to_path_buf(),
            security: PipeSecurity::for_current_user(),
            first: AtomicBool::new(true),
            pending: Mutex::new(None),
        };
        let h = listener.create_instance()?;
        *listener.pending.lock().unwrap() = Some(h);
        Ok(listener)
    }

    fn create_instance(&self) -> io::Result<PipeHandle> {
        let first = self.first.swap(false, Ordering::SeqCst);
        let open_mode: FILE_FLAGS_AND_ATTRIBUTES = PIPE_ACCESS_DUPLEX
            | FILE_FLAG_OVERLAPPED
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        let sa = self
            .security
            .as_ref()
            .map(|s| &s.attr as *const SECURITY_ATTRIBUTES)
            .unwrap_or(std::ptr::null());
        let name = wide(self.path.as_os_str());
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                sa,
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(PipeHandle(handle))
    }

    /// 等待下一个客户端连接；返回已连接的流。
    pub fn accept(&self) -> io::Result<LocalStream> {
        let handle = match self.pending.lock().unwrap().take() {
            Some(h) => h.0,
            None => self.create_instance()?.0,
        };
        let event = new_event()?;
        if let Err(e) = wait_connect(handle, event.0) {
            unsafe {
                CloseHandle(handle);
            }
            return Err(e);
        }
        // 已拿到连接：立即补建下一个空闲实例，让并发客户端有实例可连；
        // 真正撞上 BUSY 的极短窗口由客户端 WaitNamedPipe 重试兜底。
        match self.create_instance() {
            Ok(next) => *self.pending.lock().unwrap() = Some(next),
            Err(e) => eprintln!("[WARN] proxyone-ipc: 预创建管道实例失败: {e}"),
        }
        let file = unsafe { File::from_raw_handle(handle as RawHandle) };
        Ok(LocalStream {
            file,
            event,
            cancel: Arc::new(new_event()?),
            is_server: true,
            read_timeout: Cell::new(None),
            write_timeout: Cell::new(None),
        })
    }
}

/// 对已创建的管道实例等待客户端连接（overlapped 发起 + 同步等待）。
fn wait_connect(handle: Handle, event: Handle) -> io::Result<()> {
    unsafe {
        ResetEvent(event);
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        if ConnectNamedPipe(handle, &mut ov) != 0 {
            return Ok(());
        }
        let err = GetLastError();
        // 客户端在 ConnectNamedPipe 之前已连上：视为成功。
        if err == ERROR_PIPE_CONNECTED {
            return Ok(());
        }
        if err != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        if WaitForSingleObject(event, WAIT_FOREVER) != WAIT_OBJECT_0 {
            CancelIoEx(handle, &ov);
            let _ = WaitForSingleObject(event, WAIT_FOREVER);
            return Err(io::Error::last_os_error());
        }
        let mut got = 0u32;
        if GetOverlappedResult(handle, &ov, &mut got, 0) == 0 {
            return Err(io::Error::from_raw_os_error(GetLastError() as i32));
        }
        Ok(())
    }
}
