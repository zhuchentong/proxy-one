#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

//! 本地 IPC 协议：daemon <-> 桌面 GUI 的 JSON Lines 消息与可序列化 DTO。
//!
//! 传输约定（Unix domain socket）见 `daemon::server` 与 `client::remote`：
//! - 每条消息一行 JSON；
//! - 请求带 `id`，响应沿用同一 `id`；
//! - 事件不带 `id`，由订阅连接单向推送；
//! - 引擎 [`Snapshot`] 中的日志不进入 1Hz `State`，日志由 `GetLogs` /
//!   `LogDelta` / `LogReset` 单独同步，避免重复和大包。
//! - 时间线中的 `Instant` 不跨进程，转换为相对毫秒（`age_ms`）。

use serde::{Deserialize, Serialize};

use proxyone_types::config::{Config, LoadError};
use proxyone_types::engine::{CellKind, Snapshot};

/// 当前 IPC 协议版本；不兼容版本写入类请求会被拒绝。
pub const PROTO_VERSION: u32 = 1;

// ---------- 客户端 -> 服务端 ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ClientMessage {
    Hello {
        id: u64,
        proto_version: u32,
        client_version: String,
        role: String,
    },
    GetState {
        id: u64,
    },
    GetLogs {
        id: u64,
    },
    GetTimeline {
        id: u64,
    },
    Subscribe {
        id: u64,
    },
    SaveConfig {
        id: u64,
        base_revision: u64,
        config: Config,
        confirm_overwrite: bool,
        restart_if_running: bool,
    },
    ReloadConfig {
        id: u64,
    },
    Action {
        id: u64,
        action: Action,
    },
    Ping {
        id: u64,
    },
}

impl ClientMessage {
    pub fn id(&self) -> u64 {
        match self {
            ClientMessage::Hello { id, .. }
            | ClientMessage::GetState { id }
            | ClientMessage::GetLogs { id }
            | ClientMessage::GetTimeline { id }
            | ClientMessage::Subscribe { id }
            | ClientMessage::SaveConfig { id, .. }
            | ClientMessage::ReloadConfig { id }
            | ClientMessage::Action { id, .. }
            | ClientMessage::Ping { id } => *id,
        }
    }
}

/// 运行时动作。长动作在 daemon action worker 串行执行。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    EngineStart,
    EngineStop,
    TestAll,
    TestUpstream { idx: usize },
    TestRule { idx: usize },
    RefreshPool,
    SetSysproxy { on: bool },
    SetTun { on: bool },
    SetAutostart { on: bool },
    SetTheme { theme: String },
    SetCloseHintShown { shown: bool },
    ClearLogs,
    ResetStats,
    CheckUpdate { manual: bool },
    DownloadUpdate,
    InstallUpdate,
    RestartDaemon,
    StopDaemon,
}

// ---------- 服务端 -> 客户端 ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMessage {
    // 请求响应
    Hello {
        id: u64,
        proto_version: u32,
        daemon_version: String,
        daemon_instance: u64,
    },
    State {
        id: u64,
        state: StateResponse,
    },
    Logs {
        id: u64,
        epoch: u64,
        entries: Vec<proxyone_types::engine::LogEntry>,
    },
    Timeline {
        id: u64,
        upstreams: Vec<Vec<TimelineCellWire>>,
    },
    Subscribed {
        id: u64,
        proto_version: u32,
        daemon_version: String,
    },
    ConfigSaved {
        id: u64,
        outcome: SaveOutcomeWire,
    },
    Reloaded {
        id: u64,
        config_revision: u64,
        config: Config,
        warnings: Vec<String>,
        parse_error: Option<LoadError>,
    },
    ActionDone {
        id: u64,
        outcome: ActionOutcomeWire,
    },
    Pong {
        id: u64,
    },
    Error {
        id: u64,
        error: ProtocolError,
    },

    // 订阅事件
    StateEvent {
        view: RuntimeView,
    },
    LogDelta {
        epoch: u64,
        seq: u64,
        entries: Vec<proxyone_types::engine::LogEntry>,
    },
    LogReset {
        epoch: u64,
    },
    ConfigChanged {
        revision: u64,
        config: Config,
        cfg_path: String,
        warnings: Vec<String>,
        parse_error: Option<LoadError>,
    },
    Toast {
        tone: ToastTone,
        message: String,
    },
    UpdateProgress {
        update: UpdateStatusWire,
    },
    DaemonNotice {
        kind: DaemonNoticeKind,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateResponse {
    pub runtime_view: RuntimeView,
    pub config: Config,
    pub cfg_path: String,
    pub warnings: Vec<String>,
    pub parse_error: Option<LoadError>,
    pub config_revision: u64,
    pub log_epoch: u64,
}

/// GUI 缓存的服务端运行视图（不含日志与时间线）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeView {
    pub proto_version: u32,
    pub daemon_version: String,
    /// 每次 daemon 进程启动生成（启动时刻纳秒/随机），用于检测后台重启/更新。
    pub daemon_instance: u64,
    pub config_revision: u64,
    pub log_epoch: u64,
    /// 引擎快照（`logs` 字段始终为空，日志走独立通道）。
    pub snapshot: Snapshot,
    pub sysproxy_on: bool,
    pub sysproxy_active: bool,
    pub tun_cap: bool,
    pub tun_cap_disk: bool,
    pub autostart: bool,
    pub update: UpdateStatusWire,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveOutcomeWire {
    pub backup: Option<String>,
    pub restarted: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionOutcomeWire {
    pub restarted: bool,
    pub message: Option<String>,
    /// 动作完成后的配置 revision（供客户端更新后续 SaveConfig 的 base_revision）。
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateUiWire {
    Idle,
    Checking,
    Downloading,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusWire {
    pub state: UpdateUiWire,
    pub pending_tag: Option<String>,
    pub downloaded: u64,
    pub total: u64,
}

impl Default for UpdateStatusWire {
    fn default() -> Self {
        Self {
            state: UpdateUiWire::Idle,
            pending_tag: None,
            downloaded: 0,
            total: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToastTone {
    Info,
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonNoticeKind {
    Restarting,
    Updated,
    ConfigReloaded,
    UpdateError,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NeedsConfirm,
    Conflict,
    VersionMismatch,
    InvalidConfig,
    Failed,
    NotFound,
    Busy,
    Unauthorized,
    BadRequest,
}

impl ProtocolError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Failed, message)
    }
}

// ---------- 时间线 wire DTO ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineSampleWire {
    /// 相对快照生成时刻的毫秒年龄（替代不可序列化的 `Instant`）。
    pub age_ms: u64,
    pub stamp: String,
    pub latency_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellKindWire {
    Empty,
    AllOk,
    AllFail,
    Mixed,
}

impl From<CellKind> for CellKindWire {
    fn from(k: CellKind) -> Self {
        match k {
            CellKind::Empty => Self::Empty,
            CellKind::AllOk => Self::AllOk,
            CellKind::AllFail => Self::AllFail,
            CellKind::Mixed => Self::Mixed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineCellWire {
    pub kind: CellKindWire,
    pub samples: Vec<TimelineSampleWire>,
}

/// 将引擎时间线快照转换为可跨进程 DTO；所有 `age_ms` 以调用瞬间为基准。
pub fn timeline_to_wire(
    raw: Vec<Vec<proxyone_types::engine::TimelineCell>>,
) -> Vec<Vec<TimelineCellWire>> {
    let now = std::time::Instant::now();
    raw.into_iter()
        .map(|cells| {
            cells
                .into_iter()
                .map(|cell| TimelineCellWire {
                    kind: cell.kind.into(),
                    samples: cell
                        .samples
                        .into_iter()
                        .map(|s| TimelineSampleWire {
                            age_ms: now.duration_since(s.at).as_millis() as u64,
                            stamp: s.stamp,
                            latency_ms: s.latency_ms,
                        })
                        .collect(),
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_messages_roundtrip() {
        let req = ClientMessage::Action {
            id: 7,
            action: Action::SetTun { on: true },
        };
        let line = serde_json::to_string(&req).unwrap();
        assert!(line.contains("\"type\":\"action\""));
        let back: ClientMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(back.id(), 7);
        assert!(matches!(
            back,
            ClientMessage::Action {
                action: Action::SetTun { on: true },
                ..
            }
        ));

        let resp = ServerMessage::Error {
            id: 7,
            error: ProtocolError::new(ErrorCode::Conflict, "stale revision"),
        };
        let line = serde_json::to_string(&resp).unwrap();
        let back: ServerMessage = serde_json::from_str(&line).unwrap();
        match back {
            ServerMessage::Error { id, error } => {
                assert_eq!(id, 7);
                assert_eq!(error.code, ErrorCode::Conflict);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn config_save_request_roundtrip() {
        let req = ClientMessage::SaveConfig {
            id: 1,
            base_revision: 3,
            config: Config::default(),
            confirm_overwrite: false,
            restart_if_running: true,
        };
        let line = serde_json::to_string(&req).unwrap();
        let back: ClientMessage = serde_json::from_str(&line).unwrap();
        match back {
            ClientMessage::SaveConfig {
                base_revision,
                confirm_overwrite,
                restart_if_running,
                ..
            } => {
                assert_eq!(base_revision, 3);
                assert!(!confirm_overwrite);
                assert!(restart_if_running);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn timeline_wire_contains_ages_not_instants() {
        let now = std::time::Instant::now();
        let raw = vec![vec![proxyone_types::engine::TimelineCell {
            kind: CellKind::AllOk,
            samples: vec![proxyone_types::engine::CheckSample {
                at: now - std::time::Duration::from_millis(250),
                stamp: "12:00:00".into(),
                latency_ms: Some(42),
            }],
        }]];
        let wire = timeline_to_wire(raw);
        assert_eq!(wire[0][0].kind, CellKindWire::AllOk);
        assert!(wire[0][0].samples[0].age_ms >= 250);
        let line = serde_json::to_string(&wire).unwrap();
        let back: Vec<Vec<TimelineCellWire>> = serde_json::from_str(&line).unwrap();
        assert_eq!(back[0][0].samples.len(), 1);
    }
}
