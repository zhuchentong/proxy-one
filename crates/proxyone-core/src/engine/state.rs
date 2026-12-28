//! 引擎与 GUI 之间共享的状态：快照、日志、上游运行信息与引擎上下文。
//! 日志落盘见 [`super::filelog`]。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;

use super::rules::{ConnRegistry, RuleTable};
use crate::config::{Config, RouteAction, RouteRule};

use super::cf::{PoolRuntime, PoolStatus};
use super::filelog::{LogLine, LogSink};
use super::limits::ConnectionLimiter;
use super::log_agg::LogAggregator;
use super::router::candidate_order;
use crate::split::SplitMatcher;

pub use proxyone_types::engine::state::{
    CellKind, CheckSample, HealthStatus, LogEntry, LogLevel, Phase, RuleRuntime, Snapshot,
    TimelineCell, UpstreamState,
};

pub(super) const LOG_CAP: usize = 200;

/// 健康时间线窗口：最近 20 分钟，10s 一格共 120 格，样本上限 240。
pub const TIMELINE_WINDOW_SECS: u64 = 20 * 60;
pub const TIMELINE_BUCKETS: usize = 120;
pub const TIMELINE_BUCKET_SECS: u64 = 10;
pub const TIMELINE_CAP: usize = 240;

/// 单条规则的低频可变字段；高频命中数据放在原子字段中，不进入这把锁。
#[derive(Default)]
struct RuleHistory {
    last_ip: Option<String>,
    last_test: Option<String>,
}

/// 单条规则的运行态统计：命中与最近命中秒数走原子，字符串字段低频加锁。
struct RuleStatsEntry {
    hits: AtomicU64,
    /// Unix 秒；0 表示尚未命中。
    last_used_sec: AtomicU64,
    history: Mutex<RuleHistory>,
}

impl RuleStatsEntry {
    fn new() -> Self {
        Self {
            hits: AtomicU64::new(0),
            last_used_sec: AtomicU64::new(0),
            history: Mutex::new(RuleHistory::default()),
        }
    }
}

/// 一代规则统计；规则热更新时整体替换，热路径只克隆外层 `Arc`。
struct RuleStats {
    entries: Vec<RuleStatsEntry>,
}

impl RuleStats {
    fn new(len: usize) -> Self {
        Self {
            entries: (0..len).map(|_| RuleStatsEntry::new()).collect(),
        }
    }
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_hms(secs: u64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(secs as i64, 0)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(now_string)
}

/// 共享日志环：entries 供快照读取，revision 在每次追加/摘要/清空时递增。
pub(crate) struct LogsInner {
    pub(crate) entries: VecDeque<LogEntry>,
    pub(crate) revision: u64,
}

impl LogsInner {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(cap),
            revision: 0,
        }
    }

    pub(crate) fn push(&mut self, entry: LogEntry) {
        self.entries.push_back(entry);
        while self.entries.len() > LOG_CAP {
            self.entries.pop_front();
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1);
    }
}

/// 单个上游的累计流量计数器（无锁读写，按配置索引对齐）。
#[derive(Default)]
pub struct UpstreamStats {
    conns: AtomicU64,
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
    checks_total: AtomicU64,
    checks_failed: AtomicU64,
}

/// 引擎状态的唯一持有者，GUI 与异步任务都通过它读写。
pub struct StateStore {
    snap: Mutex<Snapshot>,
    stats: Vec<UpstreamStats>,
    /// 每个上游「进行中的手动测试」计数（并发测试可重叠，归零才算结束）
    testing: Vec<AtomicUsize>,
    /// 每上游健康检查时间线样本（独立于快照，避免 Snapshot 克隆放大）
    timeline: Mutex<Vec<VecDeque<CheckSample>>>,
    /// CF 优选池状态：由池任务定期写入，GUI 经快照读取
    pool: Mutex<PoolStatus>,
    /// 各转发规则命中统计（按配置索引对齐）；热路径克隆 Arc 后原子更新，热更新时整代替换
    rule_stats: RwLock<Arc<RuleStats>>,
    /// 当前活跃上游下标；`usize::MAX` 表示无活跃项。热路径只做一次原子交换
    active_idx: AtomicUsize,
    /// 内存日志环（容量固定，满时 O(1) 覆盖最旧一条）；写线程也共享以输出丢弃摘要
    logs: Arc<Mutex<LogsInner>>,
    /// 异步日志写入端；文件 IO 在独立线程完成，不阻塞转发与快照锁
    log_sink: LogSink,
    /// 客户端预握手/认证超时次数
    handshake_timeouts: AtomicU64,
    /// 手动「测试全部」整体进行中（比逐上游的 `testing` 计数多覆盖收尾阶段）
    manual_testing: AtomicBool,
    /// 健康状态原子缓存：路由选路读取时不锁快照
    status_cache: Vec<AtomicU8>,
    /// 每个上游的启停开关（首页「临时停用」）：同样供选路无锁读取；
    /// 初值取自配置，之后由 [`EngineHandle::apply_config`] 热更新。
    enabled: Vec<AtomicBool>,
    /// 当前启用的上游数量；维护 enabled 时一并更新，`any_enabled` 不再遍历。
    enabled_count: AtomicUsize,
    /// 路由相关状态代际：上游健康状态或启停实际变化时 Release 递增。
    route_epoch: AtomicU64,
}

fn status_code(s: HealthStatus) -> u8 {
    match s {
        HealthStatus::Unknown => 0,
        HealthStatus::Up => 1,
        HealthStatus::Down => 2,
    }
}

fn status_from_code(code: u8) -> HealthStatus {
    match code {
        1 => HealthStatus::Up,
        2 => HealthStatus::Down,
        _ => HealthStatus::Unknown,
    }
}

impl StateStore {
    pub fn new(cfg: &Config) -> Self {
        let upstreams = cfg
            .upstreams
            .iter()
            .map(|u| UpstreamState {
                name: u.name.clone(),
                status: HealthStatus::Unknown,
                detected: None,
                latency_ms: None,
                last_check: None,
                fail_streak: 0,
                ok_streak: 0,
                conns: 0,
                bytes_up: 0,
                bytes_down: 0,
                rate_up: 0,
                rate_down: 0,
                peak_up: 0,
                peak_down: 0,
                peak_at: None,
                checks_total: 0,
                checks_failed: 0,
                testing: false,
                last_check_failed: false,
                disabled: !u.enabled,
            })
            .collect();
        let stats = cfg
            .upstreams
            .iter()
            .map(|_| UpstreamStats::default())
            .collect();
        let testing = cfg.upstreams.iter().map(|_| AtomicUsize::new(0)).collect();
        let enabled = cfg
            .upstreams
            .iter()
            .map(|u| AtomicBool::new(u.enabled))
            .collect();
        let enabled_count = cfg.upstreams.iter().filter(|u| u.enabled).count();
        let timeline = Mutex::new(
            cfg.upstreams
                .iter()
                .map(|_| VecDeque::with_capacity(TIMELINE_CAP))
                .collect(),
        );
        let logs = Arc::new(Mutex::new(LogsInner::new(LOG_CAP)));
        let log_sink = LogSink::new(
            if cfg!(test) {
                None
            } else {
                crate::config::logs_dir()
            },
            logs.clone(),
        );
        StateStore {
            snap: Mutex::new(Snapshot {
                phase: Phase::Stopped,
                listen: cfg.general.listen.clone(),
                error: None,
                upstreams,
                active: None,
                logs: Vec::new(),
                pool: PoolStatus::default(),
                rules: Vec::new(),
                testing_all: false,
            }),
            stats,
            testing,
            timeline,
            pool: Mutex::new(PoolStatus::default()),
            rule_stats: RwLock::new(Arc::new(RuleStats::new(cfg.routes.len()))),
            active_idx: AtomicUsize::new(usize::MAX),
            logs,
            log_sink,
            handshake_timeouts: AtomicU64::new(0),
            manual_testing: AtomicBool::new(false),
            status_cache: cfg
                .upstreams
                .iter()
                .map(|_| AtomicU8::new(status_code(HealthStatus::Unknown)))
                .collect(),
            enabled,
            enabled_count: AtomicUsize::new(enabled_count),
            route_epoch: AtomicU64::new(1),
        }
    }

    /// 上游当前是否启用；序号越界按停用处理。
    pub fn upstream_enabled(&self, idx: usize) -> bool {
        self.enabled
            .get(idx)
            .is_some_and(|e| e.load(Ordering::Relaxed))
    }

    /// 各上游的启停标记（按配置顺序）。
    pub fn enabled_flags(&self) -> Vec<bool> {
        self.enabled
            .iter()
            .map(|e| e.load(Ordering::Acquire))
            .collect()
    }

    /// 是否还有启用的上游。全部停用时路由按「零上游」处理：未命中规则的连接直连。
    pub fn any_enabled(&self) -> bool {
        self.enabled_count.load(Ordering::Acquire) > 0
    }

    /// 启停一个上游：之后的新连接立刻按新状态选路，在途连接不受影响。
    pub fn set_upstream_enabled(&self, idx: usize, on: bool) {
        let Some(e) = self.enabled.get(idx) else {
            return;
        };
        let mut cur = e.load(Ordering::Acquire);
        while cur != on {
            match e.compare_exchange(cur, on, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    if on {
                        self.enabled_count.fetch_add(1, Ordering::AcqRel);
                    } else {
                        self.enabled_count.fetch_sub(1, Ordering::AcqRel);
                    }
                    // 先更新开关与计数，最后发布代际，让读端用 Acquire 看到完整变化。
                    self.route_epoch.fetch_add(1, Ordering::Release);
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
        if let Some(u) = self.snap.lock().unwrap().upstreams.get_mut(idx) {
            u.disabled = !on;
        }
    }

    /// 当前路由相关状态代际；候选缓存以它判断是否失效。
    pub fn route_epoch(&self) -> u64 {
        self.route_epoch.load(Ordering::Acquire)
    }

    pub fn record_handshake_timeout(&self) {
        self.handshake_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    pub fn handshake_timeouts(&self) -> u64 {
        self.handshake_timeouts.load(Ordering::Relaxed)
    }

    /// 隧道建立时 +1。
    pub fn record_conn(&self, idx: usize) {
        if let Some(s) = self.stats.get(idx) {
            s.conns.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 连接结束时累计上下行字节数（仅测试接口；数据面使用单方向方法）。
    #[cfg(test)]
    pub fn record_traffic(&self, idx: usize, up: u64, down: u64) {
        if let Some(s) = self.stats.get(idx) {
            s.bytes_up.fetch_add(up, Ordering::Relaxed);
            s.bytes_down.fetch_add(down, Ordering::Relaxed);
        }
    }

    /// 单向上行记账（数据面回调专用，避免另一方向的无谓原子写）。
    pub fn record_traffic_up(&self, idx: usize, n: u64) {
        if let Some(s) = self.stats.get(idx) {
            s.bytes_up.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// 单向下行记账。
    pub fn record_traffic_down(&self, idx: usize, n: u64) {
        if let Some(s) = self.stats.get(idx) {
            s.bytes_down.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// 当前累计上下行字节数（速率采样的数据源）。
    pub fn traffic_totals(&self, idx: usize) -> (u64, u64) {
        match self.stats.get(idx) {
            Some(s) => (
                s.bytes_up.load(Ordering::Relaxed),
                s.bytes_down.load(Ordering::Relaxed),
            ),
            None => (0, 0),
        }
    }

    /// 健康检查结束时记账一次结果。
    pub fn record_check(&self, idx: usize, ok: bool) {
        if let Some(s) = self.stats.get(idx) {
            s.checks_total.fetch_add(1, Ordering::Relaxed);
            if !ok {
                s.checks_failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// 规则表变化后对齐命中统计：内容没变的规则保留统计（换了位置也算没变），其余清零。
    pub fn realign_rules(&self, old: &[RouteRule], new: &[RouteRule]) {
        let prev = self.rule_stats.read().unwrap().clone();
        let mut used = vec![false; old.len()];
        let mut entries = Vec::with_capacity(new.len());
        for rule in new {
            let entry = RuleStatsEntry::new();
            if let Some(j) = (0..old.len()).find(|&j| !used[j] && old[j] == *rule) {
                used[j] = true;
                if let Some(before) = prev.entries.get(j) {
                    entry
                        .hits
                        .store(before.hits.load(Ordering::Relaxed), Ordering::Relaxed);
                    entry.last_used_sec.store(
                        before.last_used_sec.load(Ordering::Relaxed),
                        Ordering::Relaxed,
                    );
                    let history = {
                        let before = before.history.lock().unwrap();
                        RuleHistory {
                            last_ip: before.last_ip.clone(),
                            last_test: before.last_test.clone(),
                        }
                    };
                    *entry.history.lock().unwrap() = history;
                }
            }
            entries.push(entry);
        }
        *self.rule_stats.write().unwrap() = Arc::new(RuleStats { entries });
    }

    /// 记录一次规则命中（进入规则分支即计一次，包含后续回落）。
    pub fn record_rule_hit(&self, idx: usize) {
        let stats = self.rule_stats.read().unwrap().clone();
        let Some(entry) = stats.entries.get(idx) else {
            return;
        };
        let _ = entry
            .hits
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_add(1))
            });
        let sec = unix_secs_now();
        if entry.last_used_sec.load(Ordering::Relaxed) < sec {
            entry.last_used_sec.fetch_max(sec, Ordering::Relaxed);
        }
    }

    /// 记录某条 CF 规则最近一次成功拨号的优选 IP。
    pub fn record_rule_ip(&self, idx: usize, ip: std::net::IpAddr) {
        let stats = self.rule_stats.read().unwrap().clone();
        if let Some(entry) = stats.entries.get(idx) {
            entry.history.lock().unwrap().last_ip = Some(ip.to_string());
        }
    }

    /// 记录单条规则的手动测试结果（✅/❌ 摘要，卡片回显）。
    pub fn record_rule_test(&self, idx: usize, desc: String) {
        let stats = self.rule_stats.read().unwrap().clone();
        if let Some(entry) = stats.entries.get(idx) {
            entry.history.lock().unwrap().last_test = Some(desc);
        }
    }

    /// 追加一次健康检查结果到时间线，并淘汰 20 分钟窗口外与超容量的旧样本。
    pub fn record_timeline(&self, idx: usize, sample: CheckSample) {
        let mut tl = self.timeline.lock().unwrap();
        let Some(q) = tl.get_mut(idx) else {
            return;
        };
        q.push_back(sample);
        let cutoff = Instant::now() - Duration::from_secs(TIMELINE_WINDOW_SECS);
        while q.front().is_some_and(|s| s.at < cutoff) {
            q.pop_front();
        }
        while q.len() > TIMELINE_CAP {
            q.pop_front();
        }
    }

    /// 聚合时间线快照：每上游 [`TIMELINE_BUCKETS`] 个 10s 格（末格最新，渲染最新在右）。
    pub fn timeline_snapshot(&self) -> Vec<Vec<TimelineCell>> {
        let now = Instant::now();
        let tl = self.timeline.lock().unwrap();
        tl.iter()
            .map(|q| {
                let mut buckets: Vec<Vec<CheckSample>> = vec![Vec::new(); TIMELINE_BUCKETS];
                for s in q {
                    let age = now.duration_since(s.at).as_secs();
                    if age < TIMELINE_WINDOW_SECS {
                        let k = TIMELINE_BUCKETS - 1 - (age / TIMELINE_BUCKET_SECS) as usize;
                        buckets[k].push(s.clone());
                    }
                }
                buckets
                    .into_iter()
                    .map(|samples| TimelineCell {
                        kind: bucket_kind(&samples),
                        samples,
                    })
                    .collect()
            })
            .collect()
    }

    /// 清零本次会话的统计：累计流量/连接数、速率与峰值、健康检查计数。
    /// 采样任务的基准会在下一次采样时自动重新对齐。
    pub fn reset_stats(&self) {
        for s in &self.stats {
            s.conns.store(0, Ordering::Relaxed);
            s.bytes_up.store(0, Ordering::Relaxed);
            s.bytes_down.store(0, Ordering::Relaxed);
            s.checks_total.store(0, Ordering::Relaxed);
            s.checks_failed.store(0, Ordering::Relaxed);
        }
        {
            let len = self.rule_stats.read().unwrap().entries.len();
            *self.rule_stats.write().unwrap() = Arc::new(RuleStats::new(len));
        }
        let mut snap = self.snap.lock().unwrap();
        for u in &mut snap.upstreams {
            u.conns = 0;
            u.bytes_up = 0;
            u.bytes_down = 0;
            u.rate_up = 0;
            u.rate_down = 0;
            u.peak_up = 0;
            u.peak_down = 0;
            u.peak_at = None;
            u.checks_total = 0;
            u.checks_failed = 0;
        }
    }

    /// 标记一次手动测试开始（可重叠）。
    pub fn begin_testing(&self, idx: usize) {
        if let Some(t) = self.testing.get(idx) {
            t.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 标记一次手动测试结束；计数归零后 GUI 的等待动画消失。
    pub fn end_testing(&self, idx: usize) {
        if let Some(t) = self.testing.get(idx) {
            let _ = t.try_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
        }
    }

    /// 标记「测试全部」整体是否进行中。
    pub fn set_testing_all(&self, on: bool) {
        self.manual_testing.store(on, Ordering::Relaxed);
    }

    pub fn log(&self, level: LogLevel, msg: impl Into<String>) {
        let msg = msg.into();
        let at = chrono::Local::now();
        let time = at.format("%H:%M:%S").to_string();
        {
            let mut logs = self.logs.lock().unwrap();
            logs.push(LogEntry {
                time,
                level,
                msg: msg.clone(),
            });
        }
        let _ = self.log_sink.try_send(LogLine { at, level, msg });
    }

    /// 被日志有界队列丢弃的日志条数（供观测/测试）。
    pub fn log_dropped(&self) -> u64 {
        self.log_sink.dropped()
    }

    pub fn update<T>(&self, idx: usize, f: impl FnOnce(&mut UpstreamState) -> T) -> Option<T> {
        let mut snap = self.snap.lock().unwrap();
        let u = snap.upstreams.get_mut(idx)?;
        let old_status = u.status;
        let out = f(u);
        if let Some(cache) = self.status_cache.get(idx) {
            cache.store(status_code(u.status), Ordering::Relaxed);
        }
        if u.status != old_status {
            // 状态缓存已先写入，最后释放式发布代际供候选缓存判断失效。
            self.route_epoch.fetch_add(1, Ordering::Release);
        }
        Some(out)
    }

    pub fn clear_logs(&self) {
        self.logs.lock().unwrap().clear();
    }

    /// 日志环当前代次与内容；供 daemon 仅在内容变化时同步。
    pub fn logs_snapshot(&self) -> (u64, Vec<LogEntry>) {
        let logs = self.logs.lock().unwrap();
        (logs.revision, logs.entries.iter().cloned().collect())
    }

    /// 自 `since` 以来日志是否变化；未变化时不复制日志内容。
    pub fn logs_snapshot_if_changed(&self, since: u64) -> Option<(u64, Vec<LogEntry>)> {
        let logs = self.logs.lock().unwrap();
        if logs.revision == since {
            return None;
        }
        Some((logs.revision, logs.entries.iter().cloned().collect()))
    }

    pub fn statuses(&self) -> Vec<HealthStatus> {
        self.status_cache
            .iter()
            .map(|s| status_from_code(s.load(Ordering::Relaxed)))
            .collect()
    }

    /// 热路径版本：按已解析的上游下标原子更新活跃项，不锁快照。
    pub fn set_active_idx(&self, idx: usize) -> bool {
        if idx >= self.enabled.len() {
            return false;
        }
        self.active_idx.swap(idx, Ordering::AcqRel) != idx
    }

    pub fn set_phase(&self, phase: Phase, listen: &str, error: Option<String>) {
        let mut snap = self.snap.lock().unwrap();
        snap.phase = phase;
        snap.listen = listen.to_string();
        snap.error = error;
    }

    pub fn phase(&self) -> Phase {
        self.snap.lock().unwrap().phase
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_inner(true)
    }

    /// 不含日志的快照；daemon 的 RuntimeView 走独立日志通道，避免每 150ms 克隆日志环。
    pub fn snapshot_without_logs(&self) -> Snapshot {
        self.snapshot_inner(false)
    }

    fn snapshot_inner(&self, include_logs: bool) -> Snapshot {
        let mut snap = self.snap.lock().unwrap().clone();
        for (i, u) in snap.upstreams.iter_mut().enumerate() {
            if let Some(s) = self.stats.get(i) {
                u.conns = s.conns.load(Ordering::Relaxed);
                u.bytes_up = s.bytes_up.load(Ordering::Relaxed);
                u.bytes_down = s.bytes_down.load(Ordering::Relaxed);
                u.checks_total = s.checks_total.load(Ordering::Relaxed);
                u.checks_failed = s.checks_failed.load(Ordering::Relaxed);
            }
            u.disabled = !self.upstream_enabled(i);
            u.testing = self
                .testing
                .get(i)
                .map(|t| t.load(Ordering::Relaxed) > 0)
                .unwrap_or(false);
        }
        snap.testing_all = self.manual_testing.load(Ordering::Relaxed);
        snap.pool = self.pool.lock().unwrap().clone();
        snap.rules = self.rule_stats_snapshot();
        snap.active = snap
            .upstreams
            .get(self.active_idx.load(Ordering::Acquire))
            .map(|u| u.name.clone());
        if include_logs {
            snap.logs = self.logs.lock().unwrap().entries.iter().cloned().collect();
        } else {
            snap.logs.clear();
        }
        snap
    }

    fn rule_stats_snapshot(&self) -> Vec<RuleRuntime> {
        let stats = self.rule_stats.read().unwrap().clone();
        stats
            .entries
            .iter()
            .map(|entry| {
                let sec = entry.last_used_sec.load(Ordering::Relaxed);
                let history = entry.history.lock().unwrap();
                RuleRuntime {
                    hits: entry.hits.load(Ordering::Relaxed),
                    last_ip: history.last_ip.clone(),
                    last_used: (sec != 0).then(|| format_hms(sec)),
                    last_test: history.last_test.clone(),
                }
            })
            .collect()
    }

    /// CF 优选池状态写入（池任务每次刷新/发布时调用）。
    pub fn set_pool_status(&self, status: PoolStatus) {
        *self.pool.lock().unwrap() = status;
    }
}

pub fn now_string() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// 按窗口内样本的成功情况归类格子：全成功 / 全失败 / 混合 / 空。
fn bucket_kind(samples: &[CheckSample]) -> CellKind {
    if samples.is_empty() {
        CellKind::Empty
    } else if samples.iter().all(|s| s.latency_ms.is_some()) {
        CellKind::AllOk
    } else if samples.iter().all(|s| s.latency_ms.is_none()) {
        CellKind::AllFail
    } else {
        CellKind::Mixed
    }
}

/// 引擎异步任务共享的上下文：配置、状态存储、健康检查唤醒通道与探测缓存。
pub struct EngineCtx {
    pub cfg: Arc<Config>,
    pub state: Arc<StateStore>,
    pub health_tx: mpsc::Sender<()>,
    /// 上游协议探测结果缓存（按配置索引对齐，0=未探测 / 1=http / 2=socks5）。
    pub kind_cache: Vec<AtomicU8>,
    /// 上游名称到配置索引的映射（首个同名生效，与旧线性查找一致）。
    pub upstream_by_name: HashMap<String, Vec<usize>>,
    pub url_warned: AtomicBool,
    /// 预解析的 TUN fake-IP 池，连接热路径不再解析 CIDR 字符串。
    pub fake_ip_pool: cidr::Ipv4Cidr,
    /// 候选上游排序缓存：优先级固定，只随状态/启停代际失效。
    pub candidates_cache: RwLock<Option<(u64, Arc<[usize]>)>>,
    priorities: Vec<i32>,
    /// CF 优选池（规则命中的 `cf` 动作使用）。
    pub pool: Arc<PoolRuntime>,
    /// 已提示过「优选无候选」的规则下标，避免每连接刷日志。
    pub cf_miss_logged: Mutex<HashSet<usize>>,
    /// 当前的转发规则表；热更新时整体替换，见 [`EngineCtx::set_rules`]。
    pub rules: Arc<RuleTable>,
    /// 在途连接的选路登记；规则变化时据此断开结论变了的连接。
    pub conns: Arc<ConnRegistry>,
    /// 自动分流快照；数据热更新通过共享的 Arc 对新连接即时生效。
    pub split: Arc<SplitMatcher>,
    /// 入站连接上限（从 accept 到任务结束的全生命周期许可）。
    pub conn_limiter: Arc<ConnectionLimiter>,
    /// 热路径日志聚合器（由 rates 每秒 flush）。
    pub log_agg: LogAggregator,
}

impl EngineCtx {
    /// 测试用构造入口：规则表取自 `cfg.routes`。引擎启动走 [`Self::with_rules`]。
    #[cfg(test)]
    pub fn new(cfg: Arc<Config>, state: Arc<StateStore>, health_tx: mpsc::Sender<()>) -> Arc<Self> {
        let rules = Arc::new(RuleTable::new(cfg.routes.clone()));
        Self::with_rules(cfg, state, health_tx, rules)
    }

    /// 测试用构造入口：按给定规则表构造（生产引擎启动走 [`Self::with_rules_and_split`]）。
    #[cfg(test)]
    pub fn with_rules(
        cfg: Arc<Config>,
        state: Arc<StateStore>,
        health_tx: mpsc::Sender<()>,
        rules: Arc<RuleTable>,
    ) -> Arc<Self> {
        Self::with_rules_and_split(cfg, state, health_tx, rules, Arc::new(SplitMatcher::new()))
    }

    /// 按规则表与自动分流快照构造（引擎启动路径）。
    pub fn with_rules_and_split(
        cfg: Arc<Config>,
        state: Arc<StateStore>,
        health_tx: mpsc::Sender<()>,
        rules: Arc<RuleTable>,
        split: Arc<SplitMatcher>,
    ) -> Arc<Self> {
        let priorities = cfg.upstreams.iter().map(|u| u.priority).collect();
        let fake_ip_pool =
            crate::platform::tun_routes_spec::fake_ip_pool_from_config(&cfg.tun.fake_ip_pool);
        let kind_cache = cfg.upstreams.iter().map(|_| AtomicU8::new(0)).collect();
        let mut upstream_by_name: HashMap<String, Vec<usize>> =
            HashMap::with_capacity(cfg.upstreams.len());
        for (i, u) in cfg.upstreams.iter().enumerate() {
            upstream_by_name.entry(u.name.clone()).or_default().push(i);
        }
        let pool = PoolRuntime::with_rules(&cfg, state.clone(), rules.clone());
        let conn_limiter = Arc::new(ConnectionLimiter::new(cfg.general.max_connections));
        Arc::new(EngineCtx {
            cfg,
            state,
            health_tx,
            kind_cache,
            upstream_by_name,
            url_warned: AtomicBool::new(false),
            fake_ip_pool,
            candidates_cache: RwLock::new(None),
            priorities,
            pool,
            cf_miss_logged: Mutex::new(HashSet::new()),
            rules,
            conns: Arc::new(ConnRegistry::new()),
            split,
            conn_limiter,
            log_agg: LogAggregator::new(),
        })
    }

    /// 热更新转发规则（不重启监听、不重置日志）：换表 → 对齐命中统计 →
    /// 断开选路结论变了的在途连接 → 为新的 CF 优选规则补探测。
    ///
    /// 返回被断开的连接数；规则内容没变时什么都不做。
    pub fn set_rules(&self, rules: Vec<RouteRule>) -> usize {
        let Some((old, _)) = self.rules.replace(rules) else {
            return 0;
        };
        let (new_set, _) = self.rules.snapshot_set();
        let new = new_set.rules();
        self.pool.clear_rule_caches();
        self.state.realign_rules(&old, new);
        self.cf_miss_logged.lock().unwrap().clear();
        let cut = self
            .conns
            .rescan_with_split(&self.rules, &self.cfg, Some(&self.split));
        for rule in new
            .iter()
            .filter(|r| r.enabled && r.action == RouteAction::Cf && !r.host.contains('*'))
        {
            self.pool.ensure_host(rule);
        }
        let mut msg = format!("转发规则已更新（{} 条），即时生效", new.len());
        if cut > 0 {
            msg.push_str(&format!("；已断开 {cut} 个路由结果已变化的连接"));
        }
        self.log(LogLevel::Info, msg);
        cut
    }

    /// 当前启用的候选上游顺序（见 [`candidate_order`]）：已停用的上游不在列表里，
    /// 各转发路径（TCP / UDP / 规则测试）共用这一份。
    ///
    /// 结果按状态/启停代际缓存；返回共享 `Arc`，冷路径只做一次排序。
    pub fn candidates(&self) -> Arc<[usize]> {
        loop {
            let epoch = self.state.route_epoch();
            if let Some((cached_epoch, cached)) = self.candidates_cache.read().unwrap().as_ref()
                && *cached_epoch == epoch
            {
                return cached.clone();
            }
            let statuses = self.state.statuses();
            let enabled = self.state.enabled_flags();
            // 读取状态与启停期间若代际已变化，丢弃这组不一致的输入重新读取。
            if self.state.route_epoch() != epoch {
                continue;
            }
            let computed: Arc<[usize]> =
                candidate_order(&self.priorities, &statuses, &enabled).into();
            let mut cache = self.candidates_cache.write().unwrap();
            if self.state.route_epoch() == epoch {
                *cache = Some((epoch, computed.clone()));
                return computed;
            }
            // 写锁期间代际又变了：循环读取最新状态，不缓存旧结果。
        }
    }

    pub fn log(&self, level: LogLevel, msg: impl Into<String>) {
        self.state.log(level, msg);
    }

    /// 被动感知到上游不可用时立即标记 DOWN（滞后阈值之外的快速路径）。
    /// 返回状态是否发生了变化，用于控制日志噪音。
    pub fn mark_down(&self, idx: usize) -> bool {
        let thr = self.cfg.health.fail_threshold.max(1);
        self.state
            .update(idx, |u| {
                let changed = u.status != HealthStatus::Down;
                u.status = HealthStatus::Down;
                u.ok_streak = 0;
                u.fail_streak = u.fail_streak.max(thr);
                changed
            })
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::{LogLevel, StateStore};
    use crate::config::Config;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[test]
    fn rule_runtime_tracks_hits_ip_and_resets() {
        let mut cfg = Config::default();
        cfg.routes.push(crate::config::RouteRule {
            host: "a.example.com".into(),
            action: crate::config::RouteAction::Cf,
            ..Default::default()
        });
        let store = StateStore::new(&cfg);
        store.record_rule_hit(0);
        store.record_rule_hit(0);
        store.record_rule_ip(0, "104.18.33.45".parse().unwrap());
        let r = &store.snapshot().rules[0];
        assert_eq!(r.hits, 2);
        assert_eq!(r.last_ip.as_deref(), Some("104.18.33.45"));
        assert!(r.last_used.is_some());

        store.reset_stats();
        let r = &store.snapshot().rules[0];
        assert_eq!(r.hits, 0);
        assert!(r.last_ip.is_none());
    }

    #[test]
    fn rule_stats_follow_their_rule_when_the_table_is_rearranged() {
        let rule = |host: &str| crate::config::RouteRule {
            host: host.into(),
            action: crate::config::RouteAction::Direct,
            ..Default::default()
        };
        let cfg = Config {
            routes: vec![
                rule("a.example.com"),
                rule("b.example.com"),
                rule("c.example.com"),
            ],
            ..Default::default()
        };
        let store = StateStore::new(&cfg);
        store.record_rule_hit(0);
        store.record_rule_hit(0);
        store.record_rule_hit(2);

        // 最前面插入一条，后两条对调，a 的内容被改写
        let next = vec![
            rule("new.example.com"),
            rule("c.example.com"),
            rule("a.changed.example.com"),
            rule("b.example.com"),
        ];
        store.realign_rules(&cfg.routes, &next);
        let hits: Vec<u64> = store.snapshot().rules.iter().map(|r| r.hits).collect();
        assert_eq!(hits, vec![0, 1, 0, 0], "统计跟着规则走，被改写的规则清零");
        assert_eq!(store.snapshot().rules.len(), next.len());

        // 两条内容相同的规则：旧统计只被领走一次，不会复制成两份
        store.record_rule_hit(3);
        store.record_rule_hit(3);
        let twin = vec![rule("b.example.com"), rule("b.example.com")];
        store.realign_rules(&next, &twin);
        let hits: Vec<u64> = store.snapshot().rules.iter().map(|r| r.hits).collect();
        assert_eq!(hits, vec![2, 0]);
    }

    #[test]
    fn concurrent_rule_hits_are_atomic() {
        let mut cfg = Config::default();
        cfg.routes.push(crate::config::RouteRule {
            host: "a.example.com".into(),
            action: crate::config::RouteAction::Cf,
            ..Default::default()
        });
        let store = std::sync::Arc::new(StateStore::new(&cfg));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for _ in 0..1000 {
                        store.record_rule_hit(0);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.snapshot().rules[0].hits, 8000);
    }

    #[test]
    fn log_revision_tracks_changes_and_snapshot_without_logs() {
        let store = StateStore::new(&Config::default());
        let (r0, entries) = store.logs_snapshot();
        assert!(entries.is_empty());
        assert!(store.logs_snapshot_if_changed(r0).is_none());

        store.log(LogLevel::Info, "hello");
        let (r1, entries) = store.logs_snapshot();
        assert_ne!(r1, r0);
        assert_eq!(entries.len(), 1);
        assert!(store.logs_snapshot_if_changed(r0).is_some());
        assert!(store.logs_snapshot_if_changed(r1).is_none());
        assert!(store.snapshot_without_logs().logs.is_empty());

        store.clear_logs();
        let (r2, entries) = store.logs_snapshot();
        assert_ne!(r2, r1);
        assert!(entries.is_empty());
        assert!(store.logs_snapshot_if_changed(r1).is_some());
    }

    #[test]
    fn manual_testing_flag_survives_overlapping_tests() {
        let store = StateStore::new(&Config::default());
        assert!(!store.snapshot().upstreams[0].testing);

        // 「测试全部」与单点测试重叠：计数归零才算结束
        store.begin_testing(0);
        store.begin_testing(0);
        store.end_testing(0);
        assert!(store.snapshot().upstreams[0].testing);

        store.end_testing(0);
        store.end_testing(0); // 多余的 end 不应下溢出负数
        assert!(!store.snapshot().upstreams[0].testing);
    }

    mod timeline {
        use super::*;
        use crate::engine::state::{CellKind, CheckSample};

        fn sample(age_secs: u64, ok: bool) -> CheckSample {
            CheckSample {
                at: Instant::now() - Duration::from_secs(age_secs),
                stamp: "12:00:00".into(),
                latency_ms: if ok { Some(100) } else { None },
            }
        }

        /// 桶索引：age 越小越新，最新桶在末尾（渲染时最新在右）。
        fn bucket(age_secs: u64) -> usize {
            120 - 1 - (age_secs / 10) as usize
        }

        #[test]
        fn drops_samples_older_than_20_minute_window() {
            let store = StateStore::new(&Config::default());
            store.record_timeline(0, sample(25 * 60, true));
            let snap = store.timeline_snapshot();
            assert!(snap[0].iter().all(|c| c.kind == CellKind::Empty));
        }

        #[test]
        fn buckets_by_10s_windows_and_classifies_kinds() {
            let store = StateStore::new(&Config::default());
            store.record_timeline(0, sample(5, true));
            store.record_timeline(0, sample(12, true));
            store.record_timeline(0, sample(18, false));
            store.record_timeline(0, sample(45, false));
            store.record_timeline(0, sample(48, false));

            let snap = store.timeline_snapshot();
            assert_eq!(snap[0][bucket(5)].kind, CellKind::AllOk);
            assert_eq!(snap[0][bucket(12)].kind, CellKind::Mixed);
            assert_eq!(snap[0][bucket(45)].kind, CellKind::AllFail);
            assert_eq!(snap[0][bucket(90)].kind, CellKind::Empty);
            // 混合格保留原始样本供悬停展示
            assert_eq!(snap[0][bucket(12)].samples.len(), 2);
        }

        #[test]
        fn caps_backlog_at_240_samples() {
            let store = StateStore::new(&Config::default());
            for _ in 0..241 {
                store.record_timeline(0, sample(0, true));
            }
            let snap = store.timeline_snapshot();
            let total: usize = snap[0].iter().map(|c| c.samples.len()).sum();
            assert_eq!(total, 240);
        }

        #[test]
        fn per_upstream_queues_are_independent() {
            let store = StateStore::new(&Config::default());
            store.record_timeline(0, sample(5, true));
            let snap = store.timeline_snapshot();
            assert_eq!(
                snap[1].iter().filter(|c| c.kind != CellKind::Empty).count(),
                0
            );
            let _ = VecDeque::<()>::new(); // VecDeque 由实现引入，此处防误删导入
            let _ = &Mutex::new(());
        }
    }
}
