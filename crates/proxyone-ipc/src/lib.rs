//! 本地 IPC 的客户端侧底座：daemon 控制通道的路径约定与一次性直连客户端。
//!
//! - [`control_socket_path`]：Unix 为 `$XDG_RUNTIME_DIR/proxyone/control.sock`
//!   （没有运行时目录时回退数据目录）；Windows 为
//!   `\\.\pipe\proxyone-<用户SID>`（按用户隔离）。daemon 监听与 GUI 连接
//!   必须使用同一约定；
//! - [`DirectClient`]：每次建立一条短连接，完成握手后执行一两个请求即断开，
//!   供托盘等不依赖 GUI 事件循环的调用方使用。
//!
//! 长连接、事件订阅与断线重连属于应用层（`proxyone-client` 的 `RemoteBackend`）；
//! 服务端验收（Unix SO_PEERCRED 同用户校验 / Windows 管道 DACL）留在各自监听方。
//! 本 crate 只依赖 wire 协议（`proxyone-protocol`）与数据类型（`proxyone-types`）。

use std::path::PathBuf;

#[cfg(any(unix, windows))]
pub mod transport;

#[cfg(any(unix, windows))]
mod session;
#[cfg(any(unix, windows))]
pub use session::{
    ConnectError, DEFAULT_REQUEST_TIMEOUT, EventReceiver, Incoming, RequestError, Session,
};

#[cfg(any(unix, windows))]
use crate::transport::LocalStream;
#[cfg(any(unix, windows))]
use std::io::{BufRead, BufReader, Write};
#[cfg(any(unix, windows))]
use std::time::Duration;

#[cfg(any(unix, windows))]
use proxyone_protocol::{Action, ActionOutcomeWire, ClientMessage, ServerMessage, StateResponse};

/// daemon 控制通道路径：
/// - Unix：`$XDG_RUNTIME_DIR/proxyone/control.sock`，无 `XDG_RUNTIME_DIR` 时回退数据目录；
/// - Windows：`\\.\pipe\proxyone-<用户SID>`（按用户隔离）。
#[cfg(unix)]
pub fn control_socket_path() -> PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(rt).join("proxyone").join("control.sock");
    }
    proxyone_types::paths::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("control.sock")
}

/// Windows：命名管道路径，按当前用户 SID 隔离。
#[cfg(windows)]
pub fn control_socket_path() -> PathBuf {
    transport::control_pipe_path()
}

/// 其它平台没有 daemon 控制通道：返回配置文件旁的占位路径，仅供界面展示。
#[cfg(not(any(unix, windows)))]
pub fn control_socket_path() -> PathBuf {
    proxyone_types::config::default_config_path()
        .parent()
        .map(|p| p.join("control.sock"))
        .unwrap_or_else(|| PathBuf::from("control.sock"))
}

/// 一次性直连客户端：握手后在同一连接上顺序执行少量请求。
///
/// Sway/Wayland 下窗口隐藏到 scratchpad 后 compositor 不再送帧回调，eframe 的
/// 事件循环会暂停；托盘菜单动作通过本客户端直接完成，不依赖隐藏窗口的 egui 循环。
#[cfg(any(unix, windows))]
pub struct DirectClient {
    reader: BufReader<LocalStream>,
    writer: LocalStream,
    next_id: u64,
}

#[cfg(any(unix, windows))]
impl DirectClient {
    pub fn connect() -> Result<Self, String> {
        let stream = LocalStream::connect(&control_socket_path())
            .map_err(|e| format!("连接后台服务失败: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let writer = stream.try_clone().map_err(|e| e.to_string())?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        };
        let hello = client.request(|id| ClientMessage::Hello {
            id,
            proto_version: proxyone_protocol::PROTO_VERSION,
            client_version: proxyone_types::version::CURRENT_VERSION.into(),
            role: "tray".into(),
        })?;
        match hello {
            ServerMessage::Hello { proto_version, .. }
                if proto_version == proxyone_protocol::PROTO_VERSION =>
            {
                Ok(client)
            }
            ServerMessage::Hello { proto_version, .. } => Err(format!(
                "后台服务协议版本 v{proto_version} 与界面不兼容，请重启界面"
            )),
            ServerMessage::Error { error, .. } => Err(error.message),
            _ => Err("后台服务握手响应异常".into()),
        }
    }

    pub fn request(
        &mut self,
        make: impl FnOnce(u64) -> ClientMessage,
    ) -> Result<ServerMessage, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = make(id);
        let mut line = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("发送请求失败: {e}"))?;
        let mut resp = String::new();
        let n = self
            .reader
            .read_line(&mut resp)
            .map_err(|e| format!("读取后台响应失败: {e}"))?;
        if n == 0 {
            return Err("后台服务已断开连接".into());
        }
        serde_json::from_str::<ServerMessage>(&resp).map_err(|e| format!("解析后台响应失败: {e}"))
    }

    pub fn state(&mut self) -> Result<StateResponse, String> {
        match self.request(|id| ClientMessage::GetState { id })? {
            ServerMessage::State { state, .. } => Ok(state),
            ServerMessage::Error { error, .. } => Err(error.message),
            _ => Err("后台状态响应异常".into()),
        }
    }

    pub fn action(&mut self, action: Action) -> Result<ActionOutcomeWire, String> {
        match self.request(|id| ClientMessage::Action { id, action })? {
            ServerMessage::ActionDone { outcome, .. } => Ok(outcome),
            ServerMessage::Error { error, .. } => Err(error.message),
            _ => Err("后台动作响应异常".into()),
        }
    }
}
