//! 持久订阅会话：一条连接上完成握手、初始快照与订阅，并按 `id` 配对请求响应。
//!
//! 兼容性规则（读循环）：
//! 1. 能解析为 [`ServerMessage`] 且带 `id`：配对给对应请求；
//! 2. 能解析为 [`ServerMessage`] 且不带 `id`：作为 [`Incoming::Message`] 入队；
//! 3. 合法 JSON 但不是本版本认识的 `ServerMessage`：带 `id` 的归对应请求
//!    （[`RequestError::Unrecognized`]），否则作为 [`Incoming::Unknown`] 入队；
//! 4. 非法 JSON：写 stderr 后跳过，**不断开连接**。
//!
//! 只有 EOF / 写失败才关闭事件通道并让挂起请求立即失败。

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxyone_protocol::{
    ClientMessage, ErrorCode, PROTO_VERSION, ProtocolError, ServerMessage, StateResponse,
};
use proxyone_types::engine::LogEntry;
use proxyone_types::version::CURRENT_VERSION;

use crate::control_socket_path;
use crate::transport::{Canceller, LocalStream};

/// 单请求默认等待超时（与 `DirectClient` 的读超时一致）。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// 读循环交给上层的东西。
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Incoming {
    /// 认识的 daemon 订阅事件（不带 `id`）。
    Message(ServerMessage),
    /// 合法 JSON、但本版本不认识的 daemon 消息（不带 `id`，原样保留）。
    Unknown(serde_json::Value),
}

/// 建立会话失败的分类。
#[derive(Debug)]
pub enum ConnectError {
    /// socket 文件不存在或拒绝连接。
    DaemonNotRunning,
    /// daemon 与本客户端的协议版本不一致。
    VersionMismatch { daemon: u32, client: u32 },
    /// 无权连接，或握手前连接被拒绝/关闭（例如不同 UID）。
    Unauthorized(String),
    /// 连接或握手 I/O 失败。
    Io(String),
    /// 握手响应不符合预期。
    Protocol(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::DaemonNotRunning => write!(f, "后台服务未运行"),
            ConnectError::VersionMismatch { daemon, client } => {
                write!(f, "协议版本不兼容（后台 v{daemon}，客户端 v{client}）")
            }
            ConnectError::Unauthorized(m) => write!(f, "无权连接后台服务: {m}"),
            ConnectError::Io(m) => write!(f, "连接后台服务失败: {m}"),
            ConnectError::Protocol(m) => write!(f, "后台服务握手异常: {m}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// 请求失败的分类。
#[derive(Debug)]
pub enum RequestError {
    /// 连接已关闭。
    DaemonClosed,
    /// 等待响应超时（连接仍可用）。
    Timeout,
    /// 写失败等 I/O 错误。
    Io(String),
    /// 配对到的响应是合法 JSON，但本版本不认识。
    Unrecognized(serde_json::Value),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestError::DaemonClosed => write!(f, "后台服务连接已关闭"),
            RequestError::Timeout => write!(f, "等待后台服务响应超时"),
            RequestError::Io(m) => write!(f, "与后台服务通信失败: {m}"),
            RequestError::Unrecognized(v) => write!(f, "无法识别的后台响应: {v}"),
        }
    }
}

impl std::error::Error for RequestError {}

/// 事件接收端包装：内部用互斥锁包住标准库 `Receiver`，使其可共享（`Sync`）。
///
/// standard `mpsc::Receiver` 不是 `Sync`；这里牺牲「多个线程同时 recv」——
/// 事件接收通常只有一个消费线程，其他线程仍可安全持有 `&Session` 并发发请求。
pub struct EventReceiver {
    rx: Mutex<mpsc::Receiver<Incoming>>,
}

impl EventReceiver {
    pub fn recv(&self) -> Result<Incoming, mpsc::RecvError> {
        self.rx.lock().unwrap().recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Incoming, RecvTimeoutError> {
        self.rx.lock().unwrap().recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<Incoming, TryRecvError> {
        self.rx.lock().unwrap().try_recv()
    }
}

#[allow(clippy::large_enum_variant)]
enum PendingReply {
    Message(ServerMessage),
    Unrecognized(serde_json::Value),
}

struct Shared {
    writer: Mutex<LocalStream>,
    /// 连接级取消凭据。`close` 时先触发它——既解除读线程的阻塞读，也解除
    /// 可能卡在写里的线程（它持有 writer 锁，不先取消就拿不到锁）。
    canceller: Canceller,
    pending: Mutex<HashMap<u64, mpsc::Sender<PendingReply>>>,
    closed: AtomicBool,
    events_tx: Mutex<Option<mpsc::Sender<Incoming>>>,
}

impl Shared {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.canceller.cancel();
        if let Ok(writer) = self.writer.lock() {
            let _ = writer.shutdown();
        }
        self.pending.lock().unwrap().clear();
        *self.events_tx.lock().unwrap() = None;
    }

    fn deliver(&self, id: u64, reply: PendingReply) {
        let tx = self.pending.lock().unwrap().remove(&id);
        if let Some(tx) = tx {
            let _ = tx.send(reply);
        }
    }

    fn emit(&self, incoming: Incoming) {
        let guard = self.events_tx.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(incoming);
        }
    }
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let Some(start) = bytes.iter().position(|b| !b.is_ascii_whitespace()) else {
        return &[];
    };
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

fn reader_loop(stream: LocalStream, shared: Arc<Shared>) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let line = trim_ascii(&buf);
                if line.is_empty() {
                    continue;
                }
                let value: serde_json::Value = match serde_json::from_slice(line) {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("[WARN] proxyone-ipc: 忽略无法解析的后台消息行");
                        continue;
                    }
                };
                let id = value.get("id").and_then(|v| v.as_u64());
                let msg: Option<ServerMessage> = serde_json::from_value(value.clone()).ok();
                match (msg, id) {
                    (Some(msg), Some(id)) => shared.deliver(id, PendingReply::Message(msg)),
                    (Some(msg), None) => shared.emit(Incoming::Message(msg)),
                    (None, Some(id)) => shared.deliver(id, PendingReply::Unrecognized(value)),
                    (None, None) => shared.emit(Incoming::Unknown(value)),
                }
            }
            Err(e) => {
                eprintln!("[WARN] proxyone-ipc: 读取后台消息失败: {e}");
                break;
            }
        }
    }
    shared.close();
}

struct Conn {
    shared: Arc<Shared>,
    next_id: AtomicU64,
    request_timeout: Duration,
}

impl Conn {
    fn close(&self) {
        self.shared.close();
    }

    fn request(
        &self,
        make: impl FnOnce(u64) -> ClientMessage,
    ) -> Result<ServerMessage, RequestError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self.shared.pending.lock().unwrap();
            if self.shared.closed.load(Ordering::SeqCst) {
                return Err(RequestError::DaemonClosed);
            }
            pending.insert(id, tx);
        }
        let msg = make(id);
        let mut line = match serde_json::to_string(&msg) {
            Ok(s) => s,
            Err(e) => {
                self.shared.pending.lock().unwrap().remove(&id);
                return Err(RequestError::Io(format!("序列化请求失败: {e}")));
            }
        };
        line.push('\n');
        let write_res = {
            let mut writer = self.shared.writer.lock().unwrap();
            writer
                .write_all(line.as_bytes())
                .and_then(|_| writer.flush())
        };
        if let Err(e) = write_res {
            self.shared.close();
            return Err(RequestError::Io(format!("发送请求失败: {e}")));
        }
        match rx.recv_timeout(self.request_timeout) {
            Ok(PendingReply::Message(msg)) => Ok(msg),
            Ok(PendingReply::Unrecognized(v)) => Err(RequestError::Unrecognized(v)),
            Err(RecvTimeoutError::Timeout) => {
                self.shared.pending.lock().unwrap().remove(&id);
                Err(RequestError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(RequestError::DaemonClosed),
        }
    }
}

/// 订阅会话：握手后保持一条 daemon 连接，支持并发请求与事件接收。
pub struct Session {
    conn: Conn,
    events: EventReceiver,
    initial_state: StateResponse,
    initial_logs: Vec<LogEntry>,
    initial_logs_epoch: u64,
    daemon_capabilities: Vec<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.conn.close();
    }
}

impl Session {
    /// 连接默认 socket 路径（`control_socket_path()`），完成
    /// `Hello → GetState → GetLogs → Subscribe`（不请求时间线）。
    pub fn connect(role: &str) -> Result<Session, ConnectError> {
        Self::connect_at(&control_socket_path(), role)
    }

    /// 连接指定 socket 路径（测试/嵌入用，不读环境变量）。
    pub fn connect_at(socket_path: &Path, role: &str) -> Result<Session, ConnectError> {
        Self::connect_at_with_timeout(socket_path, role, DEFAULT_REQUEST_TIMEOUT)
    }

    fn connect_at_with_timeout(
        socket_path: &Path,
        role: &str,
        request_timeout: Duration,
    ) -> Result<Session, ConnectError> {
        let stream = match LocalStream::connect(socket_path) {
            Ok(s) => s,
            Err(e) => {
                return Err(match e.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                        ConnectError::DaemonNotRunning
                    }
                    io::ErrorKind::PermissionDenied => {
                        ConnectError::Unauthorized(format!("无权连接后台服务: {e}"))
                    }
                    _ => ConnectError::Io(e.to_string()),
                });
            }
        };
        if let Err(e) = stream.set_write_timeout(Some(WRITE_TIMEOUT)) {
            return Err(ConnectError::Io(format!("设置写超时失败: {e}")));
        }
        let read_stream = stream
            .try_clone()
            .map_err(|e| ConnectError::Io(format!("复制连接失败: {e}")))?;
        let canceller = read_stream
            .canceller()
            .map_err(|e| ConnectError::Io(format!("创建取消凭据失败: {e}")))?;
        let (events_tx, events_rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            writer: Mutex::new(stream),
            canceller,
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            events_tx: Mutex::new(Some(events_tx)),
        });
        let reader_shared = shared.clone();
        std::thread::Builder::new()
            .name("proxyone-ipc-session".into())
            .spawn(move || reader_loop(read_stream, reader_shared))
            .map_err(|e| ConnectError::Io(format!("启动读线程失败: {e}")))?;

        let conn = Conn {
            shared,
            next_id: AtomicU64::new(1),
            request_timeout,
        };

        let resp = match conn.request(|id| ClientMessage::Hello {
            id,
            proto_version: PROTO_VERSION,
            client_version: CURRENT_VERSION.into(),
            role: role.into(),
        }) {
            Ok(r) => r,
            Err(e) => {
                conn.close();
                return Err(handshake_request_error(e));
            }
        };
        let (daemon_proto, daemon_capabilities) = match resp {
            ServerMessage::Hello {
                proto_version,
                capabilities,
                ..
            } => (proto_version, capabilities),
            ServerMessage::Error { error, .. } => {
                conn.close();
                return Err(protocol_connect_error(error, None));
            }
            _ => {
                conn.close();
                return Err(ConnectError::Protocol("握手响应不是 hello".into()));
            }
        };
        if daemon_proto != PROTO_VERSION {
            conn.close();
            return Err(ConnectError::VersionMismatch {
                daemon: daemon_proto,
                client: PROTO_VERSION,
            });
        }

        let resp = match conn.request(|id| ClientMessage::GetState { id }) {
            Ok(r) => r,
            Err(e) => {
                conn.close();
                return Err(handshake_request_error(e));
            }
        };
        let initial_state = match resp {
            ServerMessage::State { state, .. } => state,
            ServerMessage::Error { error, .. } => {
                conn.close();
                return Err(protocol_connect_error(error, Some(daemon_proto)));
            }
            _ => {
                conn.close();
                return Err(ConnectError::Protocol("get_state 响应异常".into()));
            }
        };

        let resp = match conn.request(|id| ClientMessage::GetLogs { id }) {
            Ok(r) => r,
            Err(e) => {
                conn.close();
                return Err(handshake_request_error(e));
            }
        };
        let (initial_logs_epoch, initial_logs) = match resp {
            ServerMessage::Logs { epoch, entries, .. } => (epoch, entries),
            ServerMessage::Error { error, .. } => {
                conn.close();
                return Err(protocol_connect_error(error, Some(daemon_proto)));
            }
            _ => {
                conn.close();
                return Err(ConnectError::Protocol("get_logs 响应异常".into()));
            }
        };

        let resp = match conn.request(|id| ClientMessage::Subscribe { id }) {
            Ok(r) => r,
            Err(e) => {
                conn.close();
                return Err(handshake_request_error(e));
            }
        };
        match resp {
            ServerMessage::Subscribed { .. } => {}
            ServerMessage::Error { error, .. } => {
                conn.close();
                return Err(protocol_connect_error(error, Some(daemon_proto)));
            }
            _ => {
                conn.close();
                return Err(ConnectError::Protocol("subscribe 响应异常".into()));
            }
        }

        Ok(Session {
            conn,
            events: EventReceiver {
                rx: Mutex::new(events_rx),
            },
            initial_state,
            initial_logs,
            initial_logs_epoch,
            daemon_capabilities,
        })
    }

    /// 主动关闭连接（幂等）；事件通道随之关闭。
    pub fn close(&self) {
        self.conn.close();
    }

    /// 后台在握手响应里声明支持的可选能力。
    pub fn daemon_capabilities(&self) -> &[String] {
        &self.daemon_capabilities
    }

    /// 握手时拿到的完整状态。
    pub fn initial_state(&self) -> &StateResponse {
        &self.initial_state
    }

    /// 握手时拿到的日志快照。
    pub fn initial_logs(&self) -> &[LogEntry] {
        &self.initial_logs
    }

    /// 与 `initial_logs` 对应的日志 epoch。
    pub fn initial_logs_epoch(&self) -> u64 {
        self.initial_logs_epoch
    }

    /// 订阅事件接收端；连接断开时通道关闭。
    pub fn events(&self) -> &EventReceiver {
        &self.events
    }

    /// 发一条请求并等待同一连接上 `id` 匹配的响应。
    pub fn request(
        &self,
        make: impl FnOnce(u64) -> ClientMessage,
    ) -> Result<ServerMessage, RequestError> {
        self.conn.request(make)
    }
}

fn handshake_request_error(err: RequestError) -> ConnectError {
    match err {
        RequestError::DaemonClosed => {
            ConnectError::Unauthorized("握手前连接被后台服务关闭（可能属于其他用户）".into())
        }
        RequestError::Timeout => ConnectError::Io("握手超时".into()),
        RequestError::Io(m) => ConnectError::Unauthorized(format!("握手前连接被后台服务拒绝: {m}")),
        RequestError::Unrecognized(v) => ConnectError::Protocol(format!("无法识别的握手响应: {v}")),
    }
}

fn protocol_connect_error(error: ProtocolError, daemon_proto: Option<u32>) -> ConnectError {
    match error.code {
        ErrorCode::Unauthorized => ConnectError::Unauthorized(error.message),
        ErrorCode::VersionMismatch => ConnectError::VersionMismatch {
            daemon: daemon_proto.unwrap_or(PROTO_VERSION),
            client: PROTO_VERSION,
        },
        _ => ConnectError::Protocol(error.message),
    }
}

// 仅为统一接口导出（Host 侧按变体处理响应时使用）。

#[cfg(test)]
#[path = "session/tests.rs"]
mod tests;
