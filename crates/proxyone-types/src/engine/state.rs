//! 引擎可观测状态的数据模型：快照、日志、时间线与上游运行信息。
//!
//! 引擎与 GUI/daemon 之间共享的纯数据；唯一持有者 `StateStore` 等运行时在
//! `proxyone-core` 的 `engine::state`（该模块 re-export 本文件的全部类型）。

use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::cf::PoolStatus;

/// 一次健康检查结果的时间线样本（引擎本次启动内有效，重启清零）。
#[derive(Debug, Clone)]
pub struct CheckSample {
    /// 探测发起时刻（单调钟，用于分桶与淘汰）
    pub at: Instant,
    /// 墙钟时刻（悬停展示）
    pub stamp: String,
    /// Some = 成功延迟；None = 失败
    pub latency_ms: Option<u64>,
}

/// 时间线单格聚合结果：10s 窗口内该上游的全部探测样本。
#[derive(Debug, Clone)]
pub struct TimelineCell {
    pub kind: CellKind,
    pub samples: Vec<CheckSample>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    /// 窗口内无样本
    Empty,
    /// 全部成功
    AllOk,
    /// 全部失败
    AllFail,
    /// 成败混合
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Ok,
    Warn,
    Error,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            LogLevel::Info => "INFO",
            LogLevel::Ok => "OK",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERR ",
        };
        write!(f, "{s}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HealthStatus {
    Unknown,
    Up,
    Down,
}

impl HealthStatus {
    pub fn label(self) -> &'static str {
        match self {
            HealthStatus::Unknown => "未知",
            HealthStatus::Up => "健康",
            HealthStatus::Down => "故障",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Stopped,
    Starting,
    Running,
    BindFailed,
    Stopping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamState {
    pub name: String,
    pub status: HealthStatus,
    pub detected: Option<String>,
    pub latency_ms: Option<u64>,
    pub last_check: Option<String>,
    pub fail_streak: u32,
    pub ok_streak: u32,
    /// 累计转发的连接数与上下行字节数（自引擎本次启动起）
    pub conns: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// 速率与峰值（字节/秒，1s 采样窗口）：由引擎内的采样任务维护
    pub rate_up: u64,
    pub rate_down: u64,
    pub peak_up: u64,
    pub peak_down: u64,
    /// 峰值最后一次刷新的时刻
    pub peak_at: Option<String>,
    /// 本次启动以来的健康检查次数与失败次数
    pub checks_total: u64,
    pub checks_failed: u64,
    /// 手动连通性测试进行中（GUI 据此显示等待动画）
    pub testing: bool,
    /// 最近一次探测失败：卡片显示「探测失败」，而不是上一次成功时量到的延迟；
    /// 之后任何一次探测成功即清除。
    #[serde(default)]
    pub last_check_failed: bool,
    /// 已被临时停用（首页开关）：不参与选路、不做健康检查。
    #[serde(default)]
    pub disabled: bool,
}

/// 单条转发规则的运行态统计（引擎本次启动内有效，重启清零）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleRuntime {
    /// 命中该规则并进入路由分支的连接次数。
    pub hits: u64,
    /// 最近一次经 CF 优选拨号成功的 IP。
    pub last_ip: Option<String>,
    /// 最近一次命中时刻（HH:MM:SS）。
    pub last_used: Option<String>,
    /// 最近一次手动测试结果（✅/❌ 前缀 + 摘要）。
    pub last_test: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub time: String,
    pub level: LogLevel,
    pub msg: String,
}

impl LogEntry {
    /// 统一的日志行格式：`时间 [级别] 消息`（渲染与复制共用）。
    pub fn line(&self) -> String {
        format!("{} [{}] {}", self.time, self.level, self.msg)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub phase: Phase,
    pub listen: String,
    pub error: Option<String>,
    pub upstreams: Vec<UpstreamState>,
    pub active: Option<String>,
    pub logs: Vec<LogEntry>,
    /// CF 优选池状态（规则页展示）。
    pub pool: PoolStatus,
    /// 各转发规则运行态统计（按配置索引对齐）。
    pub rules: Vec<RuleRuntime>,
    /// 手动「测试全部」整体进行中（从触发到所有上游测完）；界面据此禁用按钮。
    #[serde(default)]
    pub testing_all: bool,
}

impl Snapshot {
    /// 全部上游合计：`(累计上行, 累计下行, 连接数, 当前速率上行, 当前速率下行)`。
    pub fn traffic_totals(&self) -> (u64, u64, u64, u64, u64) {
        self.upstreams
            .iter()
            .fold((0u64, 0u64, 0u64, 0u64, 0u64), |(a, b, c, ru, rd), u| {
                (
                    a + u.bytes_up,
                    b + u.bytes_down,
                    c + u.conns,
                    ru + u.rate_up,
                    rd + u.rate_down,
                )
            })
    }
}
