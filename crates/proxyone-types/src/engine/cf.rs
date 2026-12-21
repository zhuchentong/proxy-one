//! CF 优选池的可观测数据模型：池状态、任务统计与进度、候选摘要。
//!
//! 采集、验证、持久化与轮换等运行时在 `proxyone-core` 的 `engine::cf`
//! （该模块 re-export 本文件的全部类型）。

use serde::{Deserialize, Serialize};

/// 单类任务最近一次的统计。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobStats {
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub scanned: usize,
    pub error: Option<String>,
    pub last_at: Option<String>,
}

/// 进行中的任务进度（采集/粗筛/探测/吞吐各阶段计数）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobProgress {
    /// 采集阶段：按来源分项命中数。
    pub collected_cleanip: usize,
    pub collected_seed: usize,
    pub collected_dns: usize,
    pub collected_range: usize,
    /// 粗筛：已完成 / 总数 / 存活。
    pub scanned_done: usize,
    pub scanned_total: usize,
    pub scanned_alive: usize,
    /// 验证探测：已完成 / 总数 / 成功。
    pub probes_done: usize,
    pub probes_total: usize,
    pub probes_ok: usize,
    /// 吞吐采样：已完成 / 总数。
    pub throughput_done: usize,
    pub throughput_total: usize,
}

impl JobProgress {
    fn collected_total(&self) -> usize {
        self.collected_cleanip + self.collected_seed + self.collected_dns + self.collected_range
    }

    /// 进度摘要：只展示已经开始且未完成的阶段，供 UI 一行显示。
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let collected = self.collected_total();
        if collected > 0 {
            parts.push(format!("采集 {collected}"));
        }
        if self.scanned_total > 0 {
            parts.push(format!(
                "粗筛 {}/{}（存活 {}）",
                self.scanned_done.min(self.scanned_total),
                self.scanned_total,
                self.scanned_alive
            ));
        }
        if self.probes_total > 0 {
            parts.push(format!(
                "验证 {}/{}（成功 {}）",
                self.probes_done.min(self.probes_total),
                self.probes_total,
                self.probes_ok
            ));
        }
        if self.throughput_total > 0 {
            parts.push(format!(
                "吞吐 {}/{}",
                self.throughput_done.min(self.throughput_total),
                self.throughput_total
            ));
        }
        parts.join(" · ")
    }
}

/// UI 展示用的池状态快照。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolStatus {
    pub enabled: bool,
    pub busy: bool,
    pub stage: String,
    pub hosts: Vec<HostStatus>,
    pub total_candidates: usize,
    pub alive_candidates: usize,
    /// 最近一次全量刷新时间（不含复验/健康检查）。
    pub last_refresh: Option<String>,
    /// 下一轮全量刷新倒计时（秒）；尚未完成过刷新时为 None。
    pub next_refresh_in_secs: Option<u64>,
    pub refresh: JobStats,
    /// 最近一次全量复验时间。
    pub last_revalidate: Option<String>,
    pub next_revalidate_in_secs: Option<u64>,
    pub revalidate: JobStats,
    /// 最近一次健康检查时间。
    pub last_health: Option<String>,
    pub next_health_in_secs: Option<u64>,
    pub health: JobStats,
    /// 进行中任务的分阶段进度。
    pub progress: JobProgress,
    /// 当前/最近一轮任务失败原因聚合（Top-3，按次数降序）。
    pub failure_reasons: Vec<(String, usize)>,
    /// 当前/最近一轮任务已用预算（字节）。
    pub budget_used: u64,
    /// 当前/最近一轮任务预算上限（字节）。
    pub budget_limit: u64,
    /// 无 `cf` 规则时启用通用池（内置 `cloudflare.com` 验证目标）。
    pub generic_mode: bool,
    /// 已完成任务计数；UI 据此检测任务完成并提示结果。
    pub job_seq: u64,
    /// 最近一次需要提示的任务摘要（仅刷新/复验；健康检查为 None）。
    pub last_done: Option<String>,
    /// 摘要对应的任务序号：与 `job_seq` 相等时 UI 才提示，避免重复。
    pub last_done_seq: u64,
}

impl PoolStatus {
    /// 最近一次失败信息：优先全量刷新，其次复验/健康检查。
    pub fn last_error(&self) -> Option<&str> {
        self.refresh
            .error
            .as_deref()
            .or(self.revalidate.error.as_deref())
            .or(self.health.error.as_deref())
    }
}

/// 展示用候选摘要：按池策略排序后的存活候选项。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CandidateView {
    pub ip: String,
    pub latency_ms: u64,
    pub throughput_bps: Option<u64>,
    /// 最近一次验证时间（MM-DD HH:MM）。
    pub checked: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostStatus {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub candidates: usize,
    pub alive: usize,
    pub best_ms: Option<u64>,
    /// 无规则时的内置通用目标条目。
    pub generic: bool,
    /// 按池默认策略排序的全部存活候选。
    pub ranked: Vec<CandidateView>,
}
