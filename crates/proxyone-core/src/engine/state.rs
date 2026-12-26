//! 引擎与 GUI 之间共享的状态：快照、日志、上游运行信息与引擎上下文。
//! 日志落盘见 [`super::filelog`]。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::rules::{ConnRegistry, RuleTable};
use crate::config::{Config, RouteAction, RouteRule};

use super::cf::{PoolRuntime, PoolStatus};
use super::filelog::{LogLine, LogSink};
use super::limits::ConnectionLimiter;
use super::log_agg::LogAggregator;
use super::router::candidate_order;
use super::upstream::ResolvedKind;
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
    /// 各转发规则命中统计（按配置索引对齐）
    rule_runtime: Mutex<Vec<RuleRuntime>>,
    /// 内存日志环（容量固定，满时 O(1) 覆盖最旧一条）；写线程也共享以输出丢弃摘要
    logs: Arc<Mutex<VecDeque<LogEntry>>>,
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
        let timeline = Mutex::new(
            cfg.upstreams
                .iter()
                .map(|_| VecDeque::with_capacity(TIMELINE_CAP))
                .collect(),
        );
        let logs = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_CAP)));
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
            rule_runtime: Mutex::new(vec![RuleRuntime::default(); cfg.routes.len()]),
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
            .map(|e| e.load(Ordering::Relaxed))
            .collect()
    }

    /// 是否还有启用的上游。全部停用时路由按「零上游」处理：未命中规则的连接直连。
    pub fn any_enabled(&self) -> bool {
        self.enabled.iter().any(|e| e.load(Ordering::Relaxed))
    }

    /// 启停一个上游：之后的新连接立刻按新状态选路，在途连接不受影响。
    pub fn set_upstream_enabled(&self, idx: usize, on: bool) {
        if let Some(e) = self.enabled.get(idx) {
            e.store(on, Ordering::Relaxed);
        }
        self.update(idx, |u| u.disabled = !on);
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
        let mut rules = self.rule_runtime.lock().unwrap();
        let prev = std::mem::take(&mut *rules);
        let mut used = vec![false; old.len()];
        rules.resize(new.len(), RuleRuntime::default());
        for (rt, rule) in rules.iter_mut().zip(new) {
            let Some(j) = (0..old.len()).find(|&j| !used[j] && old[j] == *rule) else {
                continue;
            };
            used[j] = true;
            if let Some(before) = prev.get(j) {
                *rt = before.clone();
            }
        }
    }

    /// 记录一次规则命中（进入规则分支即计一次，包含后续回落）。
    pub fn record_rule_hit(&self, idx: usize) {
        let mut rules = self.rule_runtime.lock().unwrap();
        if let Some(r) = rules.get_mut(idx) {
            r.hits = r.hits.saturating_add(1);
            r.last_used = Some(now_string());
        }
    }

    /// 记录某条 CF 规则最近一次成功拨号的优选 IP。
    pub fn record_rule_ip(&self, idx: usize, ip: std::net::IpAddr) {
        let mut rules = self.rule_runtime.lock().unwrap();
        if let Some(r) = rules.get_mut(idx) {
            r.last_ip = Some(ip.to_string());
        }
    }

    /// 记录单条规则的手动测试结果（✅/❌ 摘要，卡片回显）。
    pub fn record_rule_test(&self, idx: usize, desc: String) {
        let mut rules = self.rule_runtime.lock().unwrap();
        if let Some(r) = rules.get_mut(idx) {
            r.last_test = Some(desc);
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
            let mut rules = self.rule_runtime.lock().unwrap();
            for r in rules.iter_mut() {
                *r = RuleRuntime::default();
            }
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
            logs.push_back(LogEntry {
                time,
                level,
                msg: msg.clone(),
            });
            while logs.len() > LOG_CAP {
                logs.pop_front();
            }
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
        let out = f(u);
        if let Some(cache) = self.status_cache.get(idx) {
            cache.store(status_code(u.status), Ordering::Relaxed);
        }
        Some(out)
    }

    pub fn clear_logs(&self) {
        self.logs.lock().unwrap().clear();
    }

    pub fn statuses(&self) -> Vec<HealthStatus> {
        self.status_cache
            .iter()
            .map(|s| status_from_code(s.load(Ordering::Relaxed)))
            .collect()
    }

    /// 记录最近一次成功服务的上游；返回值表示「活跃上游是否发生变化」。
    pub fn set_active(&self, name: &str) -> bool {
        let mut snap = self.snap.lock().unwrap();
        let changed = snap.active.as_deref() != Some(name);
        if changed {
            snap.active = Some(name.to_string());
        }
        changed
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
        snap.rules = self.rule_runtime.lock().unwrap().clone();
        snap.logs = self.logs.lock().unwrap().iter().cloned().collect();
        snap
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
    pub kind_cache: Mutex<HashMap<String, ResolvedKind>>,
    pub url_warned: AtomicBool,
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
        let pool = PoolRuntime::with_rules(&cfg, state.clone(), rules.clone());
        let conn_limiter = Arc::new(ConnectionLimiter::new(cfg.general.max_connections));
        Arc::new(EngineCtx {
            cfg,
            state,
            health_tx,
            kind_cache: Mutex::new(HashMap::new()),
            url_warned: AtomicBool::new(false),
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
        let (new, _) = self.rules.snapshot();
        self.pool.clear_rule_caches();
        self.state.realign_rules(&old, &new);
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
    pub fn candidates(&self) -> Vec<usize> {
        let priorities: Vec<i32> = self.cfg.upstreams.iter().map(|u| u.priority).collect();
        candidate_order(
            &priorities,
            &self.state.statuses(),
            &self.state.enabled_flags(),
        )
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
    use super::StateStore;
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
