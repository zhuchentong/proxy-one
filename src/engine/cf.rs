//! Cloudflare 优选 IP 池：采集、验证、持久化、轮换与健康复验。
//!
//! 设计约束（见 README「转发规则」）：
//! - 采集来源 `cleanip`（第三方列表）/ `seed`（系统 DNS）/ `dns`（DoH）/ `range`（官方网段抽样）；
//! - 每个 host 独立验证（TLS 校验证书 + 真实路径状态码），矩阵按
//!   `(host, port, test_path)` 存储；
//! - 全局预算 + 探测并发闸门 + 惰性验证 single-flight，避免探测风暴；
//! - 优选失败一律回落上游链，不回 DNS 直连（零上游时例外）；
//! - 池文件原子写，损坏时忽略并沿用内存空池。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::config::{CfPool, RouteAction, RouteRule, RouteStrategy};
use crate::engine::state::{LogLevel, StateStore};

/// 官方 IPv4 网段（cloudflare.com/ips-v4，2026-12 核对）。
const CF_V4_CIDRS: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
];

/// 采集用种子域名：均托管在 Cloudflare，仅用于发现边缘 IP。
const SEED_DOMAINS: &[&str] = &[
    "cloudflare.com",
    "opencode.ai",
    "models.opencode.ai",
    "discord.com",
    "medium.com",
    "news.ycombinator.com",
    "registry.npmjs.org",
    "pixiv.net",
    "gitlab.com",
];

/// 持久化 schema 版本：结构变更时递增，旧版本直接忽略。
const POOL_SCHEMA: u32 = 1;

/// 无 `cf` 规则时的通用验证目标：Cloudflare 官方 ping 端点（站点由 CF 托管）。
const GENERIC_HOST: &str = "cloudflare.com";
const GENERIC_PORT: u16 = 443;
const GENERIC_PATH: &str = "/cdn-cgi/trace";

/// cleanip 默认候选列表地址（仅全局列表；地区精选接口返回的多为非 CF 网段）。
const CLEANIP_URL: &str = "https://cleanip.io/api/cf-best-ip?format=txt";
/// cleanip 列表内存缓存 TTL（秒），对齐接口 `Cache-Control: max-age=600`。
const CLEANIP_CACHE_TTL_SECS: u64 = 600;
/// cleanip 拉取超时（连接 / 读写）。
const CLEANIP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANIP_RW_TIMEOUT: Duration = Duration::from_secs(8);
/// DoH 单次尝试超时（连接 / 读写）。
const DOH_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DOH_RW_TIMEOUT: Duration = Duration::from_secs(4);
/// 单域名 DoH 总超时：需大于「直连 + 网关」两次尝试的最坏耗时（2×(2+4)=12s），
/// 否则会在网关回退完成前被外层取消。
const DOH_DOMAIN_TIMEOUT: Duration = Duration::from_secs(13);
/// DoH 并发域名数。
const DOH_CONCURRENCY: usize = 4;
/// 高频进度阶段的最小发布间隔。
const PUBLISH_MIN_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostKey {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl HostKey {
    fn from_rule(rule: &RouteRule) -> Self {
        HostKey {
            host: rule.host.trim().to_ascii_lowercase(),
            port: rule.port.unwrap_or(443),
            path: normalize_path(&rule.test_path),
        }
    }

    fn label(&self) -> String {
        format!("{}:{}{}", self.host, self.port, self.path)
    }
}

fn normalize_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub ip: IpAddr,
    pub latency_ms: u64,
    pub throughput_bps: Option<u64>,
    pub ok: bool,
    pub checked_at: Option<u64>,
    /// 疑似坏 IP 计数（短连接降级用，保留字段供后续版本使用）。
    pub suspect: u8,
}

#[derive(Debug, Clone, Default)]
pub struct HostEntry {
    pub candidates: Vec<Candidate>,
    /// 轮换游标：每次取候选后 +1，使 Top-K 均匀分摊。
    pub cursor: usize,
}

/// 池任务类型：统计与时间戳按类型隔离，互不覆盖。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JobKind {
    /// 尚无任务完成。
    #[default]
    Idle,
    /// 全量刷新（采集 + 粗筛 + 验证 + 吞吐采样）。
    Refresh,
    /// 全量复验（对池内候选重测）。
    Revalidate,
    /// 健康复验（只测每个 host 的头部候选）。
    Health,
}

impl JobKind {
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Idle => "空闲",
            JobKind::Refresh => "全量刷新",
            JobKind::Revalidate => "复验",
            JobKind::Health => "健康检查",
        }
    }

    fn of(which: Which) -> Self {
        match which {
            Which::Refresh => JobKind::Refresh,
            Which::Revalidate => JobKind::Revalidate,
            Which::Health => JobKind::Health,
        }
    }
}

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

#[derive(Debug, Clone, Default)]
struct JobInfo {
    refresh: JobStats,
    revalidate: JobStats,
    health: JobStats,
}

impl JobInfo {
    fn slot_mut(&mut self, which: Which) -> &mut JobStats {
        match which {
            Which::Refresh => &mut self.refresh,
            Which::Revalidate => &mut self.revalidate,
            Which::Health => &mut self.health,
        }
    }
}

struct InFlightGuard {
    pool: Arc<PoolRuntime>,
    key: HostKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.pool.in_flight.lock() {
            set.remove(&self.key);
        }
    }
}

/// 惰性验证进行中标记：结束（含提前返回）时递减。
struct LazyGuard {
    pool: Arc<PoolRuntime>,
}

impl Drop for LazyGuard {
    fn drop(&mut self) {
        self.pool.lazy_active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 池运行时：由引擎启动时创建，跨任务共享。
pub struct PoolRuntime {
    pool_cfg: CfPool,
    rules: Vec<RouteRule>,
    data: RwLock<HashMap<HostKey, HostEntry>>,
    known_ips: RwLock<Vec<IpAddr>>,
    in_flight: Mutex<HashSet<HostKey>>,
    /// cleanip 列表缓存：`(抓取时间 unix, IP 列表)`；失败时沿用上次成功列表。
    cleanip_cache: Mutex<Option<(u64, Vec<IpAddr>)>>,
    /// 进度节流：上次 `publish_throttled` 的时间。
    last_publish: Mutex<Option<Instant>>,
    budget_used: Arc<AtomicU64>,
    budget_limit: u64,
    busy: AtomicBool,
    stage: Mutex<String>,
    job: Mutex<JobInfo>,
    progress: Mutex<JobProgress>,
    /// 探测失败原因归一化计数（每轮任务开始时清空）。
    failures: Mutex<HashMap<String, usize>>,
    /// 并发中的惰性验证数：>0 时不重置预算窗口，避免打断进行中的探测。
    lazy_active: AtomicUsize,
    job_seq: AtomicU64,
    /// 最近一次需要提示的任务结果：`(job_seq, 摘要)`；健康检查不写。
    last_done: Mutex<Option<(u64, String)>>,
    state: Arc<StateStore>,
    pool_path: Option<PathBuf>,
    last_refresh_unix: Mutex<Option<u64>>,
    last_revalidate_unix: Mutex<Option<u64>>,
    last_health_unix: Mutex<Option<u64>>,
    manual_cursor: AtomicU64,
    gateway: String,
}

impl PoolRuntime {
    pub fn new(cfg: &crate::config::Config, state: Arc<StateStore>) -> Arc<Self> {
        let pool_path = if cfg!(test) {
            None
        } else {
            crate::platform::dirs::data_dir().map(|d| d.join("ip_pool.json"))
        };
        let (data, updated) = pool_path
            .as_deref()
            .map(load_pool)
            .unwrap_or_else(|| (HashMap::new(), None));
        let budget_limit = cfg
            .cf_pool
            .budget_mb_per_refresh
            .saturating_mul(1024 * 1024);
        let pool = Arc::new(PoolRuntime {
            pool_cfg: cfg.cf_pool.clone(),
            rules: cfg.routes.clone(),
            data: RwLock::new(data),
            known_ips: RwLock::new(Vec::new()),
            in_flight: Mutex::new(HashSet::new()),
            cleanip_cache: Mutex::new(None),
            last_publish: Mutex::new(None),
            budget_used: Arc::new(AtomicU64::new(0)),
            budget_limit,
            busy: AtomicBool::new(false),
            stage: Mutex::new("空闲".into()),
            job: Mutex::new(JobInfo::default()),
            progress: Mutex::new(JobProgress::default()),
            failures: Mutex::new(HashMap::new()),
            lazy_active: AtomicUsize::new(0),
            job_seq: AtomicU64::new(0),
            last_done: Mutex::new(None),
            state,
            pool_path,
            last_refresh_unix: Mutex::new(updated),
            last_revalidate_unix: Mutex::new(updated),
            last_health_unix: Mutex::new(None),
            manual_cursor: AtomicU64::new(0),
            gateway: cfg.general.listen.clone(),
        });
        pool.publish();
        pool
    }

    /// 池是否还有工作要做：只要池启用即维护（无规则时走通用池）。
    fn has_work(&self) -> bool {
        self.pool_cfg.enabled
    }

    /// 是否处于通用池模式：池启用但没有任何可验证的具体 `cf` 规则。
    fn is_generic_mode(&self) -> bool {
        self.pool_cfg.enabled && !self.has_rule_targets()
    }

    /// 是否存在可验证的具体 `cf` 规则（通配主机不参与验证）。
    fn has_rule_targets(&self) -> bool {
        self.rules
            .iter()
            .any(|r| r.enabled && r.action == RouteAction::Cf && !r.host.contains('*'))
    }

    /// 启动引导：通用池模式下池文件可能存在（上次刷新时间较新）却缺少
    /// 通用目标条目，此时不能等满一个刷新周期，启动即补一轮。
    fn needs_bootstrap(&self) -> bool {
        self.is_generic_mode()
            && !self
                .data
                .read()
                .unwrap()
                .contains_key(&generic_target().key)
    }

    /// 当前状态（每次调用实时聚合，UI 经 `StateStore` 每秒取一次）。
    pub fn status(&self) -> PoolStatus {
        let data = self.data.read().unwrap();
        let strategy = self.pool_cfg.strategy;
        let generic_mode = self.is_generic_mode();
        let generic_key = generic_target_key();
        let mut hosts: Vec<HostStatus> = data
            .iter()
            .map(|(k, e)| {
                let mut alive_cands: Vec<Candidate> =
                    e.candidates.iter().filter(|c| c.ok).cloned().collect();
                rank(&mut alive_cands, strategy);
                let ranked = alive_cands
                    .into_iter()
                    .map(|c| CandidateView {
                        ip: c.ip.to_string(),
                        latency_ms: c.latency_ms,
                        throughput_bps: c.throughput_bps,
                        checked: c.checked_at.and_then(fmt_unix),
                    })
                    .collect();
                HostStatus {
                    host: k.host.clone(),
                    port: k.port,
                    path: k.path.clone(),
                    candidates: e.candidates.len(),
                    alive: e.candidates.iter().filter(|c| c.ok).count(),
                    best_ms: e
                        .candidates
                        .iter()
                        .filter(|c| c.ok)
                        .map(|c| c.latency_ms)
                        .min(),
                    // 内置通用目标条目常驻（规则加入后仍保留），始终标注
                    generic: *k == generic_key,
                    ranked,
                }
            })
            .collect();
        hosts.sort_by(|a, b| (&a.host, a.port, &a.path).cmp(&(&b.host, b.port, &b.path)));
        let total = hosts.iter().map(|h| h.candidates).sum();
        let alive = hosts.iter().map(|h| h.alive).sum();
        let job = self.job.lock().unwrap().clone();
        let progress = self.progress.lock().unwrap().clone();
        let mut failure_reasons: Vec<(String, usize)> = self
            .failures
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        failure_reasons.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        failure_reasons.truncate(3);
        let now = unix_now();
        let last_refresh_unix = *self.last_refresh_unix.lock().unwrap();
        let last_revalidate_unix = *self.last_revalidate_unix.lock().unwrap();
        let last_health_unix = *self.last_health_unix.lock().unwrap();
        let done = self.last_done.lock().unwrap().clone();
        let countdown = |last: Option<u64>, interval: u64| {
            last.map(|t| interval.saturating_sub(now.saturating_sub(t)))
        };
        PoolStatus {
            enabled: self.pool_cfg.enabled,
            busy: self.busy.load(Ordering::Relaxed),
            stage: self.stage.lock().unwrap().clone(),
            hosts,
            total_candidates: total,
            alive_candidates: alive,
            last_refresh: last_refresh_unix.and_then(fmt_unix),
            next_refresh_in_secs: countdown(last_refresh_unix, self.pool_cfg.refresh_secs),
            refresh: job.refresh.clone(),
            last_revalidate: last_revalidate_unix.and_then(fmt_unix),
            next_revalidate_in_secs: countdown(last_revalidate_unix, self.pool_cfg.revalidate_secs),
            revalidate: job.revalidate.clone(),
            last_health: last_health_unix.and_then(fmt_unix),
            next_health_in_secs: countdown(last_health_unix, self.pool_cfg.health_secs),
            health: job.health.clone(),
            progress,
            failure_reasons,
            budget_used: self.budget_used.load(Ordering::Relaxed),
            budget_limit: self.budget_limit,
            generic_mode,
            job_seq: self.job_seq.load(Ordering::Relaxed),
            last_done: done.as_ref().map(|(_, s)| s.clone()),
            last_done_seq: done.as_ref().map(|(seq, _)| *seq).unwrap_or(0),
        }
    }

    /// 把状态写入引擎快照（GUI 渲染数据源）。
    pub fn publish(&self) {
        self.state.set_pool_status(self.status());
    }

    /// 高频进度阶段使用：距上次发布不足 150ms 时跳过，避免逐任务聚合状态。
    fn publish_throttled(&self) {
        let now = Instant::now();
        if let Ok(mut last) = self.last_publish.lock() {
            if let Some(t) = *last
                && now.duration_since(t) < PUBLISH_MIN_INTERVAL
            {
                return;
            }
            *last = Some(now);
        }
        self.publish();
    }

    fn set_stage(&self, stage: impl Into<String>) {
        *self.stage.lock().unwrap() = stage.into();
    }

    fn budget_left(&self) -> u64 {
        self.budget_limit
            .saturating_sub(self.budget_used.load(Ordering::Relaxed))
    }

    fn add_budget(&self, bytes: u64) {
        self.budget_used.fetch_add(bytes, Ordering::Relaxed);
    }

    /// 一条 `cf` 规则的池内候选选择。
    ///
    /// 手写候选优先且按轮换顺序使用；池关闭 / 无可用候选时返回 `None`，
    /// 调用方直接回退上游链。
    pub fn pick(&self, rule: &RouteRule) -> Option<IpAddr> {
        if !rule.candidates.is_empty() {
            let ips: Vec<IpAddr> = rule
                .candidates
                .iter()
                .filter_map(|s| s.trim().parse().ok())
                .collect();
            if !ips.is_empty() {
                let n = self.manual_cursor.fetch_add(1, Ordering::Relaxed) as usize;
                return ips.get(n % ips.len()).copied();
            }
        }
        if !self.pool_cfg.enabled {
            return None;
        }
        let key = HostKey::from_rule(rule);
        let mut data = self.data.write().ok()?;
        let entry = data.get_mut(&key)?;
        let mut usable: Vec<usize> = entry
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.ok && c.suspect < 2)
            .filter(|(_, c)| {
                self.pool_cfg.max_latency_ms == 0 || c.latency_ms <= self.pool_cfg.max_latency_ms
            })
            .map(|(i, _)| i)
            .collect();
        if usable.is_empty() {
            // 绝对门槛把候选全滤掉时退化为“有可用即用”，避免池被阈值饿死。
            usable = entry
                .candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| c.ok && c.suspect < 2)
                .map(|(i, _)| i)
                .collect();
        }
        if usable.is_empty() {
            return None;
        }
        match rule.strategy.unwrap_or(self.pool_cfg.strategy) {
            RouteStrategy::Throughput => usable.sort_by(|&a, &b| {
                let (ca, cb) = (&entry.candidates[a], &entry.candidates[b]);
                cb.throughput_bps
                    .unwrap_or(0)
                    .cmp(&ca.throughput_bps.unwrap_or(0))
                    .then(ca.latency_ms.cmp(&cb.latency_ms))
            }),
            _ => usable.sort_by_key(|&i| entry.candidates[i].latency_ms),
        }
        let k = self.pool_cfg.rotate_candidates.min(usable.len()).max(1);
        let chosen = usable[entry.cursor % k];
        entry.cursor = entry.cursor.wrapping_add(1);
        entry.candidates.get(chosen).map(|c| c.ip)
    }

    /// 候选拨号失败：标记不健康并触发一次惰性复验。
    pub fn note_dial_failure(self: &Arc<Self>, rule: &RouteRule, ip: IpAddr) {
        let key = HostKey::from_rule(rule);
        {
            let mut data = self.data.write().unwrap();
            if let Some(entry) = data.get_mut(&key)
                && let Some(c) = entry.candidates.iter_mut().find(|c| c.ip == ip)
            {
                c.ok = false;
                c.suspect = c.suspect.saturating_add(1);
                c.checked_at = Some(unix_now());
            }
        }
        self.ensure_host(rule);
        self.publish();
    }

    /// 惰性验证：首次命中某 host 时先回落上游，后台补验证（single-flight）。
    pub fn ensure_host(self: &Arc<Self>, rule: &RouteRule) {
        if !self.pool_cfg.enabled || rule.host.contains('*') {
            return;
        }
        let key = HostKey::from_rule(rule);
        if self
            .data
            .read()
            .unwrap()
            .get(&key)
            .is_some_and(|e| e.candidates.iter().any(|c| c.ok))
        {
            return;
        }
        if !self.in_flight.lock().unwrap().insert(key.clone()) {
            return;
        }
        // 惰性验证与调度任务共享预算窗口：进行中标记用于避免窗口重置打断它
        self.lazy_active.fetch_add(1, Ordering::Relaxed);
        let this = self.clone();
        let rule = rule.clone();
        tokio::spawn(async move {
            let _lazy = LazyGuard { pool: this.clone() };
            let _guard = InFlightGuard {
                pool: this.clone(),
                key,
            };
            this.validate_single(&rule).await;
            this.save();
            this.publish();
        });
    }

    async fn validate_single(self: &Arc<Self>, rule: &RouteRule) {
        if self.budget_left() == 0 {
            return;
        }
        // 调度任务运行中时不抢占阶段文案与进度，避免两处状态互相覆盖
        let own_stage = !self.busy.load(Ordering::Relaxed);
        if own_stage {
            self.set_stage(format!("补验证 {}", rule.host));
            self.publish();
        }
        let key = HostKey::from_rule(rule);
        let mut ips: Vec<IpAddr> = self
            .data
            .read()
            .unwrap()
            .get(&key)
            .map(|e| e.candidates.iter().map(|c| c.ip).collect())
            .unwrap_or_default();
        if ips.is_empty() {
            ips = self.known_ips.read().unwrap().clone();
        }
        if ips.is_empty() {
            ips = self.collect_preferred(false).await;
        }
        if ips.is_empty() {
            if own_stage {
                self.set_stage("空闲");
            }
            return;
        }
        let target = ProbeTarget {
            key: key.clone(),
            host: rule.host.clone(),
            port: rule.port.unwrap_or(443),
            path: normalize_path(&rule.test_path),
        };
        let limit = (self.pool_cfg.max_candidates * 2).max(1);
        let chosen = select_probe_ips(&ips, &[], limit);
        let candidates = self.probe_target(&target, &chosen, false, false).await;
        if !candidates.is_empty() {
            self.data.write().unwrap().insert(
                key,
                HostEntry {
                    candidates,
                    cursor: 0,
                },
            );
            self.state.log(
                LogLevel::Info,
                format!("CF 池：{} 补验证完成", target.key.label()),
            );
        }
        if own_stage {
            self.set_stage("空闲");
        }
        self.publish();
    }

    // ---------- 采集 ----------

    /// 采集优先源候选（cleanip → seed → dns），保持优先级顺序并跨源去重；
    /// `track` 为 true 时同步写入任务进度（仅调度任务使用）。
    async fn collect_preferred(self: &Arc<Self>, track: bool) -> Vec<IpAddr> {
        let mut out: Vec<IpAddr> = Vec::new();
        let mut seen: HashSet<IpAddr> = HashSet::new();
        let sources = &self.pool_cfg.sources;
        let can_set_stage = track || !self.busy.load(Ordering::Relaxed);

        if sources.iter().any(|s| s == "cleanip") {
            if can_set_stage {
                self.set_stage("采集：cleanip");
            }
            let found = self.cleanip_candidates().await;
            extend_unique(&mut out, &mut seen, found);
            if track {
                self.update_progress(|p| p.collected_cleanip = out.len());
                self.publish();
            }
        }
        if sources.iter().any(|s| s == "seed") {
            if can_set_stage {
                self.set_stage("采集：系统 DNS");
            }
            let mut handles = Vec::with_capacity(SEED_DOMAINS.len());
            for domain in SEED_DOMAINS {
                let domain = domain.to_string();
                handles.push(tokio::task::spawn_blocking(move || dns_lookup(&domain)));
            }
            let before = out.len();
            for h in handles {
                if let Ok(found) = h.await {
                    extend_unique(&mut out, &mut seen, found);
                }
            }
            if track {
                self.update_progress(|p| p.collected_seed = out.len() - before);
                self.publish();
            }
        }
        if sources.iter().any(|s| s == "dns") {
            if can_set_stage {
                self.set_stage("采集：DoH");
            }
            let gateway = self.gateway.clone();
            let sem = Arc::new(Semaphore::new(DOH_CONCURRENCY));
            let mut tasks: JoinSet<Option<(Vec<IpAddr>, u64)>> = JoinSet::new();
            for domain in SEED_DOMAINS {
                if self.budget_left() == 0 {
                    break;
                }
                let domain = domain.to_string();
                let gateway = gateway.clone();
                let sem = sem.clone();
                tasks.spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return None;
                    };
                    let fut = tokio::task::spawn_blocking(move || doh_lookup(&domain, &gateway));
                    match tokio::time::timeout(DOH_DOMAIN_TIMEOUT, fut).await {
                        Ok(Ok(Ok((found, bytes)))) => Some((found, bytes)),
                        _ => None,
                    }
                });
            }
            let before = out.len();
            while let Some(res) = tasks.join_next().await {
                if let Ok(Some((found, bytes))) = res {
                    self.add_budget(bytes);
                    extend_unique(&mut out, &mut seen, found);
                }
            }
            if track {
                self.update_progress(|p| p.collected_dns = out.len() - before);
                self.publish();
            }
        }
        self.state.log(
            LogLevel::Info,
            format!("CF 池：优先源采集到 {} 个候选 IP", out.len()),
        );
        out
    }

    /// 抽样官方网段候选（仅 `range` 源，作为优先源不足时的兜底）。
    async fn collect_range_sample(self: &Arc<Self>, track: bool) -> Vec<IpAddr> {
        if !self.pool_cfg.sources.iter().any(|s| s == "range") {
            return Vec::new();
        }
        let can_set_stage = track || !self.busy.load(Ordering::Relaxed);
        if can_set_stage {
            self.set_stage("采集：网段抽样");
        }
        let mut rng = seed_rng();
        let mut ips = sample_cf_ips(self.pool_cfg.scan_sample as usize, &mut rng);
        ips.sort_by_key(|ip| ip.to_string());
        if track {
            self.update_progress(|p| p.collected_range = ips.len());
            self.publish();
        }
        self.state.log(
            LogLevel::Info,
            format!("CF 池：网段抽样 {} 个候选 IP", ips.len()),
        );
        ips
    }

    /// 获取 cleanip 候选：10 分钟内复用内存缓存；拉取失败沿用上次成功列表。
    async fn cleanip_candidates(self: &Arc<Self>) -> Vec<IpAddr> {
        let now = unix_now();
        {
            let cache = self.cleanip_cache.lock().unwrap();
            if let Some((at, ips)) = cache.as_ref()
                && cleanip_cache_fresh(*at, now)
            {
                return ips.clone();
            }
        }
        let url = self
            .pool_cfg
            .cleanip_url
            .clone()
            .unwrap_or_else(|| CLEANIP_URL.to_string());
        let gateway = self.gateway.clone();
        let result = tokio::task::spawn_blocking(move || cleanip_fetch(&url, &gateway)).await;
        let err = match result {
            Ok(Ok((ips, bytes))) => {
                self.add_budget(bytes);
                *self.cleanip_cache.lock().unwrap() = Some((now, ips.clone()));
                self.state.log(
                    LogLevel::Info,
                    format!("CF 池：cleanip 列表 {} 个候选 IP", ips.len()),
                );
                return ips;
            }
            Ok(Err(e)) => e,
            Err(e) => format!("任务异常: {e}"),
        };
        self.state
            .log(LogLevel::Warn, format!("CF 池：cleanip 拉取失败: {err}"));
        let stale = self
            .cleanip_cache
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, ips)| ips.clone());
        match stale {
            Some(ips) => {
                self.state.log(
                    LogLevel::Warn,
                    format!("CF 池：cleanip 沿用上次缓存 {} 个候选 IP", ips.len()),
                );
                ips
            }
            None => Vec::new(),
        }
    }

    /// 就地更新任务进度并保持锁区间最小。
    fn update_progress(&self, f: impl FnOnce(&mut JobProgress)) {
        if let Ok(mut p) = self.progress.lock() {
            f(&mut p);
        }
    }

    // ---------- 探测 ----------

    /// TCP 粗筛：滚动并发（信号量 + 异步 connect），存活结果按输入顺序回填；
    /// `reset` 为 true 时重置粗筛计数，否则累计（优先源 + 网段抽样两批）。
    async fn prefilter(self: &Arc<Self>, ips: &[IpAddr], port: u16, reset: bool) -> Vec<IpAddr> {
        self.set_stage("TCP 粗筛");
        let timeout = Duration::from_millis(800);
        let concurrency = self.pool_cfg.scan_concurrency.max(1) as usize;
        self.update_progress(|p| {
            if reset {
                p.scanned_total = ips.len();
                p.scanned_done = 0;
                p.scanned_alive = 0;
            } else {
                p.scanned_total = p.scanned_total.saturating_add(ips.len());
            }
        });
        self.publish();
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut tasks: JoinSet<(usize, bool)> = JoinSet::new();
        for (idx, ip) in ips.iter().enumerate() {
            let ip = *ip;
            let sem = sem.clone();
            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return (idx, false);
                };
                let alive = tokio::time::timeout(
                    timeout,
                    tokio::net::TcpStream::connect(SocketAddr::new(ip, port)),
                )
                .await
                .map(|r| r.is_ok())
                .unwrap_or(false);
                (idx, alive)
            });
        }
        let mut alive_flags = vec![false; ips.len()];
        while let Some(res) = tasks.join_next().await {
            let Ok((idx, alive)) = res else {
                continue;
            };
            if idx < alive_flags.len() {
                alive_flags[idx] = alive;
            }
            self.update_progress(|p| {
                p.scanned_done = p.scanned_done.saturating_add(1);
                if alive {
                    p.scanned_alive = p.scanned_alive.saturating_add(1);
                }
            });
            self.publish_throttled();
        }
        let alive: Vec<IpAddr> = ips
            .iter()
            .zip(alive_flags)
            .filter_map(|(ip, ok)| ok.then_some(*ip))
            .collect();
        self.state.log(
            LogLevel::Info,
            format!(
                "CF 池：TCP 粗筛 {}/{} 可用（端口 {port}）",
                alive.len(),
                ips.len()
            ),
        );
        alive
    }

    /// 探测给定候选（调用方已按优先级选好），滚动并发执行 TLS/HTTP 验证。
    async fn probe_target(
        self: &Arc<Self>,
        target: &ProbeTarget,
        chosen: &[IpAddr],
        measure_throughput: bool,
        track: bool,
    ) -> Vec<Candidate> {
        let timeout = Duration::from_secs(self.pool_cfg.probe_timeout_secs.max(1));
        let concurrency = self.pool_cfg.probe_concurrency.max(1) as usize;
        let read_cap = if measure_throughput {
            Some(self.pool_cfg.throughput_bytes)
        } else {
            None
        };
        let mut out = Vec::new();
        if track {
            let n = chosen.len();
            self.update_progress(|p| p.probes_total = p.probes_total.saturating_add(n));
            self.publish();
        }
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut tasks: JoinSet<Result<ProbeOk, String>> = JoinSet::new();
        for ip in chosen {
            if self.budget_left() == 0 {
                break;
            }
            let spec = ProbeSpec {
                ip: *ip,
                host: target.host.clone(),
                port: target.port,
                path: target.path.clone(),
                timeout,
                read_cap,
            };
            let budget = self.budget_used.clone();
            let sem = sem.clone();
            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return Err("并发许可已关闭".to_string());
                };
                match tokio::task::spawn_blocking(move || probe_https(spec, &budget)).await {
                    Ok(r) => r,
                    Err(_) => Err("探测任务异常".to_string()),
                }
            });
        }
        while let Some(res) = tasks.join_next().await {
            let mut ok_n = 0usize;
            match res {
                Ok(Ok(ok)) => {
                    ok_n = 1;
                    out.push(Candidate {
                        ip: ok.ip,
                        latency_ms: ok.latency_ms,
                        throughput_bps: ok.throughput_bps,
                        ok: true,
                        checked_at: Some(unix_now()),
                        suspect: 0,
                    });
                }
                // 失败原因归一化聚合：UI 据此解释「为什么没有候选」
                Ok(Err(e)) => self.note_failure(&e, track),
                Err(_) => self.note_failure("探测任务异常", track),
            }
            if track {
                self.update_progress(|p| {
                    p.probes_done = p.probes_done.saturating_add(1);
                    p.probes_ok = p.probes_ok.saturating_add(ok_n);
                });
                self.publish_throttled();
            }
        }
        rank(&mut out, RouteStrategy::Latency);
        out.truncate(self.pool_cfg.max_candidates);
        out
    }

    /// 记录一次归一化后的探测失败原因（非跟踪任务不写入，避免污染当前进度）。
    fn note_failure(&self, err: &str, track: bool) {
        if !track {
            return;
        }
        let key = classify_probe_error(err);
        if let Ok(mut m) = self.failures.lock() {
            *m.entry(key).or_insert(0) += 1;
        }
    }

    // ---------- 刷新 / 复验 ----------

    pub async fn full_refresh(self: &Arc<Self>) {
        if !self.pool_cfg.enabled {
            self.publish();
            return;
        }
        let budget_start = self.begin_job("全量刷新");
        let started = Instant::now();
        let targets = self.probe_targets();
        let mut error = None;
        let mut scanned = 0usize;
        if !targets.is_empty() {
            let port = targets.first().map(|t| t.port).unwrap_or(443);
            let preferred = self.collect_preferred(true).await;
            *self.known_ips.write().unwrap() = preferred.clone();
            let need = (self.pool_cfg.max_candidates * 2).max(1);
            let mut alive_pref = Vec::new();
            if !preferred.is_empty() {
                alive_pref = self.prefilter(&preferred, port, true).await;
            }
            let mut alive_range = Vec::new();
            let mut collected = preferred.len();
            if alive_pref.len() >= need {
                self.state.log(
                    LogLevel::Info,
                    format!(
                        "CF 池：优先源存活 {} ≥ 需要 {}，跳过网段抽样",
                        alive_pref.len(),
                        need
                    ),
                );
            } else {
                let seen: HashSet<IpAddr> = preferred.iter().copied().collect();
                let range: Vec<IpAddr> = self
                    .collect_range_sample(true)
                    .await
                    .into_iter()
                    .filter(|ip| !seen.contains(ip))
                    .collect();
                collected += range.len();
                if !range.is_empty() {
                    alive_range = self.prefilter(&range, port, false).await;
                }
            }
            scanned = collected;
            if collected == 0 {
                error = Some("未采集到候选 IP".to_string());
            } else if alive_pref.is_empty() && alive_range.is_empty() {
                error = Some("TCP 粗筛无可用 IP".to_string());
            } else {
                let chosen = select_probe_ips(&alive_pref, &alive_range, need);
                let mut matrix = HashMap::new();
                for target in &targets {
                    self.set_stage(format!("验证 {}", target.host));
                    self.publish();
                    let candidates = self.probe_target(target, &chosen, false, true).await;
                    let mut entry = HostEntry {
                        candidates,
                        cursor: 0,
                    };
                    entry.candidates.sort_by_key(|c| c.latency_ms);
                    matrix.insert(target.key.clone(), entry);
                }
                self.measure_throughput(&targets, &mut matrix).await;
                // 探测全挂时不能静默成功：给出目标、尝试数与主要失败原因
                if matrix.values().all(|e| e.candidates.is_empty()) {
                    let attempted = self.progress.lock().map(|p| p.probes_done).unwrap_or(0);
                    let attempted = if attempted > 0 {
                        attempted
                    } else {
                        chosen.len()
                    };
                    error = Some(self.empty_probe_error(&targets, attempted));
                }
                let mut data = self.data.write().unwrap();
                for (key, entry) in matrix {
                    let merged = merge_entries(data.get(&key), entry, self.pool_cfg.max_candidates);
                    data.insert(key, merged);
                }
                drop(data);
            }
        }
        self.finish_job(Which::Refresh, started, scanned, error, budget_start)
            .await;
    }

    async fn revalidate(self: &Arc<Self>, top_only: bool) {
        if !self.pool_cfg.enabled {
            self.publish();
            return;
        }
        let which = if top_only {
            Which::Health
        } else {
            Which::Revalidate
        };
        let budget_start = self.begin_job(JobKind::of(which).label());
        let started = Instant::now();
        let mut error = None;
        let mut rescanned = 0usize;
        let targets = self.probe_targets();
        for target in &targets {
            self.set_stage(format!("复验 {}", target.host));
            self.publish();
            let ips: Vec<IpAddr> = {
                let data = self.data.read().unwrap();
                let Some(entry) = data.get(&target.key) else {
                    continue;
                };
                let mut ips: Vec<IpAddr> = entry
                    .candidates
                    .iter()
                    .filter(|c| c.ok)
                    .map(|c| c.ip)
                    .collect();
                if top_only {
                    ips.truncate(2);
                }
                ips
            };
            if ips.is_empty() {
                continue;
            }
            rescanned += ips.len();
            let limit = (self.pool_cfg.max_candidates * 2).max(1);
            let chosen = select_probe_ips(&ips, &[], limit);
            let candidates = self.probe_target(target, &chosen, top_only, true).await;
            if candidates.is_empty() {
                if top_only {
                    // 健康检查失败不直接清空，交由下一轮刷新处理
                    continue;
                }
                error = Some(format!("{} 复验无可用候选", target.host));
                continue;
            }
            let mut data = self.data.write().unwrap();
            if let Some(entry) = data.get_mut(&target.key) {
                entry.candidates = merge_entries(
                    Some(entry),
                    HostEntry {
                        candidates,
                        cursor: entry.cursor,
                    },
                    self.pool_cfg.max_candidates,
                )
                .candidates;
            }
        }
        self.finish_job(which, started, rescanned, error, budget_start)
            .await;
    }

    async fn measure_throughput(
        self: &Arc<Self>,
        targets: &[ProbeTarget],
        matrix: &mut HashMap<HostKey, HostEntry>,
    ) {
        let Some(target) = targets.first() else {
            return;
        };
        // 每个 IP 取跨 host 的最小延迟，按 (延迟, IP) 排序后取前 N 个做吞吐采样
        let mut latency_by_ip: HashMap<IpAddr, u64> = HashMap::new();
        for entry in matrix.values() {
            for c in entry.candidates.iter().filter(|c| c.ok) {
                let e = latency_by_ip.entry(c.ip).or_insert(u64::MAX);
                *e = (*e).min(c.latency_ms);
            }
        }
        let mut ranked: Vec<(u64, IpAddr)> =
            latency_by_ip.into_iter().map(|(ip, ms)| (ms, ip)).collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.to_string().cmp(&b.1.to_string()))
        });
        ranked.truncate(self.pool_cfg.throughput_top_n);
        let ips: Vec<IpAddr> = ranked.into_iter().map(|(_, ip)| ip).collect();
        if ips.is_empty() {
            return;
        }
        self.set_stage("吞吐采样");
        let total = ips.len();
        self.update_progress(|p| p.throughput_total = total);
        self.publish();
        let timeout = Duration::from_secs(self.pool_cfg.probe_timeout_secs.max(1));
        let per_cap = self.pool_cfg.throughput_bytes;
        let concurrency = 4usize.min(total.max(1));
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut tasks: JoinSet<Option<(IpAddr, u64)>> = JoinSet::new();
        // 预算预检按在途预留：每个已派发但未完成的探测先占 per_cap 额度
        let mut reserved = 0u64;
        for ip in ips {
            if self
                .budget_used
                .load(Ordering::Relaxed)
                .saturating_add(reserved)
                .saturating_add(per_cap)
                > self.budget_limit
            {
                self.state
                    .log(LogLevel::Warn, "CF 池：预算耗尽，提前结束吞吐采样");
                break;
            }
            reserved = reserved.saturating_add(per_cap);
            let sem = sem.clone();
            let spec = ProbeSpec {
                ip,
                host: target.host.clone(),
                port: target.port,
                path: target.path.clone(),
                timeout,
                read_cap: Some(per_cap),
            };
            let budget = self.budget_used.clone();
            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return None;
                };
                let r = tokio::task::spawn_blocking(move || probe_https(spec, &budget)).await;
                match r {
                    Ok(Ok(ok)) => ok.throughput_bps.map(|bps| (ok.ip, bps)),
                    _ => None,
                }
            });
        }
        while let Some(res) = tasks.join_next().await {
            self.update_progress(|p| p.throughput_done = p.throughput_done.saturating_add(1));
            self.publish_throttled();
            let Ok(Some((ip, bps))) = res else {
                continue;
            };
            for entry in matrix.values_mut() {
                for c in entry.candidates.iter_mut().filter(|c| c.ip == ip) {
                    c.throughput_bps = Some(bps);
                }
            }
        }
    }

    /// 开始一轮任务：重置进度/失败聚合，并在没有并发惰性验证时重置预算窗口。
    /// 返回任务起始的预算读数，收尾时用差值作为本轮流量（不受并发消耗干扰）。
    fn begin_job(&self, stage: &str) -> u64 {
        self.busy.store(true, Ordering::Relaxed);
        self.set_stage(stage);
        *self.progress.lock().unwrap() = JobProgress::default();
        *self.last_publish.lock().unwrap() = None;
        self.failures.lock().unwrap().clear();
        if self.lazy_active.load(Ordering::Relaxed) == 0 {
            self.budget_used.store(0, Ordering::Relaxed);
        }
        self.publish();
        self.budget_used.load(Ordering::Relaxed)
    }

    async fn finish_job(
        self: &Arc<Self>,
        which: Which,
        started: Instant,
        scanned: usize,
        error: Option<String>,
        budget_start: u64,
    ) {
        let elapsed = started.elapsed().as_millis() as u64;
        let bytes = self
            .budget_used
            .load(Ordering::Relaxed)
            .saturating_sub(budget_start);
        let alive = self.status().alive_candidates;
        let now = unix_now();
        {
            let mut job = self.job.lock().unwrap();
            let slot = job.slot_mut(which);
            slot.bytes = bytes;
            slot.elapsed_ms = elapsed;
            slot.scanned = scanned;
            slot.error = error.clone();
            slot.last_at = fmt_unix(now);
        }
        match which {
            Which::Refresh => {
                *self.last_refresh_unix.lock().unwrap() = Some(now);
                self.save();
            }
            Which::Revalidate => {
                *self.last_revalidate_unix.lock().unwrap() = Some(now);
                self.save();
            }
            Which::Health => {
                *self.last_health_unix.lock().unwrap() = Some(now);
            }
        }
        let kind = JobKind::of(which);
        let summary = match &error {
            Some(e) => format!("CF 池{}失败：{e}", kind.label()),
            None => format!(
                "CF 池{}完成：扫描 {scanned} · 存活 {alive} · 耗时 {:.1}s",
                kind.label(),
                elapsed as f64 / 1000.0
            ),
        };
        let seq = self.job_seq.fetch_add(1, Ordering::Relaxed) + 1;
        // 健康检查周期短（默认 10 分钟），不弹完成提示；刷新/复验给出摘要
        if !matches!(which, Which::Health) {
            *self.last_done.lock().unwrap() = Some((seq, summary.clone()));
        }
        self.busy.store(false, Ordering::Relaxed);
        self.set_stage("空闲");
        match &error {
            Some(_) => self.state.log(
                LogLevel::Warn,
                format!("{summary}（{elapsed} ms，{bytes} B）"),
            ),
            None => self.state.log(
                LogLevel::Info,
                format!("{summary}（{elapsed} ms，{bytes} B）"),
            ),
        }
        self.publish();
    }

    /// 目标探测全失败时的错误摘要（含主要失败原因）。
    fn empty_probe_error(&self, targets: &[ProbeTarget], tried: usize) -> String {
        let mut reasons: Vec<(String, usize)> = self
            .failures
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), *v)).collect())
            .unwrap_or_default();
        reasons.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let top = reasons.first().map(|(k, n)| (k.as_str(), *n));
        let host = targets
            .first()
            .map(|t| t.host.clone())
            .unwrap_or_else(|| "目标".into());
        empty_probe_error_text(targets.len(), &host, tried, top)
    }

    fn probe_targets(&self) -> Vec<ProbeTarget> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in self
            .rules
            .iter()
            .filter(|r| r.enabled && r.action == RouteAction::Cf && !r.host.contains('*'))
        {
            let key = HostKey::from_rule(r);
            if !seen.insert(key.clone()) {
                continue;
            }
            out.push(ProbeTarget {
                key,
                host: r.host.clone(),
                port: r.port.unwrap_or(443),
                path: normalize_path(&r.test_path),
            });
            if out.len() >= self.pool_cfg.max_hosts {
                break;
            }
        }
        // 无具体规则时回退通用目标：池照常自动采集/验证，UI 展示延迟与候选
        if out.is_empty() && self.pool_cfg.enabled {
            out.push(generic_target());
        }
        out
    }

    // ---------- 持久化 ----------

    fn save(&self) {
        let Some(path) = &self.pool_path else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let data = self.data.read().unwrap();
        let hosts: Vec<PersistedHost> = data
            .iter()
            .map(|(k, e)| PersistedHost {
                host: k.host.clone(),
                port: k.port,
                path: k.path.clone(),
                candidates: e
                    .candidates
                    .iter()
                    .map(|c| PersistedCandidate {
                        ip: c.ip.to_string(),
                        latency_ms: c.latency_ms,
                        throughput_bps: c.throughput_bps,
                        ok: c.ok,
                        checked_at: c.checked_at,
                    })
                    .collect(),
            })
            .collect();
        let doc = Persisted {
            schema: POOL_SCHEMA,
            updated_at: unix_now(),
            hosts,
        };
        let Ok(text) = serde_json::to_string_pretty(&doc) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    // ---------- 调度 ----------

    fn due(&self, now: u64, which: Which) -> bool {
        let (last, interval) = match which {
            Which::Refresh => (
                *self.last_refresh_unix.lock().unwrap(),
                self.pool_cfg.refresh_secs,
            ),
            Which::Revalidate => (
                *self.last_revalidate_unix.lock().unwrap(),
                self.pool_cfg.revalidate_secs,
            ),
            Which::Health => (
                *self.last_health_unix.lock().unwrap(),
                self.pool_cfg.health_secs,
            ),
        };
        last.is_none_or(|t| now.saturating_sub(t) >= interval)
    }

    fn secs_until_next(&self, now: u64) -> u64 {
        let last_refresh = *self.last_refresh_unix.lock().unwrap();
        let last_reval = *self.last_revalidate_unix.lock().unwrap();
        let last_health = *self.last_health_unix.lock().unwrap();
        let candidates = [
            (last_refresh, self.pool_cfg.refresh_secs),
            (last_reval, self.pool_cfg.revalidate_secs),
            (last_health, self.pool_cfg.health_secs),
        ];
        candidates
            .into_iter()
            .filter_map(|(last, interval)| {
                last.map(|t| interval.saturating_sub(now.saturating_sub(t)))
            })
            .min()
            .unwrap_or(5)
            .max(5)
    }
}

#[derive(Debug)]
struct ProbeTarget {
    key: HostKey,
    host: String,
    port: u16,
    path: String,
}

/// 通用池目标：CF 托管的官方 ping 端点，用于无规则时验证边缘 IP。
fn generic_target() -> ProbeTarget {
    ProbeTarget {
        key: generic_target_key(),
        host: GENERIC_HOST.to_string(),
        port: GENERIC_PORT,
        path: GENERIC_PATH.to_string(),
    }
}

fn generic_target_key() -> HostKey {
    HostKey {
        host: GENERIC_HOST.to_string(),
        port: GENERIC_PORT,
        path: GENERIC_PATH.to_string(),
    }
}

/// 探测失败原因归一化：取冒号前的类型前缀；HTTP 保留完整状态码
/// （403/429 语义不同，不能合并）。
fn classify_probe_error(err: &str) -> String {
    let trimmed = err.trim();
    if trimmed.starts_with("HTTP ") {
        return trimmed.to_string();
    }
    trimmed
        .split(':')
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

/// 「探测全失败」的错误摘要（纯函数，便于单测）。
fn empty_probe_error_text(
    targets: usize,
    host: &str,
    tried: usize,
    top: Option<(&str, usize)>,
) -> String {
    let scope = if targets > 1 {
        format!("{targets} 个目标")
    } else {
        host.to_string()
    };
    let mut msg = format!("{scope} 验证失败：尝试 {tried} 个 IP 全部失败");
    if let Some((reason, n)) = top {
        msg.push_str(&format!("（主要原因：{reason} ×{n}）"));
    }
    msg
}

#[derive(Clone, Copy)]
enum Which {
    Refresh,
    Revalidate,
    Health,
}

/// 调度循环：启动即按「过期则刷新」运行，之后按刷新/复验/健康周期触发。
pub async fn run(
    pool: Arc<PoolRuntime>,
    mut stop: watch::Receiver<bool>,
    mut manual: mpsc::UnboundedReceiver<()>,
) {
    // 通用池首轮构建：池文件可能存在（上次刷新时间较新）却缺少通用目标条目，
    // 此时不能等满一个刷新周期，启动即补一轮（失败也只在下次周期重试，不循环）。
    if pool.is_generic_mode() {
        pool.state.log(
            LogLevel::Info,
            format!("CF 池：未配置 cf 规则，使用通用池（内置 {GENERIC_HOST}）"),
        );
    }
    if pool.needs_bootstrap() {
        *pool.last_refresh_unix.lock().unwrap() = None;
    }
    let mut publisher = tokio::time::interval(Duration::from_secs(2));
    publisher.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if *stop.borrow() {
            break;
        }
        pool.publish();
        if !pool.has_work() {
            tokio::select! {
                _ = stop.changed() => break,
                _ = publisher.tick() => continue,
                Some(()) = manual.recv() => continue,
            }
        }
        let now = unix_now();
        if pool.due(now, Which::Refresh) {
            pool.full_refresh().await;
            continue;
        }
        if pool.due(now, Which::Revalidate) {
            pool.revalidate(false).await;
            continue;
        }
        if pool.due(now, Which::Health) {
            pool.revalidate(true).await;
            continue;
        }
        let wait = pool.secs_until_next(now);
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
            _ = publisher.tick() => {}
            msg = manual.recv() => {
                match msg {
                    Some(()) => {
                        // 手动刷新与定时刷新共享预算与并发闸门
                        pool.full_refresh().await;
                    }
                    None => break,
                }
            }
        }
    }
    pool.set_stage("已停止");
    pool.publish();
    pool.state.log(LogLevel::Info, "CF 池调度已退出");
}

// ---------- 纯函数 / 阻塞探测 ----------

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fmt_unix(secs: u64) -> Option<String> {
    let dt = chrono::DateTime::from_timestamp(secs as i64, 0)?;
    Some(
        dt.with_timezone(&chrono::Local)
            .format("%m-%d %H:%M")
            .to_string(),
    )
}

fn seed_rng() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    nanos | 1
}

fn rand_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn parse_cidr(cidr: &str) -> Option<(u32, u8)> {
    let (base, prefix) = cidr.split_once('/')?;
    let base: Ipv4Addr = base.parse().ok()?;
    let prefix: u8 = prefix.parse().ok()?;
    (prefix <= 32).then_some((u32::from(base), prefix))
}

fn cidr_contains(cidr: &str, ip: u32) -> bool {
    let Some((base, prefix)) = parse_cidr(cidr) else {
        return false;
    };
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    (base & mask) == (ip & mask)
}

pub fn in_cf_ranges(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let n = u32::from(v4);
            CF_V4_CIDRS.iter().any(|c| cidr_contains(c, n))
        }
        IpAddr::V6(_) => false,
    }
}

fn sample_cf_ips(count: usize, rng: &mut u64) -> Vec<IpAddr> {
    if CF_V4_CIDRS.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let cidr = CF_V4_CIDRS[i % CF_V4_CIDRS.len()];
        let Some((base, prefix)) = parse_cidr(cidr) else {
            continue;
        };
        let host_bits = 32 - prefix as u32;
        let rand = rand_u64(rng) as u32;
        let host = if host_bits >= 32 {
            rand
        } else {
            rand & ((1u32 << host_bits) - 1)
        };
        out.push(IpAddr::V4(Ipv4Addr::from(base | host)));
    }
    out
}

/// 追加去重后的 CF 网段 IPv4（保持加入顺序）。
fn extend_unique(
    out: &mut Vec<IpAddr>,
    seen: &mut HashSet<IpAddr>,
    found: impl IntoIterator<Item = IpAddr>,
) {
    for ip in found {
        if in_cf_ranges(ip) && seen.insert(ip) {
            out.push(ip);
        }
    }
}

/// 从优先源与兜底源存活列表中选择本轮探测候选：优先源保序取前 `limit` 个，
/// 余量由兜底源均匀抽样补足。
fn select_probe_ips(preferred: &[IpAddr], fallback: &[IpAddr], limit: usize) -> Vec<IpAddr> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out: Vec<IpAddr> = preferred.iter().copied().take(limit).collect();
    if out.len() < limit && !fallback.is_empty() {
        out.extend(spread(fallback, limit - out.len()));
    }
    out
}

fn cleanip_cache_fresh(at: u64, now: u64) -> bool {
    now.saturating_sub(at) < CLEANIP_CACHE_TTL_SECS
}

/// 解析 cleanip 文本列表（`IP:port#备注`）：仅保留 CF 官方网段内的 IPv4，
/// 去重后按备注中的第三方延迟（`xxms`）升序（无延迟的排后，同延迟按 IP 串）。
fn parse_cleanip(text: &str) -> Vec<IpAddr> {
    let mut items: Vec<(Option<u64>, IpAddr)> = Vec::new();
    let mut seen: HashSet<IpAddr> = HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (addr, remark) = match line.split_once('#') {
            Some((a, r)) => (a.trim(), r),
            None => (line, ""),
        };
        // IPv6（`[addr]:port`）当前池不支持，跳过
        if addr.starts_with('[') {
            continue;
        }
        let Some((ip_str, _port)) = addr.rsplit_once(':') else {
            continue;
        };
        let Ok(ip) = ip_str.trim().parse::<IpAddr>() else {
            continue;
        };
        if !in_cf_ranges(ip) || !seen.insert(ip) {
            continue;
        }
        items.push((parse_cleanip_latency(remark), ip));
    }
    items.sort_by(|a, b| {
        let ka = a.0.unwrap_or(u64::MAX);
        let kb = b.0.unwrap_or(u64::MAX);
        ka.cmp(&kb)
            .then_with(|| a.1.to_string().cmp(&b.1.to_string()))
    });
    items.into_iter().map(|(_, ip)| ip).collect()
}

/// 从备注（如 `CleanIP优选 | 移动 | 51ms`）提取第三方延迟（毫秒）。
fn parse_cleanip_latency(remark: &str) -> Option<u64> {
    let idx = remark.find("ms")?;
    let digits: String = remark[..idx]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// 拉取 cleanip 列表：直连失败回退网关；仅 HTTP 200 且解析出候选视为成功。
fn cleanip_fetch(url: &str, gateway: &str) -> Result<(Vec<IpAddr>, u64), String> {
    let mut resp = crate::httpc::get_follow_timeout(
        None,
        url,
        "",
        None,
        CLEANIP_CONNECT_TIMEOUT,
        CLEANIP_RW_TIMEOUT,
    );
    if resp.is_err() {
        resp = crate::httpc::get_follow_timeout(
            Some(gateway),
            url,
            "",
            None,
            CLEANIP_CONNECT_TIMEOUT,
            CLEANIP_RW_TIMEOUT,
        );
    }
    let (status, _, body) = resp.map_err(|e| format!("{e:#}"))?;
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let bytes = body.len() as u64;
    let text = String::from_utf8_lossy(&body);
    let ips = parse_cleanip(&text);
    if ips.is_empty() {
        return Err("返回空列表".into());
    }
    Ok((ips, bytes))
}

fn spread(ips: &[IpAddr], limit: usize) -> Vec<IpAddr> {
    if ips.len() <= limit || limit == 0 {
        return ips.iter().copied().take(limit.max(1)).collect();
    }
    (0..limit).map(|i| ips[(i * ips.len()) / limit]).collect()
}

fn rank(cands: &mut [Candidate], strategy: RouteStrategy) {
    match strategy {
        RouteStrategy::Throughput => cands.sort_by(|a, b| {
            b.throughput_bps
                .unwrap_or(0)
                .cmp(&a.throughput_bps.unwrap_or(0))
                .then(a.latency_ms.cmp(&b.latency_ms))
        }),
        _ => cands.sort_by_key(|c| c.latency_ms),
    }
}

fn merge_entries(
    old: Option<&HostEntry>,
    mut fresh: HostEntry,
    max_candidates: usize,
) -> HostEntry {
    let mut seen: HashSet<IpAddr> = HashSet::new();
    fresh.candidates.retain(|c| seen.insert(c.ip));
    if let Some(old) = old {
        for c in &old.candidates {
            if c.ok && !seen.contains(&c.ip) {
                // 旧候选本轮未复验成功时保留（避免瞬时失败把池清空），
                // 但已失败（ok=false）的候选不再保留。
                fresh.candidates.push(c.clone());
                seen.insert(c.ip);
            }
        }
        // 复验/健康检查不重测吞吐：同 IP 新候选缺吞吐时沿用旧值，
        // 避免复验把全量刷新刚采到的吞吐样本抹掉。
        for c in fresh.candidates.iter_mut() {
            if c.throughput_bps.is_none()
                && let Some(prev) = old.candidates.iter().find(|p| p.ip == c.ip)
            {
                c.throughput_bps = prev.throughput_bps;
            }
        }
    }
    fresh.candidates.sort_by_key(|c| c.latency_ms);
    fresh.candidates.truncate(max_candidates);
    fresh
}

fn dns_lookup(host: &str) -> Vec<IpAddr> {
    format!("{host}:443")
        .to_socket_addrs()
        .map(|it| it.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct DohAnswer {
    #[serde(default, rename = "type")]
    kind: u16,
    #[serde(default)]
    data: String,
}

#[derive(Deserialize)]
struct DohResp {
    #[serde(default)]
    answer: Vec<DohAnswer>,
}

fn doh_lookup(host: &str, gateway: &str) -> Result<(Vec<IpAddr>, u64), String> {
    let url = format!("https://cloudflare-dns.com/dns-query?name={host}&type=A");
    let headers = "accept: application/dns-json\r\n";
    let mut resp = crate::httpc::get_follow_timeout(
        None,
        &url,
        headers,
        None,
        DOH_CONNECT_TIMEOUT,
        DOH_RW_TIMEOUT,
    );
    if resp.is_err() {
        resp = crate::httpc::get_follow_timeout(
            Some(gateway),
            &url,
            headers,
            None,
            DOH_CONNECT_TIMEOUT,
            DOH_RW_TIMEOUT,
        );
    }
    let (status, _, body) = resp.map_err(|e| format!("DoH {host} 失败: {e:#}"))?;
    if status != 200 {
        return Err(format!("DoH {host} HTTP {status}"));
    }
    let bytes = body.len() as u64;
    let parsed: DohResp =
        serde_json::from_slice(&body).map_err(|e| format!("DoH JSON 解析失败: {e}"))?;
    let ips = parsed
        .answer
        .into_iter()
        .filter(|a| a.kind == 1)
        .filter_map(|a| a.data.parse::<IpAddr>().ok())
        .collect();
    Ok((ips, bytes))
}

struct ProbeSpec {
    ip: IpAddr,
    host: String,
    port: u16,
    path: String,
    timeout: Duration,
    /// `Some(cap)`：额外读取最多 cap 字节做吞吐采样。
    read_cap: Option<u64>,
}

struct ProbeOk {
    ip: IpAddr,
    latency_ms: u64,
    throughput_bps: Option<u64>,
}

fn probe_https(spec: ProbeSpec, budget: &AtomicU64) -> Result<ProbeOk, String> {
    use std::io::{Read, Write};

    let started = Instant::now();
    let sock = TcpStream::connect_timeout(&SocketAddr::new(spec.ip, spec.port), spec.timeout)
        .map_err(|e| format!("连接失败: {e}"))?;
    sock.set_read_timeout(Some(spec.timeout)).ok();
    sock.set_write_timeout(Some(spec.timeout)).ok();

    let tls = native_tls::TlsConnector::new().map_err(|e| format!("TLS 初始化失败: {e}"))?;
    let mut stream = tls
        .connect(&spec.host, sock)
        .map_err(|e| format!("TLS 握手失败: {e}"))?;
    let authority = if spec.port == 443 {
        spec.host.clone()
    } else {
        format!("{}:{}", spec.host, spec.port)
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: proxyone-cf/1\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        spec.path, authority
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送请求失败: {e}"))?;

    let mut buf = [0u8; 16 * 1024];
    let mut head = Vec::new();
    let head_end = loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("读取响应失败: {e}"))?;
        if n == 0 {
            return Err("连接在响应头之前关闭".into());
        }
        head.extend_from_slice(&buf[..n]);
        budget.fetch_add(n as u64, Ordering::Relaxed);
        if let Some(p) = find(&head, b"\r\n\r\n") {
            break p;
        }
        if head.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    let text = String::from_utf8_lossy(&head[..head_end]);
    let code: u16 = text
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "响应行无状态码".to_string())?;
    if !(200..400).contains(&code) || code == 403 || code == 429 {
        return Err(format!("HTTP {code}"));
    }

    let mut throughput_bps = None;
    if let Some(cap) = spec.read_cap {
        let body_started = Instant::now();
        let mut body_len = 0u64;
        while body_len < cap {
            let n = match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            body_len += n as u64;
            budget.fetch_add(n as u64, Ordering::Relaxed);
            if body_started.elapsed() > spec.timeout {
                break;
            }
        }
        let secs = body_started.elapsed().as_secs_f64().max(0.001);
        if body_len > 0 {
            throughput_bps = Some((body_len as f64 / secs) as u64);
        }
    }

    Ok(ProbeOk {
        ip: spec.ip,
        latency_ms,
        throughput_bps,
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

// ---------- 持久化结构 ----------

#[derive(Serialize, Deserialize)]
struct Persisted {
    schema: u32,
    updated_at: u64,
    #[serde(default)]
    hosts: Vec<PersistedHost>,
}

#[derive(Serialize, Deserialize)]
struct PersistedHost {
    host: String,
    port: u16,
    path: String,
    #[serde(default)]
    candidates: Vec<PersistedCandidate>,
}

#[derive(Serialize, Deserialize)]
struct PersistedCandidate {
    ip: String,
    latency_ms: u64,
    #[serde(default)]
    throughput_bps: Option<u64>,
    ok: bool,
    #[serde(default)]
    checked_at: Option<u64>,
}

fn load_pool(path: &Path) -> (HashMap<HostKey, HostEntry>, Option<u64>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (HashMap::new(), None);
    };
    let Ok(doc) = serde_json::from_str::<Persisted>(&text) else {
        return (HashMap::new(), None);
    };
    if doc.schema != POOL_SCHEMA {
        return (HashMap::new(), None);
    }
    let mut map = HashMap::new();
    for h in doc.hosts {
        let key = HostKey {
            host: h.host.to_ascii_lowercase(),
            port: h.port,
            path: normalize_path(&h.path),
        };
        let candidates: Vec<Candidate> = h
            .candidates
            .into_iter()
            .filter_map(|c| {
                let ip = c.ip.parse::<IpAddr>().ok()?;
                Some(Candidate {
                    ip,
                    latency_ms: c.latency_ms,
                    throughput_bps: c.throughput_bps,
                    ok: c.ok,
                    checked_at: c.checked_at,
                    suspect: 0,
                })
            })
            .collect();
        if !candidates.is_empty() {
            map.insert(
                key,
                HostEntry {
                    candidates,
                    cursor: 0,
                },
            );
        }
    }
    (map, Some(doc.updated_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(host: &str) -> RouteRule {
        RouteRule {
            host: host.into(),
            ..RouteRule::default()
        }
    }

    #[test]
    fn cf_ranges_match_known_edges() {
        assert!(in_cf_ranges("104.18.33.45".parse().unwrap()));
        assert!(in_cf_ranges("172.64.154.211".parse().unwrap()));
        assert!(!in_cf_ranges("8.8.8.8".parse().unwrap()));
        assert!(!cidr_contains(
            "104.16.0.0/13",
            u32::from(Ipv4Addr::new(8, 8, 8, 8))
        ));
    }

    #[test]
    fn parse_cleanip_filters_and_orders_by_latency() {
        let text = "\
104.17.31.173:443#CleanIP优选 | 移动 | 60ms
172.64.229.174:443#CleanIP优选 | 全网 | 52ms
172.64.229.174:8443#CleanIP优选 | 全网 | 50ms
8.6.112.220:443#CleanIP优选 | 全网 | 10ms
[2606:4700:83b7:c3c9:c0a6:cc3e:f2c2:a36d]:443#CleanIP优选 | IPv6
203.0.113.9:443#bogus
162.159.46.159:1891#CleanIP优选 | 全网 | NRT
bad line
";
        let ips = parse_cleanip(text);
        assert_eq!(
            ips,
            vec![
                "172.64.229.174".parse::<IpAddr>().unwrap(),
                "104.17.31.173".parse::<IpAddr>().unwrap(),
                "162.159.46.159".parse::<IpAddr>().unwrap(),
            ]
        );
        assert_eq!(parse_cleanip_latency("CleanIP优选 | 移动 | 51ms"), Some(51));
        assert_eq!(parse_cleanip_latency("CleanIP优选 | IPv6"), None);
    }

    #[test]
    fn select_probe_ips_prefers_preferred_then_spreads_fallback() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let pref: Vec<IpAddr> = (0..4).map(|i| ip(&format!("104.16.0.{i}"))).collect();
        let fb: Vec<IpAddr> = (0..10).map(|i| ip(&format!("104.17.0.{i}"))).collect();
        assert_eq!(
            select_probe_ips(&pref, &fb, 2),
            vec![ip("104.16.0.0"), ip("104.16.0.1")]
        );
        let chosen = select_probe_ips(&pref, &fb, 6);
        assert_eq!(&chosen[..4], &pref[..]);
        assert_eq!(chosen.len(), 6);
        assert_eq!(chosen[4], fb[0]);
        assert_eq!(chosen[5], fb[5]);
        assert!(select_probe_ips(&pref, &fb, 0).is_empty());
    }

    #[test]
    fn cleanip_cache_ttl_is_ten_minutes() {
        assert!(cleanip_cache_fresh(1_000, 1_599));
        assert!(!cleanip_cache_fresh(1_000, 1_600));
    }

    #[test]
    fn sampled_ips_stay_inside_cf_ranges() {
        let mut rng = 42;
        for ip in sample_cf_ips(64, &mut rng) {
            assert!(in_cf_ranges(ip), "{ip} 不在 CF 网段");
        }
    }

    #[test]
    fn host_key_normalizes_path_and_port() {
        let mut r = rule("OpenCode.AI");
        r.test_path = "api.json".into();
        let key = HostKey::from_rule(&r);
        assert_eq!(key.host, "opencode.ai");
        assert_eq!(key.port, 443);
        assert_eq!(key.path, "/api.json");
    }

    #[test]
    fn spread_picks_evenly_without_overshoot() {
        let ips: Vec<IpAddr> = (1..=10)
            .map(|i| IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)))
            .collect();
        let picked = spread(&ips, 4);
        assert_eq!(picked.len(), 4);
        assert_eq!(picked[0], ips[0]);
        assert_eq!(picked[1], ips[2]);
    }

    #[test]
    fn rank_prefers_latency_or_throughput() {
        let mut cands = vec![
            Candidate {
                ip: "10.0.0.1".parse().unwrap(),
                latency_ms: 200,
                throughput_bps: Some(1_000_000),
                ok: true,
                checked_at: None,
                suspect: 0,
            },
            Candidate {
                ip: "10.0.0.2".parse().unwrap(),
                latency_ms: 100,
                throughput_bps: Some(500_000),
                ok: true,
                checked_at: None,
                suspect: 0,
            },
        ];
        rank(&mut cands, RouteStrategy::Latency);
        assert_eq!(cands[0].latency_ms, 100);
        rank(&mut cands, RouteStrategy::Throughput);
        assert_eq!(cands[0].latency_ms, 200);
    }

    #[test]
    fn merge_keeps_previous_ok_candidates() {
        let key_rule = rule("a.com");
        let old = HostEntry {
            candidates: vec![Candidate {
                ip: "10.0.0.9".parse().unwrap(),
                latency_ms: 300,
                throughput_bps: None,
                ok: true,
                checked_at: None,
                suspect: 0,
            }],
            cursor: 0,
        };
        let fresh = HostEntry {
            candidates: vec![Candidate {
                ip: "10.0.0.1".parse().unwrap(),
                latency_ms: 100,
                throughput_bps: None,
                ok: true,
                checked_at: None,
                suspect: 0,
            }],
            cursor: 0,
        };
        let merged = merge_entries(Some(&old), fresh, 12);
        assert_eq!(merged.candidates.len(), 2);
        assert_eq!(
            merged.candidates[0].ip,
            "10.0.0.1".parse::<IpAddr>().unwrap()
        );
        let _ = key_rule;
    }

    #[tokio::test]
    async fn pick_returns_none_without_pool_candidates() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        let r = rule("opencode.ai");
        assert!(pool.pick(&r).is_none());
    }

    #[tokio::test]
    async fn pool_rotates_within_top_k() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        let r = rule("opencode.ai");
        let key = HostKey::from_rule(&r);
        let mut data = pool.data.write().unwrap();
        data.insert(
            key,
            HostEntry {
                candidates: vec![
                    Candidate {
                        ip: "10.0.0.1".parse().unwrap(),
                        latency_ms: 50,
                        throughput_bps: None,
                        ok: true,
                        checked_at: None,
                        suspect: 0,
                    },
                    Candidate {
                        ip: "10.0.0.2".parse().unwrap(),
                        latency_ms: 60,
                        throughput_bps: None,
                        ok: true,
                        checked_at: None,
                        suspect: 0,
                    },
                    Candidate {
                        ip: "10.0.0.3".parse().unwrap(),
                        latency_ms: 200,
                        throughput_bps: None,
                        ok: true,
                        checked_at: None,
                        suspect: 0,
                    },
                ],
                cursor: 0,
            },
        );
        drop(data);
        let mut seen = HashSet::new();
        for _ in 0..4 {
            seen.insert(pool.pick(&r).unwrap().to_string());
        }
        assert!(seen.len() >= 2, "Top-K 轮换应覆盖多个候选");
    }

    #[test]
    fn merge_entries_keeps_old_throughput_when_revalidated_without_it() {
        let ip: IpAddr = "104.18.37.6".parse().unwrap();
        let old = HostEntry {
            candidates: vec![Candidate {
                ip,
                latency_ms: 420,
                throughput_bps: Some(900_000),
                ok: true,
                checked_at: Some(1),
                suspect: 0,
            }],
            cursor: 0,
        };
        let fresh = HostEntry {
            candidates: vec![Candidate {
                ip,
                latency_ms: 390,
                throughput_bps: None,
                ok: true,
                checked_at: Some(2),
                suspect: 0,
            }],
            cursor: 0,
        };
        let merged = merge_entries(Some(&old), fresh, 12);
        assert_eq!(merged.candidates.len(), 1);
        assert_eq!(merged.candidates[0].latency_ms, 390);
        assert_eq!(
            merged.candidates[0].throughput_bps,
            Some(900_000),
            "复验未重测吞吐时应沿用旧值"
        );
    }

    #[test]
    fn classify_probe_error_keeps_prefix_and_http_code() {
        assert_eq!(
            classify_probe_error("TLS 握手失败: certificate verify failed"),
            "TLS 握手失败"
        );
        assert_eq!(
            classify_probe_error("TLS 握手失败: 连接重置"),
            "TLS 握手失败"
        );
        assert_eq!(classify_probe_error("连接失败: timed out"), "连接失败");
        assert_eq!(classify_probe_error("HTTP 403"), "HTTP 403");
        assert_eq!(classify_probe_error("HTTP 429"), "HTTP 429");
        assert_ne!(
            classify_probe_error("HTTP 403"),
            classify_probe_error("HTTP 429"),
            "状态码语义不同不应合并"
        );
        assert_eq!(
            classify_probe_error("连接在响应头之前关闭"),
            "连接在响应头之前关闭"
        );
    }

    #[test]
    fn empty_probe_error_text_reports_scope_and_reason() {
        assert_eq!(
            empty_probe_error_text(1, "zhuchentong.cn", 24, Some(("TLS 握手失败", 24))),
            "zhuchentong.cn 验证失败：尝试 24 个 IP 全部失败（主要原因：TLS 握手失败 ×24）"
        );
        assert_eq!(
            empty_probe_error_text(2, "a.com", 10, None),
            "2 个目标 验证失败：尝试 10 个 IP 全部失败"
        );
    }

    #[test]
    fn generic_target_fallback_without_rules() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        assert!(cfg.routes.is_empty());
        let targets = pool.probe_targets();
        assert_eq!(targets.len(), 1, "无规则时应回退到内置通用目标");
        assert_eq!(targets[0].host, GENERIC_HOST);
        assert_eq!(targets[0].port, GENERIC_PORT);
        assert_eq!(targets[0].path, GENERIC_PATH);
        assert!(pool.is_generic_mode());
        assert!(pool.needs_bootstrap(), "池内尚无通用条目时应补一轮");
    }

    #[test]
    fn needs_bootstrap_false_once_generic_entry_exists() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        pool.data.write().unwrap().insert(
            generic_target_key(),
            HostEntry {
                candidates: Vec::new(),
                cursor: 0,
            },
        );
        assert!(!pool.needs_bootstrap());
    }

    #[test]
    fn rules_present_disable_generic_target() {
        let cfg = crate::config::Config {
            routes: vec![RouteRule {
                host: "api.example.com".into(),
                action: RouteAction::Cf,
                enabled: true,
                ..RouteRule::default()
            }],
            ..crate::config::Config::default()
        };
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        let targets = pool.probe_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].host, "api.example.com");
        assert!(!pool.is_generic_mode());
        assert!(!pool.needs_bootstrap());
    }

    #[tokio::test]
    async fn has_work_follows_pool_enabled_only() {
        let cfg = crate::config::Config::default();
        assert!(cfg.routes.is_empty());
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        assert!(pool.has_work(), "无规则但池启用时也应维护通用池");

        let mut off = crate::config::Config::default();
        off.cf_pool.enabled = false;
        let pool_off = PoolRuntime::new(&off, Arc::new(StateStore::new(&off)));
        assert!(!pool_off.has_work());
        assert!(
            pool_off.probe_targets().is_empty(),
            "池停用时不产生探测目标"
        );
    }

    #[tokio::test]
    async fn revalidate_finish_does_not_touch_refresh_timestamp() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        let refresh_mark = 1_700_000_000u64;
        *pool.last_refresh_unix.lock().unwrap() = Some(refresh_mark);
        *pool.last_revalidate_unix.lock().unwrap() = None;
        *pool.last_health_unix.lock().unwrap() = None;

        pool.finish_job(Which::Revalidate, Instant::now(), 3, None, 0)
            .await;

        assert_eq!(
            *pool.last_refresh_unix.lock().unwrap(),
            Some(refresh_mark),
            "复验收尾不得覆盖全量刷新时间"
        );
        assert!(pool.last_revalidate_unix.lock().unwrap().is_some());
        assert!(pool.last_health_unix.lock().unwrap().is_none());
        let st = pool.status();
        assert_eq!(st.revalidate.scanned, 3);
        assert_eq!(st.refresh.scanned, 0, "复验统计不得写进刷新统计");
        assert!(st.job_seq >= 1);

        pool.finish_job(Which::Health, Instant::now(), 1, None, 0)
            .await;
        assert_eq!(
            *pool.last_refresh_unix.lock().unwrap(),
            Some(refresh_mark),
            "健康检查收尾不得覆盖全量刷新时间"
        );
        assert!(pool.last_health_unix.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn finish_job_reports_error_and_failure_reasons() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        pool.note_failure("TLS 握手失败: cert", true);
        pool.note_failure("TLS 握手失败: reset", true);
        pool.note_failure("HTTP 403", true);
        let err = pool.empty_probe_error(&pool.probe_targets(), 12);
        assert!(err.contains("尝试 12 个 IP 全部失败"), "{err}");
        assert!(err.contains("TLS 握手失败 ×2"), "{err}");
        pool.finish_job(Which::Refresh, Instant::now(), 12, Some(err), 0)
            .await;
        let st = pool.status();
        let e = st.last_error().expect("应保留失败原因");
        assert!(e.contains("TLS 握手失败 ×2"), "{e}");
        assert_eq!(st.failure_reasons[0], ("TLS 握手失败".to_string(), 2));
        assert_eq!(st.failure_reasons[1], ("HTTP 403".to_string(), 1));
        assert!(st.last_done.as_deref().is_some_and(|s| s.contains("失败")));
    }

    #[test]
    fn status_marks_builtin_generic_host() {
        let cfg = crate::config::Config::default();
        let pool = PoolRuntime::new(&cfg, Arc::new(StateStore::new(&cfg)));
        pool.data.write().unwrap().insert(
            generic_target_key(),
            HostEntry {
                candidates: vec![Candidate {
                    ip: "104.18.33.45".parse().unwrap(),
                    latency_ms: 42,
                    throughput_bps: None,
                    ok: true,
                    checked_at: None,
                    suspect: 0,
                }],
                cursor: 0,
            },
        );
        let st = pool.status();
        assert_eq!(st.hosts.len(), 1);
        assert!(st.hosts[0].generic);
        assert_eq!(st.hosts[0].ranked.len(), 1);
    }
}
