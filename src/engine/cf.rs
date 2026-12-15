//! Cloudflare 优选 IP 池：采集、验证、持久化、轮换与健康复验。
//!
//! 设计约束（见 README「转发规则」）：
//! - 采集来源 `seed`（系统 DNS）/ `dns`（DoH）/ `range`（官方网段抽样）；
//! - 每个 host 独立验证（TLS 校验证书 + 真实路径状态码），矩阵按
//!   `(host, port, test_path)` 存储；
//! - 全局预算 + 探测并发闸门 + 惰性验证 single-flight，避免探测风暴；
//! - 优选失败一律回落上游链，不回 DNS 直连（零上游时例外）；
//! - 池文件原子写，损坏时忽略并沿用内存空池。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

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

/// UI 展示用的池状态快照。
#[derive(Debug, Clone, Default)]
pub struct PoolStatus {
    pub enabled: bool,
    pub busy: bool,
    pub stage: String,
    pub hosts: Vec<HostStatus>,
    pub total_candidates: usize,
    pub alive_candidates: usize,
    pub last_refresh: Option<String>,
    /// 下一轮全量刷新倒计时（秒）；尚未完成过刷新时为 None。
    pub next_refresh_in_secs: Option<u64>,
    /// 当前/最近一轮刷新已用预算（字节）。
    pub budget_used: u64,
    /// 当前/最近一轮刷新预算上限（字节）。
    pub budget_limit: u64,
    pub last_bytes: u64,
    pub last_elapsed_ms: u64,
    pub last_scanned: usize,
    pub last_error: Option<String>,
}

/// 展示用候选摘要：按池策略排序后的存活候选项。
#[derive(Debug, Clone, Default)]
pub struct CandidateView {
    pub ip: String,
    pub latency_ms: u64,
    pub throughput_bps: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct HostStatus {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub candidates: usize,
    pub alive: usize,
    pub best_ms: Option<u64>,
    /// 按池默认策略排序的前几个存活候选。
    pub top: Vec<CandidateView>,
}

#[derive(Debug, Default)]
struct JobInfo {
    last_bytes: u64,
    last_elapsed_ms: u64,
    last_scanned: usize,
    last_error: Option<String>,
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

/// 池运行时：由引擎启动时创建，跨任务共享。
pub struct PoolRuntime {
    pool_cfg: CfPool,
    rules: Vec<RouteRule>,
    data: RwLock<HashMap<HostKey, HostEntry>>,
    known_ips: RwLock<Vec<IpAddr>>,
    in_flight: Mutex<HashSet<HostKey>>,
    budget_used: Arc<AtomicU64>,
    budget_limit: u64,
    busy: AtomicBool,
    stage: Mutex<String>,
    job: Mutex<JobInfo>,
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
            budget_used: Arc::new(AtomicU64::new(0)),
            budget_limit,
            busy: AtomicBool::new(false),
            stage: Mutex::new("空闲".into()),
            job: Mutex::new(JobInfo::default()),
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

    /// 池是否还有工作要做（存在启用中的 `cf` 规则）。
    fn has_work(&self) -> bool {
        self.pool_cfg.enabled
            && self
                .rules
                .iter()
                .any(|r| r.enabled && r.action == RouteAction::Cf)
    }

    /// 当前状态（每次调用实时聚合，UI 经 `StateStore` 每秒取一次）。
    pub fn status(&self) -> PoolStatus {
        let data = self.data.read().unwrap();
        let strategy = self.pool_cfg.strategy;
        let mut hosts: Vec<HostStatus> = data
            .iter()
            .map(|(k, e)| {
                let mut alive_cands: Vec<Candidate> =
                    e.candidates.iter().filter(|c| c.ok).cloned().collect();
                rank(&mut alive_cands, strategy);
                let top = alive_cands
                    .into_iter()
                    .take(3)
                    .map(|c| CandidateView {
                        ip: c.ip.to_string(),
                        latency_ms: c.latency_ms,
                        throughput_bps: c.throughput_bps,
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
                    top,
                }
            })
            .collect();
        hosts.sort_by(|a, b| (&a.host, a.port, &a.path).cmp(&(&b.host, b.port, &b.path)));
        let total = hosts.iter().map(|h| h.candidates).sum();
        let alive = hosts.iter().map(|h| h.alive).sum();
        let job = self.job.lock().unwrap();
        let now = unix_now();
        let last_refresh_unix = *self.last_refresh_unix.lock().unwrap();
        PoolStatus {
            enabled: self.pool_cfg.enabled,
            busy: self.busy.load(Ordering::Relaxed),
            stage: self.stage.lock().unwrap().clone(),
            hosts,
            total_candidates: total,
            alive_candidates: alive,
            last_refresh: last_refresh_unix.and_then(fmt_unix),
            next_refresh_in_secs: last_refresh_unix.map(|t| {
                self.pool_cfg
                    .refresh_secs
                    .saturating_sub(now.saturating_sub(t))
            }),
            budget_used: self.budget_used.load(Ordering::Relaxed),
            budget_limit: self.budget_limit,
            last_bytes: job.last_bytes,
            last_elapsed_ms: job.last_elapsed_ms,
            last_scanned: job.last_scanned,
            last_error: job.last_error.clone(),
        }
    }

    /// 把状态写入引擎快照（GUI 渲染数据源）。
    pub fn publish(&self) {
        self.state.set_pool_status(self.status());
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
        let this = self.clone();
        let rule = rule.clone();
        tokio::spawn(async move {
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
        self.set_stage(format!("补验证 {}", rule.host));
        self.publish();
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
            ips = self.collect_ips().await;
        }
        if ips.is_empty() {
            self.set_stage("空闲");
            return;
        }
        let target = ProbeTarget {
            key: key.clone(),
            host: rule.host.clone(),
            port: rule.port.unwrap_or(443),
            path: normalize_path(&rule.test_path),
        };
        let candidates = self.probe_target(&target, &ips, false).await;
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
        self.set_stage("空闲");
        self.publish();
    }

    // ---------- 采集 ----------

    async fn collect_ips(self: &Arc<Self>) -> Vec<IpAddr> {
        let mut set: HashSet<IpAddr> = HashSet::new();
        let sources = &self.pool_cfg.sources;
        if sources.iter().any(|s| s == "seed") {
            self.set_stage("采集：系统 DNS");
            for domain in SEED_DOMAINS {
                let domain = domain.to_string();
                if let Ok(found) = tokio::task::spawn_blocking(move || dns_lookup(&domain)).await {
                    set.extend(found.into_iter().filter(|ip| in_cf_ranges(*ip)));
                }
            }
        }
        if sources.iter().any(|s| s == "dns") {
            self.set_stage("采集：DoH");
            for domain in SEED_DOMAINS {
                if self.budget_left() == 0 {
                    break;
                }
                let domain = domain.to_string();
                let gateway = self.gateway.clone();
                if let Ok(Ok((found, bytes))) =
                    tokio::task::spawn_blocking(move || doh_lookup(&domain, &gateway)).await
                {
                    self.add_budget(bytes);
                    set.extend(found.into_iter().filter(|ip| in_cf_ranges(*ip)));
                }
            }
        }
        if sources.iter().any(|s| s == "range") {
            self.set_stage("采集：网段抽样");
            let mut rng = seed_rng();
            let ips = sample_cf_ips(self.pool_cfg.scan_sample as usize, &mut rng);
            set.extend(ips);
        }
        let mut out: Vec<IpAddr> = set.into_iter().collect();
        out.sort_by_key(|ip| ip.to_string());
        self.state.log(
            LogLevel::Info,
            format!("CF 池：采集到 {} 个候选 IP", out.len()),
        );
        out
    }

    // ---------- 探测 ----------

    async fn prefilter(self: &Arc<Self>, ips: &[IpAddr]) -> Vec<IpAddr> {
        self.set_stage("TCP 粗筛");
        let timeout = Duration::from_millis(800);
        let concurrency = self.pool_cfg.scan_concurrency as usize;
        let mut alive = Vec::new();
        for chunk in ips.chunks(concurrency.max(1)) {
            let mut handles = Vec::with_capacity(chunk.len());
            for ip in chunk {
                let ip = *ip;
                handles.push(tokio::task::spawn_blocking(move || {
                    tcp_probe(ip, 443, timeout).then_some(ip)
                }));
            }
            for h in handles {
                if let Ok(Some(ip)) = h.await {
                    alive.push(ip);
                }
            }
        }
        self.job.lock().unwrap().last_scanned = ips.len();
        self.state.log(
            LogLevel::Info,
            format!("CF 池：TCP 粗筛 {}/{} 可用", alive.len(), ips.len()),
        );
        alive
    }

    async fn probe_target(
        self: &Arc<Self>,
        target: &ProbeTarget,
        ips: &[IpAddr],
        measure_throughput: bool,
    ) -> Vec<Candidate> {
        let limit = (self.pool_cfg.max_candidates * 2).max(1);
        let chosen = spread(ips, limit);
        let timeout = Duration::from_secs(self.pool_cfg.probe_timeout_secs.max(1));
        let concurrency = self.pool_cfg.probe_concurrency as usize;
        let read_cap = if measure_throughput {
            Some(self.pool_cfg.throughput_bytes)
        } else {
            None
        };
        let mut out = Vec::new();
        for chunk in chosen.chunks(concurrency.max(1)) {
            let mut handles = Vec::with_capacity(chunk.len());
            for ip in chunk {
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
                handles.push(tokio::task::spawn_blocking(move || {
                    probe_https(spec, &budget)
                }));
            }
            for h in handles {
                match h.await {
                    Ok(Ok(ok)) => out.push(Candidate {
                        ip: ok.ip,
                        latency_ms: ok.latency_ms,
                        throughput_bps: ok.throughput_bps,
                        ok: true,
                        checked_at: Some(unix_now()),
                        suspect: 0,
                    }),
                    Ok(Err(_)) => {}
                    Err(_) => {}
                }
            }
        }
        rank(&mut out, RouteStrategy::Latency);
        out.truncate(self.pool_cfg.max_candidates);
        out
    }

    // ---------- 刷新 / 复验 ----------

    pub async fn full_refresh(self: &Arc<Self>) {
        if !self.pool_cfg.enabled || !self.has_work() {
            self.publish();
            return;
        }
        self.busy.store(true, Ordering::Relaxed);
        self.budget_used.store(0, Ordering::Relaxed);
        let started = Instant::now();
        let targets = self.probe_targets();
        let mut error = None;
        let mut scanned = 0usize;
        if !targets.is_empty() {
            let ips = self.collect_ips().await;
            scanned = ips.len();
            if ips.is_empty() {
                error = Some("未采集到候选 IP".to_string());
            } else {
                *self.known_ips.write().unwrap() = ips.clone();
                let alive = self.prefilter(&ips).await;
                if alive.is_empty() {
                    error = Some("TCP 粗筛无可用 IP".to_string());
                } else {
                    let mut matrix = HashMap::new();
                    for target in &targets {
                        self.set_stage(format!("验证 {}", target.host));
                        self.publish();
                        let candidates = self.probe_target(target, &alive, false).await;
                        let mut entry = HostEntry {
                            candidates,
                            cursor: 0,
                        };
                        entry.candidates.sort_by_key(|c| c.latency_ms);
                        matrix.insert(target.key.clone(), entry);
                    }
                    self.measure_throughput(&targets, &mut matrix).await;
                    let mut data = self.data.write().unwrap();
                    for (key, entry) in matrix {
                        let merged =
                            merge_entries(data.get(&key), entry, self.pool_cfg.max_candidates);
                        data.insert(key, merged);
                    }
                    drop(data);
                }
            }
        }
        self.finish_job(started, scanned, error, true).await;
    }

    async fn revalidate(self: &Arc<Self>, top_only: bool) {
        if !self.pool_cfg.enabled || !self.has_work() {
            self.publish();
            return;
        }
        self.busy.store(true, Ordering::Relaxed);
        let started = Instant::now();
        let mut error = None;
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
            let candidates = self.probe_target(target, &ips, top_only).await;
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
        self.finish_job(started, 0, error, !top_only).await;
        let now = unix_now();
        if top_only {
            *self.last_health_unix.lock().unwrap() = Some(now);
        } else {
            *self.last_revalidate_unix.lock().unwrap() = Some(now);
        }
    }

    async fn measure_throughput(
        self: &Arc<Self>,
        targets: &[ProbeTarget],
        matrix: &mut HashMap<HostKey, HostEntry>,
    ) {
        let Some(target) = targets.first() else {
            return;
        };
        let mut ips: Vec<IpAddr> = matrix
            .values()
            .flat_map(|e| e.candidates.iter().filter(|c| c.ok).map(|c| c.ip))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if ips.is_empty() {
            return;
        }
        ips.sort();
        ips.truncate(self.pool_cfg.throughput_top_n);
        if ips.is_empty() {
            return;
        }
        self.set_stage("吞吐采样");
        self.publish();
        let timeout = Duration::from_secs(self.pool_cfg.probe_timeout_secs.max(1));
        for ip in ips {
            if self.budget_left() < self.pool_cfg.throughput_bytes {
                self.state
                    .log(LogLevel::Warn, "CF 池：预算耗尽，提前结束吞吐采样");
                break;
            }
            let spec = ProbeSpec {
                ip,
                host: target.host.clone(),
                port: target.port,
                path: target.path.clone(),
                timeout,
                read_cap: Some(self.pool_cfg.throughput_bytes),
            };
            let budget = self.budget_used.clone();
            let Ok(Ok(ok)) = tokio::task::spawn_blocking(move || probe_https(spec, &budget)).await
            else {
                continue;
            };
            let Some(bps) = ok.throughput_bps else {
                continue;
            };
            for entry in matrix.values_mut() {
                for c in entry.candidates.iter_mut().filter(|c| c.ip == ip) {
                    c.throughput_bps = Some(bps);
                }
            }
        }
    }

    async fn finish_job(
        self: &Arc<Self>,
        started: Instant,
        scanned: usize,
        error: Option<String>,
        save: bool,
    ) {
        let elapsed = started.elapsed().as_millis() as u64;
        let bytes = self.budget_used.load(Ordering::Relaxed);
        {
            let mut job = self.job.lock().unwrap();
            job.last_bytes = bytes;
            job.last_elapsed_ms = elapsed;
            job.last_scanned = scanned;
            job.last_error = error.clone();
        }
        if save {
            *self.last_refresh_unix.lock().unwrap() = Some(unix_now());
            self.save();
        }
        self.busy.store(false, Ordering::Relaxed);
        self.set_stage("空闲");
        match &error {
            Some(e) => self.state.log(
                LogLevel::Warn,
                format!("CF 池刷新完成（{} ms，{} B）：{e}", elapsed, bytes),
            ),
            None => self.state.log(
                LogLevel::Info,
                format!(
                    "CF 池刷新完成：扫描 {}，耗时 {} ms，流量 {} B",
                    scanned, elapsed, bytes
                ),
            ),
        }
        self.publish();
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
            *pool.last_revalidate_unix.lock().unwrap() = Some(now);
            pool.revalidate(false).await;
            continue;
        }
        if pool.due(now, Which::Health) {
            *pool.last_health_unix.lock().unwrap() = Some(now);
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
    let mut resp = crate::httpc::get_follow(None, &url, headers, None);
    if resp.is_err() {
        resp = crate::httpc::get_follow(Some(gateway), &url, headers, None);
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

fn tcp_probe(ip: IpAddr, port: u16, timeout: Duration) -> bool {
    TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout).is_ok()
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
}
