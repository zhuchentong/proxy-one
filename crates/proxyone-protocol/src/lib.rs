#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

//! 本地 IPC 协议：daemon <-> 客户端的 JSON Lines 消息与可序列化 DTO。
//!
//! 传输约定（Unix domain socket）见 `daemon::server` 与 `client::remote`：
//! - 每条消息一行 JSON；
//! - 请求带 `id`，响应沿用同一 `id`；
//! - 事件不带 `id`，由订阅连接单向推送；
//! - 引擎 [`Snapshot`] 中的日志不进入 1Hz `State`，日志由 `GetLogs` /
//!   `LogDelta` / `LogReset` 单独同步，避免重复和大包。
//! - 时间线中的 `Instant` 不跨进程，转换为相对毫秒（`age_ms`）。
//!
//! 配置的来源是 SQLite 数据库（`proxyone-store`），后台服务是唯一写入者：
//! 客户端不读文件，所有修改都经这里的请求提交；协议里不再有
//! 「解析失败」「覆盖确认」「备份」这类只对文本配置才有意义的字段。
//!
//! ## 版本 2 的变化
//!
//! - 去掉 `SaveConfig.confirm_overwrite`、`StateResponse.parse_error`、
//!   `ConfigChanged.parse_error`、`Reloaded.parse_error`、`SaveOutcomeWire.backup`；
//! - `SaveOutcomeWire` 增加 `applied_live`（只改了规则且引擎在运行 → 没有重启）；
//! - `StateResponse` 增加 `notices`（迁移等一次性提示，经 `NoticeAck` 确认后清除）；
//! - 新增规则行级请求：`GetRules`、`RuleLookup`、`RuleAdd`、`RuleUpdate`、
//!   `RuleDelete`、`RuleMove`、`RuleSetEnabled`；
//! - 新增 `ImportConfig`（供 `--import-config` 在后台运行时使用）；
//! - `ReloadConfig` 的含义改为「取后台当前配置」（不再读磁盘）。
//!
//! 版本 2 内的兼容新增（旧客户端不会发、旧后台可按 capabilities 识别，不改版本号）：
//! - `Action::SetUpstreamEnabled`（上游临时停用，握手 capabilities 含 `upstream_toggle`）；
//! - `UpstreamConfig.enabled`（缺省为启用）、`UpstreamState.disabled` /
//!   `last_check_failed`（缺省为 false）。

use serde::{Deserialize, Serialize};

use proxyone_types::config::{Config, RouteAction, RouteRule, SplitRouting};
use proxyone_types::engine::{CellKind, Snapshot};

/// 当前 IPC 协议版本；不兼容版本写入类请求会被拒绝。
///
/// 2：配置改存 SQLite（见模块文档）。1 → 2 是不兼容变更：新客户端连到旧后台服务
/// 会得到明确的版本不匹配，而不是在缺失的字段上出错。
pub const PROTO_VERSION: u32 = 2;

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
    /// 整份保存（桌面端「保存并应用」）：后台在一个事务里落盘。
    SaveConfig {
        id: u64,
        base_revision: u64,
        config: Config,
        restart_if_running: bool,
    },
    /// 取后台当前配置（不再读磁盘；从文件载入用 `--import-config`）。
    ReloadConfig {
        id: u64,
    },
    /// 取有序规则表。
    GetRules {
        id: u64,
    },
    /// 查询某个域名命中哪条规则、引擎运行时会走哪条线路。
    RuleLookup {
        id: u64,
        host: String,
        port: Option<u16>,
    },
    /// 查询自动分流数据与更新状态。
    GetSplitStatus {
        id: u64,
    },
    /// 手动触发自动分流数据更新。
    SplitUpdate {
        id: u64,
    },
    /// 保存自动分流配置（启用、自动更新间隔与可选镜像地址）。
    SetSplitRouting {
        id: u64,
        base_revision: u64,
        split_routing: SplitRouting,
    },
    /// 新增规则；`position` 为 `None` 时放在最前（first-match 语义下最优先）。
    RuleAdd {
        id: u64,
        base_revision: u64,
        position: Option<usize>,
        rule: RouteRule,
    },
    RuleUpdate {
        id: u64,
        base_revision: u64,
        index: usize,
        rule: RouteRule,
    },
    RuleDelete {
        id: u64,
        base_revision: u64,
        index: usize,
    },
    /// 移动规则；`to` 按移除之后的序号计，越界时截到两端。
    RuleMove {
        id: u64,
        base_revision: u64,
        from: usize,
        to: usize,
    },
    RuleSetEnabled {
        id: u64,
        base_revision: u64,
        index: usize,
        on: bool,
    },
    /// 从 TOML 文件导入配置（`--import-config` 在后台运行时经它执行，
    /// 排在后台唯一的写入线程里）。路径必须是绝对路径。
    ImportConfig {
        id: u64,
        path: String,
    },
    /// 确认已看过的提示，后台据此清除。
    NoticeAck {
        id: u64,
        ids: Vec<i64>,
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
            | ClientMessage::GetRules { id }
            | ClientMessage::RuleLookup { id, .. }
            | ClientMessage::GetSplitStatus { id }
            | ClientMessage::SplitUpdate { id }
            | ClientMessage::SetSplitRouting { id, .. }
            | ClientMessage::RuleAdd { id, .. }
            | ClientMessage::RuleUpdate { id, .. }
            | ClientMessage::RuleDelete { id, .. }
            | ClientMessage::RuleMove { id, .. }
            | ClientMessage::RuleSetEnabled { id, .. }
            | ClientMessage::ImportConfig { id, .. }
            | ClientMessage::NoticeAck { id, .. }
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
    TestUpstream {
        idx: usize,
    },
    TestRule {
        idx: usize,
    },
    RefreshPool,
    SetSysproxy {
        on: bool,
    },
    SetTun {
        on: bool,
    },
    SetAutostart {
        on: bool,
    },
    SetTheme {
        theme: String,
    },
    SetCloseHintShown {
        shown: bool,
    },
    /// 临时停用 / 重新启用第 `index` 个上游（按后台当前配置的序号）。
    /// 即改即存、即时生效，不重启引擎；旧后台不认识这个动作（握手 capabilities
    /// 里的 `upstream_toggle` 标明支持）。
    SetUpstreamEnabled {
        index: usize,
        on: bool,
    },
    ClearLogs,
    ResetStats,
    CheckUpdate {
        manual: bool,
    },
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
        /// 可选能力列表；旧客户端忽略未知字段，新客户端据此判断是否支持自动分流。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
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
    },
    Rules {
        id: u64,
        rules: Vec<RouteRule>,
        revision: u64,
    },
    /// 规则行级操作（增、删、改、移动、启停）的结果：操作后的整张规则表。
    RuleChanged {
        id: u64,
        rules: Vec<RouteRule>,
        outcome: SaveOutcomeWire,
    },
    RuleLookupResult {
        id: u64,
        result: RuleLookupWire,
    },
    SplitStatus {
        id: u64,
        status: SplitStatusWire,
    },
    /// `ImportConfig` 的结果；`warnings` 是导入时的规范化告警，
    /// `backup` 是导入前留下的配置库一致性备份的路径。
    Imported {
        id: u64,
        outcome: SaveOutcomeWire,
        warnings: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup: Option<String>,
    },
    NoticesAcked {
        id: u64,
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
    /// 配置数据库的路径（`config.db`）。
    pub cfg_path: String,
    /// 最近一次加载（迁移或导入）时的规范化告警。
    pub warnings: Vec<String>,
    pub config_revision: u64,
    pub log_epoch: u64,
    /// 待用户确认的一次性提示（配置迁移、降级期间的修改等）。
    pub notices: Vec<NoticeWire>,
}

/// 一次性提示；界面展示后用 `NoticeAck` 确认，后台据此清除。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeWire {
    pub id: i64,
    pub text: String,
}

/// `RuleLookup` 的结果：某个域名现在会怎么走。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleLookupWire {
    /// 命中的规则在规则表里的序号；没有规则命中时为 `None`。
    pub rule: Option<usize>,
    /// 引擎运行时会走的线路。没有规则命中时：没有上游/自动直连 → `direct`，
    /// 否则 `proxy`（上游优先级链或自动代理）。
    pub action: RouteAction,
    /// 引擎是否在运行；没在运行时 `action` 只是「启动后会这么走」。
    pub engine_running: bool,
    /// 选路来源（`manual` / `gfwlist` / `geosite` / `geoip` / `geodata` / `no_upstream` / ...）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 来源细节（命中的域名后缀、国家码等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 自动分流数据与更新状态（作为 [`RuntimeView`] 的一部分随状态推送）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SplitStatusWire {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default)]
    pub updating: bool,
    #[serde(default)]
    pub gfwlist_loaded: bool,
    #[serde(default)]
    pub geosite_loaded: bool,
    #[serde(default)]
    pub geoip_loaded: bool,
    #[serde(default)]
    pub gfwlist_entries: usize,
    #[serde(default)]
    pub geosite_entries: usize,
    #[serde(default)]
    pub data_version: u64,
    /// 最近一次成功更新/文件时间（Unix 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update: Option<u64>,
    /// 最近一次更新尝试（Unix 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<u64>,
    /// 最近一次更新失败原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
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
    #[serde(default)]
    pub split: SplitStatusWire,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveOutcomeWire {
    /// 这次保存重启了引擎（现有连接已断开）。
    pub restarted: bool,
    /// 这次保存没有重启：只改了规则，并且引擎在运行，规则已即时生效。
    pub applied_live: bool,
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

        // 上游启停是版本 2 内的兼容新增：动作按 snake_case 上线
        let req = ClientMessage::Action {
            id: 9,
            action: Action::SetUpstreamEnabled {
                index: 1,
                on: false,
            },
        };
        let line = serde_json::to_string(&req).unwrap();
        assert!(
            line.contains(r#""action":"set_upstream_enabled""#),
            "{line}"
        );
        let back: ClientMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(back.id(), 9);
        assert!(matches!(
            back,
            ClientMessage::Action {
                action: Action::SetUpstreamEnabled {
                    index: 1,
                    on: false
                },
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

    /// 旧后台下发的快照没有 `last_check_failed` / `disabled` / `testing_all`：
    /// 新客户端按缺省（false）解析，不会在缺字段上出错。
    #[test]
    fn snapshot_from_an_older_daemon_still_parses() {
        let pool = serde_json::to_value(proxyone_types::engine::cf::PoolStatus::default()).unwrap();
        let legacy = serde_json::json!({
            "phase": "Running", "listen": "127.0.0.1:8888", "error": null,
            "upstreams": [{
                "name": "a", "status": "Up", "detected": null, "latency_ms": 12,
                "last_check": "12:00:00", "fail_streak": 0, "ok_streak": 1, "conns": 0,
                "bytes_up": 0, "bytes_down": 0, "rate_up": 0, "rate_down": 0,
                "peak_up": 0, "peak_down": 0, "peak_at": null,
                "checks_total": 1, "checks_failed": 0, "testing": false
            }],
            "active": "a", "logs": [], "pool": pool, "rules": []
        });
        let parsed: Snapshot = serde_json::from_value(legacy).unwrap();
        let u = &parsed.upstreams[0];
        assert!(!u.last_check_failed);
        assert!(!u.disabled);
        assert!(!parsed.testing_all);
    }

    #[test]
    fn config_save_request_roundtrip() {
        let req = ClientMessage::SaveConfig {
            id: 1,
            base_revision: 3,
            config: Config::default(),
            restart_if_running: true,
        };
        let line = serde_json::to_string(&req).unwrap();
        assert!(
            !line.contains("confirm_overwrite"),
            "文本配置时代的字段已去掉"
        );
        let back: ClientMessage = serde_json::from_str(&line).unwrap();
        match back {
            ClientMessage::SaveConfig {
                base_revision,
                restart_if_running,
                ..
            } => {
                assert_eq!(base_revision, 3);
                assert!(restart_if_running);
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn rule_requests_roundtrip_with_snake_case_fields() {
        let req = ClientMessage::RuleAdd {
            id: 9,
            base_revision: 4,
            position: None,
            rule: RouteRule {
                host: "example.com".into(),
                action: RouteAction::Direct,
                ..RouteRule::default()
            },
        };
        let line = serde_json::to_string(&req).unwrap();
        assert!(line.contains(r#""type":"rule_add""#), "{line}");
        assert!(line.contains(r#""base_revision":4"#), "{line}");
        assert!(line.contains(r#""position":null"#), "{line}");
        let back: ClientMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(back.id(), 9);
        assert!(matches!(back, ClientMessage::RuleAdd { .. }));

        for req in [
            ClientMessage::RuleUpdate {
                id: 1,
                base_revision: 4,
                index: 2,
                rule: RouteRule::default(),
            },
            ClientMessage::RuleDelete {
                id: 1,
                base_revision: 4,
                index: 2,
            },
            ClientMessage::RuleMove {
                id: 1,
                base_revision: 4,
                from: 0,
                to: 3,
            },
            ClientMessage::RuleSetEnabled {
                id: 1,
                base_revision: 4,
                index: 2,
                on: false,
            },
            ClientMessage::GetRules { id: 1 },
            ClientMessage::RuleLookup {
                id: 1,
                host: "example.com".into(),
                port: Some(443),
            },
            ClientMessage::ImportConfig {
                id: 1,
                path: "/tmp/x.toml".into(),
            },
            ClientMessage::NoticeAck {
                id: 1,
                ids: vec![3, 5],
            },
            ClientMessage::GetSplitStatus { id: 1 },
            ClientMessage::SplitUpdate { id: 1 },
            ClientMessage::SetSplitRouting {
                id: 1,
                base_revision: 2,
                split_routing: SplitRouting::default(),
            },
        ] {
            let line = serde_json::to_string(&req).unwrap();
            let back: ClientMessage = serde_json::from_str(&line).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), line);
        }
    }

    /// 停止态的最小快照（`Snapshot` 没有实现 `Default`）。
    fn stopped_snapshot() -> Snapshot {
        use proxyone_types::engine::Phase;
        Snapshot {
            phase: Phase::Stopped,
            listen: String::new(),
            error: None,
            upstreams: Vec::new(),
            active: None,
            logs: Vec::new(),
            pool: Default::default(),
            rules: Vec::new(),
            testing_all: false,
        }
    }

    /// 消息类型没有派生 `PartialEq`（wire DTO 只需要序列化），用「再序列化」比较往返。
    fn reserialized<T: Serialize>(msg: &T) -> String {
        serde_json::to_string(msg).unwrap()
    }

    #[test]
    fn responses_roundtrip_without_text_config_fields() {
        let state = ServerMessage::State {
            id: 1,
            state: StateResponse {
                runtime_view: RuntimeView {
                    proto_version: PROTO_VERSION,
                    daemon_version: "0.3.0".into(),
                    daemon_instance: 7,
                    config_revision: 2,
                    log_epoch: 0,
                    snapshot: stopped_snapshot(),
                    sysproxy_on: false,
                    sysproxy_active: false,
                    tun_cap: false,
                    tun_cap_disk: false,
                    autostart: false,
                    update: UpdateStatusWire::default(),
                    split: SplitStatusWire::default(),
                },
                config: Config::default(),
                cfg_path: "/home/u/.config/proxyone/config.db".into(),
                warnings: Vec::new(),
                config_revision: 2,
                log_epoch: 0,
                notices: vec![NoticeWire {
                    id: 1,
                    text: "已从 config.toml 导入配置".into(),
                }],
            },
        };
        let line = serde_json::to_string(&state).unwrap();
        for gone in ["parse_error", "confirm_overwrite", "\"backup\""] {
            assert!(!line.contains(gone), "{gone} 不应再出现: {line}");
        }
        let back: ServerMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(reserialized(&back), line);

        let lookup = ServerMessage::RuleLookupResult {
            id: 3,
            result: RuleLookupWire {
                rule: Some(1),
                action: RouteAction::Cf,
                engine_running: true,
                source: None,
                detail: None,
            },
        };
        let lookup_line = reserialized(&lookup);
        let back: ServerMessage = serde_json::from_str(&lookup_line).unwrap();
        assert_eq!(reserialized(&back), lookup_line);

        let changed = ServerMessage::RuleChanged {
            id: 4,
            rules: Vec::new(),
            outcome: SaveOutcomeWire {
                restarted: false,
                applied_live: true,
                revision: 5,
            },
        };
        let line = reserialized(&changed);
        assert!(line.contains(r#""applied_live":true"#), "{line}");
        let back: ServerMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(reserialized(&back), line);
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
