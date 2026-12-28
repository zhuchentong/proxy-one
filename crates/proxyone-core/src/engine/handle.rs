//! 引擎生命周期：在后台线程中运行 tokio runtime，并提供启动/停止控制。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::config::{Config, RouteRule};
use crate::platform::tun_embed::{self, TunEmbedHandle};
use crate::platform::tun_exempt::ExemptWatcher;
use crate::platform::tun_routes_spec::TunRouteSpec;
use crate::split::{SplitLoadReport, SplitMatcher};

use super::health;
use super::rules::RuleTable;
use super::server;
use super::state::{EngineCtx, LogLevel, Phase, StateStore};

struct Worker {
    stop_tx: watch::Sender<bool>,
    done_rx: std::sync::mpsc::Receiver<()>,
}

pub struct EngineHandle {
    state: Arc<StateStore>,
    worker: Option<Worker>,
    test_tx: Option<mpsc::UnboundedSender<()>>,
    pool_tx: Option<mpsc::UnboundedSender<()>>,
    rule_test_tx: Option<mpsc::UnboundedSender<usize>>,
    /// 规则热更新通道：把新规则表交给运行中的引擎（不在 = 引擎未运行）。
    rules_tx: Option<mpsc::UnboundedSender<(Vec<RouteRule>, std::sync::mpsc::Sender<usize>)>>,
    /// 自动分流快照；daemon 与引擎共享同一个 Arc，以便下载更新后新连接即时生效。
    split: Arc<SplitMatcher>,
}

impl EngineHandle {
    pub fn new(cfg: &Config) -> Self {
        let split = Arc::new(SplitMatcher::new());
        split.reload(&cfg.split_routing);
        Self::new_with_split(cfg, split)
    }

    /// 使用外部共享的自动分流快照构造（daemon 用它统一更新状态与引擎）。
    pub fn new_with_split(cfg: &Config, split: Arc<SplitMatcher>) -> Self {
        EngineHandle {
            state: Arc::new(StateStore::new(cfg)),
            worker: None,
            test_tx: None,
            pool_tx: None,
            rule_test_tx: None,
            rules_tx: None,
            split,
        }
    }

    pub fn split_matcher(&self) -> Arc<SplitMatcher> {
        self.split.clone()
    }

    /// 重新加载自动分流数据；返回加载报告供 daemon 更新状态/日志。
    pub fn reload_split(&self, cfg: &Config) -> SplitLoadReport {
        self.split.reload(&cfg.split_routing)
    }

    /// 触发一次 CF 优选池的手动刷新（引擎运行中才有效）。
    pub fn refresh_pool(&self) {
        if let Some(tx) = &self.pool_tx {
            let _ = tx.send(());
        }
    }

    /// 触发一次全部上游的并发连通性测试（引擎运行中才有效）。
    pub fn test_all(&self) {
        if let Some(tx) = &self.test_tx {
            let _ = tx.send(());
        }
    }

    /// 触发单条转发规则的连通性测试（引擎运行中才有效）。
    pub fn test_rule(&self, idx: usize) {
        if let Some(tx) = &self.rule_test_tx {
            let _ = tx.send(idx);
        }
    }

    pub fn snapshot(&self) -> super::state::Snapshot {
        self.state.snapshot()
    }

    /// 不含日志的快照；daemon 的 RuntimeView 用独立日志通道，无需重复复制日志环。
    pub fn snapshot_without_logs(&self) -> super::state::Snapshot {
        self.state.snapshot_without_logs()
    }

    /// 日志环当前代次与全部内容（首次/强制重置时使用）。
    pub fn logs_snapshot(&self) -> (u64, Vec<super::state::LogEntry>) {
        self.state.logs_snapshot()
    }

    /// 日志环当前代次与内容（仅在需要同步时调用）。
    pub fn logs_snapshot_if_changed(
        &self,
        since: u64,
    ) -> Option<(u64, Vec<super::state::LogEntry>)> {
        self.state.logs_snapshot_if_changed(since)
    }

    /// 健康检查时间线快照：每上游 120 个 10s 格（最近 20 分钟）。
    pub fn timeline_snapshot(&self) -> Vec<Vec<super::state::TimelineCell>> {
        self.state.timeline_snapshot()
    }

    pub fn clear_logs(&self) {
        self.state.clear_logs();
    }

    /// 清零本次会话的统计（累计流量/连接数、速率与峰值、检查计数）。
    pub fn reset_stats(&self) {
        self.state.reset_stats();
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state.phase(), Phase::Running | Phase::Starting)
    }

    pub fn start(&mut self, mut cfg: Config) {
        // 引擎线程可能已自行结束（例如端口绑定失败），此时允许重新启动。
        let finished = self
            .worker
            .as_ref()
            .map(|w| w.done_rx.try_recv().is_ok())
            .unwrap_or(false);
        if finished {
            self.worker = None;
        }
        if self.worker.is_some() {
            self.state.log(LogLevel::Warn, "引擎已在运行，忽略重复启动");
            return;
        }

        // 规则放进可替换的规则表：启动配置里的规则表从此为空，选路只读规则表。
        let rules = std::mem::take(&mut cfg.routes);
        let cfg = Arc::new(cfg);
        self.state = Arc::new(StateStore::new(&cfg));
        self.state.realign_rules(&[], &rules);
        let state = self.state.clone();
        state.log(
            LogLevel::Info,
            format!(
                "启动引擎：监听 {}，上游 {} 个",
                cfg.general.listen,
                cfg.upstreams.len()
            ),
        );

        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (test_tx, test_rx) = mpsc::unbounded_channel();
        let (pool_tx, pool_rx) = mpsc::unbounded_channel();
        let (rule_test_tx, rule_test_rx) = mpsc::unbounded_channel();
        let (rules_tx, rules_rx) = mpsc::unbounded_channel();
        let split = self.split.clone();
        let channels = EngineChannels {
            test_rx,
            pool_rx,
            rule_test_rx,
            rules_rx,
            stop_rx,
        };
        let spawn_result = std::thread::Builder::new()
            .name("proxyone-engine".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        state.log(LogLevel::Error, format!("tokio runtime 创建失败: {e}"));
                        let _ = done_tx.send(());
                        return;
                    }
                };
                rt.block_on(engine_main(cfg, state, rules, split, channels));
                rt.shutdown_timeout(Duration::from_secs(1));
                let _ = done_tx.send(());
            });
        match spawn_result {
            Ok(_join) => {
                self.worker = Some(Worker { stop_tx, done_rx });
                self.test_tx = Some(test_tx);
                self.pool_tx = Some(pool_tx);
                self.rule_test_tx = Some(rule_test_tx);
                self.rules_tx = Some(rules_tx);
            }
            Err(e) => {
                self.state
                    .log(LogLevel::Error, format!("引擎线程创建失败: {e}"));
            }
        }
    }

    /// 热更新转发规则：规则表整体替换，不重启监听；返回被断开的连接数。
    ///
    /// 引擎没在运行（或引擎线程没有应答）时返回 `None`，调用方改走重启。
    pub fn set_rules(&self, rules: Vec<RouteRule>) -> Option<usize> {
        let tx = self.rules_tx.as_ref()?;
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        tx.send((rules, reply_tx)).ok()?;
        reply_rx.recv_timeout(Duration::from_secs(2)).ok()
    }

    /// 让引擎从 `old` 切换到 `new`；`restart` 为 true 且引擎在运行时才会动引擎。
    ///
    /// 只有转发规则不同 → 热更新（[`Self::set_rules`]）；只有上游的启停标记不同 →
    /// 拨动运行时开关（[`Self::apply_upstream_toggles`]）；其余情况（或引擎没应答）→ 停/启。
    /// 返回 `(是否重启了引擎, 是否即时生效)`；没动引擎时两者都是 false。
    pub fn apply_config(&mut self, old: &Config, new: &Config, restart: bool) -> (bool, bool) {
        if !restart {
            return (false, false);
        }
        let toggles = crate::config::upstream_enabled_toggles(old, new);
        if !self.is_running() {
            // 引擎没在运行：只把开关同步给状态（界面的「已停用」标记立刻跟上），
            // 下次启动会按新配置重建状态
            if let Some(toggles) = toggles {
                self.apply_upstream_toggles(old, &toggles);
            }
            return (false, false);
        }
        if crate::config::only_rules_differ(old, new)
            && self.set_rules(new.routes.clone()).is_some()
        {
            return (false, true);
        }
        if let Some(toggles) = toggles
            && !toggles.is_empty()
        {
            self.apply_upstream_toggles(old, &toggles);
            return (false, true);
        }
        if old.split_routing != new.split_routing {
            self.split.reload(&new.split_routing);
        }
        self.stop();
        self.start(new.clone());
        (true, false)
    }

    /// 上游启停即时生效：只拨运行时开关，不停监听、不断连接、不重置日志。
    /// `toggles` 是相对 `old` 变化了的 `(序号, 是否启用)`，名称取自 `old`（启停不改名）。
    fn apply_upstream_toggles(&self, old: &Config, toggles: &[(usize, bool)]) {
        for &(idx, on) in toggles {
            self.state.set_upstream_enabled(idx, on);
            let name = old.upstreams.get(idx).map_or("?", |u| u.name.as_str());
            if on {
                self.state.log(
                    LogLevel::Ok,
                    format!("▶ 上游 [{name}] 已启用：新连接恢复经过它"),
                );
            } else {
                self.state.log(
                    LogLevel::Info,
                    format!("⏸ 上游 [{name}] 已停用：新连接不再经过它，在途连接不受影响"),
                );
            }
        }
        if !self.state.any_enabled() {
            self.state
                .log(LogLevel::Warn, "全部上游已停用：未命中转发规则的连接将直连");
        }
    }

    /// 停止引擎并等待线程退出；线程卡死时最多阻塞 8 秒后放弃等待。
    pub fn stop(&mut self) {
        self.test_tx = None;
        self.pool_tx = None;
        self.rule_test_tx = None;
        self.rules_tx = None;
        if let Some(w) = self.worker.take() {
            let _ = w.stop_tx.send(true);
            let _ = w.done_rx.recv_timeout(Duration::from_secs(8));
        }
    }
}

/// TUN 运行期句柄：数据面、路由规格、上游出站豁免（无回环上游时是不碰 nft 的空壳）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct TunRuntime {
    embed: TunEmbedHandle,
    spec: TunRouteSpec,
    exempt: Arc<ExemptWatcher>,
    bypass: Arc<crate::platform::tun_bypass::BypassWatcher>,
}

/// TUN 收尾：停数据面（含排水窗口）→ 出站 mark 清零 → 清上游出站豁免 → 路由逆序还原。
///
/// 顺序保证：cancel 后 mark 仍非零的窗口内，引擎直连流量打标走旁路表（安全）；
/// mark 清零必须在路由 revert 之前完成，否则未打标流量会落进残留的拆分路由。
async fn tun_release(
    embed: Option<TunEmbedHandle>,
    spec: &TunRouteSpec,
    exempt: Option<&ExemptWatcher>,
    drain_secs: u64,
    state: &Arc<StateStore>,
) {
    if let Some(h) = embed
        && let Err(e) = crate::platform::tun_embed::stop(h, drain_secs).await
    {
        state.log(LogLevel::Warn, format!("TUN 数据面停止异常: {e}"));
    }
    super::egress::deactivate();
    // Windows：TUN 适配器 DNS 是接管期产物（适配器销毁即消失），这里只清缓存；
    // 清理失败忽略——适配器可能已随进程死亡消失
    #[cfg(target_os = "windows")]
    {
        let _ = crate::platform::tun_dns::clear_tun_dns(&spec.tun_name);
        let _ = crate::platform::tun_dns::flush_dns_cache();
    }
    if let Some(w) = exempt {
        w.teardown().await;
    }
    match crate::platform::tun_routes::revert(spec).await {
        Ok(()) => state.log(LogLevel::Info, "TUN 已关闭：路由已还原，网络恢复直连"),
        Err(e) => state.log(
            LogLevel::Warn,
            format!("TUN 路由还原异常: {e}（可手动核查系统路由表）"),
        ),
    }
    // fake-IP 池内不该留下任何 bypass 路由（含之前会话的残留）：关闭时一并清理
    #[cfg(target_os = "windows")]
    purge_fake_ip_routes(spec, state);
}

/// 清掉 fake-IP 池内残留的 bypass 路由（TUN 启用与关闭时各一次）；有条数才记日志。
#[cfg(target_os = "windows")]
fn purge_fake_ip_routes(spec: &TunRouteSpec, state: &Arc<StateStore>) {
    let purged = crate::platform::tun_routes::purge_fake_ip_bypass(spec);
    if purged > 0 {
        state.log(
            LogLevel::Info,
            format!("TUN 路由：已清理 {purged} 条残留在 fake-IP 池内的 bypass 路由"),
        );
    }
}

async fn tun_teardown(rt: TunRuntime, drain_secs: u64, state: &Arc<StateStore>) {
    // 先停旁路同步，避免 watcher 的 tick 与 revert 竞争
    rt.bypass.teardown().await;
    tun_release(
        Some(rt.embed),
        &rt.spec,
        Some(&rt.exempt),
        drain_secs,
        state,
    )
    .await;
}

/// 数据面起步稳定窗口（自数据面启动起算）。新建的适配器偶尔会在起步阶段被系统
/// 重新配置：真机回归里设备启动 1.8s 后被 PnP 重配 → 读包 EOF → 数据面退出，而
/// 此时拆分路由已装、DNS 已接管，照常宣布启用就是全机断网。窗口内退出按可重试
/// 失败回滚。
const DATA_PLANE_SETTLE: Duration = Duration::from_secs(3);
/// 数据面在启用过程中退出时的总尝试次数。
const TUN_SETUP_TRIES: usize = 3;
/// 重试前给适配器删除与重建留出的间隔。
const TUN_RETRY_DELAY: Duration = Duration::from_secs(3);

/// 数据面退出监视：TUN 运行期间数据面意外退出（适配器被系统重置、设备读包失败……）
/// 时，路由与 DNS 接管仍在却没有人转发，等于全机断网——立刻把原因送进 TUN 回滚
/// 通道。引擎停止或看门狗已先行回滚时，随后的退出属正常收尾，不报。
async fn watch_data_plane(
    mut exit: watch::Receiver<Option<String>>,
    abort_tx: watch::Sender<String>,
    mut abort_rx: watch::Receiver<String>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let exited = tokio::select! {
            _ = stop.changed() => return,
            _ = abort_rx.changed() => return,
            // 发送端随任务一起消失却没留下退出信息（任务 panic 等）同样算退出；
            // 不收口的话 changed() 会立刻连续返回错误，这里就会空转
            r = exit.changed() => r.is_err(),
        };
        let reason = match exit.borrow().clone() {
            Some(reason) => Some(reason),
            None if exited => Some("任务异常结束".to_string()),
            None => None,
        };
        if let Some(reason) = reason
            && !*stop.borrow()
            && abort_rx.borrow().is_empty()
        {
            let _ = abort_tx.send(format!("数据面异常退出（{reason}）"));
            return;
        }
    }
}

/// 带重试的启用序列：只有「数据面在启用过程中退出」（系统侧重建适配器的偶发
/// 竞态，见 [`tun_embed::DataPlaneExited`]）回滚后重试，其余失败原样返回。
async fn tun_setup_with_retry(
    cfg: &Arc<Config>,
    state: &Arc<StateStore>,
) -> std::io::Result<TunRuntime> {
    let mut attempt = 1;
    loop {
        match tun_setup(cfg, state).await {
            Err(e) if tun_embed::is_data_plane_exit(&e) && attempt < TUN_SETUP_TRIES => {
                state.log(
                    LogLevel::Warn,
                    format!(
                        "{e}，{} 秒后重建适配器重试（第 {attempt}/{} 次未成功）",
                        TUN_RETRY_DELAY.as_secs(),
                        TUN_SETUP_TRIES
                    ),
                );
                attempt += 1;
                tokio::time::sleep(TUN_RETRY_DELAY).await;
            }
            other => return other,
        }
    }
}

/// 串行应用规则热更新：每条更新在引擎线程里完成后才答复调用方。
async fn rules_loop(
    ctx: Arc<EngineCtx>,
    mut rx: mpsc::UnboundedReceiver<(Vec<RouteRule>, std::sync::mpsc::Sender<usize>)>,
) {
    while let Some((rules, reply)) = rx.recv().await {
        let cut = ctx.set_rules(rules);
        let _ = reply.send(cut);
    }
}

/// 引擎线程这头的各个控制通道；发送端留在 [`EngineHandle`] 上。
struct EngineChannels {
    test_rx: mpsc::UnboundedReceiver<()>,
    pool_rx: mpsc::UnboundedReceiver<()>,
    rule_test_rx: mpsc::UnboundedReceiver<usize>,
    rules_rx: mpsc::UnboundedReceiver<(Vec<RouteRule>, std::sync::mpsc::Sender<usize>)>,
    stop_rx: watch::Receiver<bool>,
}

async fn engine_main(
    cfg: Arc<Config>,
    state: Arc<StateStore>,
    rules: Vec<RouteRule>,
    split: Arc<SplitMatcher>,
    channels: EngineChannels,
) {
    let EngineChannels {
        test_rx,
        pool_rx,
        rule_test_rx,
        rules_rx,
        mut stop_rx,
    } = channels;
    state.set_phase(Phase::Starting, &cfg.general.listen, None);
    let listener = match TcpListener::bind(&cfg.general.listen).await {
        Ok(l) => l,
        Err(e) => {
            state.log(
                LogLevel::Error,
                format!("监听 {} 失败: {e}", cfg.general.listen),
            );
            state.set_phase(Phase::BindFailed, &cfg.general.listen, Some(format!("{e}")));
            return;
        }
    };
    let addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| cfg.general.listen.clone());

    let (health_tx, health_rx) = mpsc::channel(1);
    let rule_count = rules.len();
    let ctx = EngineCtx::with_rules_and_split(
        cfg.clone(),
        state.clone(),
        health_tx.clone(),
        Arc::new(RuleTable::new(rules)),
        split.clone(),
    );

    state.set_phase(Phase::Running, &addr, None);
    state.log(
        LogLevel::Ok,
        format!("✅ 开始监听 {addr}（HTTP + SOCKS5 混合入口）"),
    );
    state.log(
        LogLevel::Info,
        format!(
            "连接上限 {}（0=不限制），握手超时 {}s",
            if cfg.general.max_connections == 0 {
                "不限制".into()
            } else {
                cfg.general.max_connections.to_string()
            },
            cfg.general.handshake_timeout_secs
        ),
    );
    if let Some(w) = crate::platform::fd_limit::fd_limit_warning(
        cfg.general.max_connections,
        crate::platform::fd_limit::soft_nofile_limit(),
    ) {
        state.log(LogLevel::Warn, w);
    }
    let disabled = cfg.upstreams.iter().filter(|u| !u.enabled).count();
    if cfg.upstreams.is_empty() {
        state.log(LogLevel::Warn, "未配置任何上游，请求将全部直连");
    } else if disabled == cfg.upstreams.len() {
        state.log(
            LogLevel::Warn,
            format!("全部 {disabled} 个上游已停用，未命中转发规则的请求将直连"),
        );
    } else if disabled > 0 {
        state.log(
            LogLevel::Info,
            format!("已停用 {disabled} 个上游（首页开关可重新启用）"),
        );
    }
    if rule_count > 0 {
        state.log(
            LogLevel::Info,
            format!("转发规则 {rule_count} 条（first-match）"),
        );
    }
    if cfg.split_routing.enabled {
        let report = split.snapshot().report.clone();
        state.log(
            LogLevel::Info,
            format!(
                "自动分流已启用：gfwlist {}，GeoSite {}，GeoIP {}",
                if report.gfwlist_loaded {
                    "已加载"
                } else {
                    "缺失"
                },
                if report.geosite_loaded {
                    "已加载"
                } else {
                    "缺失"
                },
                if report.geoip_loaded {
                    "已加载"
                } else {
                    "缺失"
                },
            ),
        );
        for msg in &report.messages {
            state.log(LogLevel::Warn, format!("自动分流：{msg}"));
        }
    }

    let srv = tokio::spawn(server::run(listener, ctx.clone(), stop_rx.clone()));
    let hlth = tokio::spawn(health::run(
        ctx.clone(),
        health_rx,
        test_rx,
        stop_rx.clone(),
    ));
    let rates = tokio::spawn(super::rates::run(ctx.clone(), stop_rx.clone()));
    let cf = tokio::spawn(super::cf::run(ctx.pool.clone(), stop_rx.clone(), pool_rx));
    let rule_test = tokio::spawn(super::ruletest::run(
        ctx.clone(),
        rule_test_rx,
        stop_rx.clone(),
    ));
    let rules_task = tokio::spawn(rules_loop(ctx.clone(), rules_rx));
    let _ = health_tx.try_send(()); // 启动即做一轮健康检查

    // ---- TUN 模式：前置检查 → 数据面 + 路由 + 出站打标 + 上游豁免（失败降级为纯代理模式） ----
    let mut tun: Option<TunRuntime> = None;
    // 看门狗的回滚请求（非空原因）；发送端由本函数持有，接收端不会因通道关闭而报错
    let (tun_abort_tx, mut tun_abort_rx) = watch::channel(String::new());
    if cfg.tun.enabled && cfg.general.sysproxy {
        state.log(
            LogLevel::Warn,
            "⛔ TUN 未启用：TUN 与系统代理（sysproxy）互斥（同时启用会造成链路叠加），请关闭系统代理后重启引擎；当前以普通代理模式运行",
        );
    } else if cfg.tun.enabled {
        // 前置检查先行：其他 TUN / VPN 已接管默认流量，或无法确认时，一律不装路由
        match crate::platform::tun_routes::preflight(&cfg.tun).await {
            Ok(v) if !v.is_clear() => state.log(
                LogLevel::Warn,
                format!(
                    "⛔ TUN 未启用：检测到其他 TUN/VPN 正在接管流量（{}），为避免路由相互覆盖已拒绝启用。关闭它们后重启引擎即可；当前以普通代理模式运行",
                    v.conflicts.join("；")
                ),
            ),
            Err(e) => state.log(
                LogLevel::Warn,
                format!(
                    "TUN 未启用：前置检查无法完成（{e}），不能确认与其他 TUN/VPN 不冲突，已跳过；当前以普通代理模式运行"
                ),
            ),
            Ok(v) => {
                if !v.coexisting.is_empty() {
                    state.log(
                        LogLevel::Info,
                        format!(
                            "TUN 前置检查通过：{} 未接管默认流量，可共存",
                            v.coexisting.join("、")
                        ),
                    );
                }
                match tun_setup_with_retry(&cfg, &state).await {
                    Ok(rt) => {
                        state.log(
                            LogLevel::Ok,
                            format!(
                                "🌐 TUN 已启用：设备 {}，旁路 fwmark {} → 表 {}，fake-IP {}，会话上限 {}，TCP/UDP 超时 {}s/{}s",
                                rt.spec.tun_name,
                                rt.spec.fwmark,
                                rt.spec.table,
                                cfg.tun.fake_ip_pool,
                                cfg.tun.max_sessions,
                                cfg.tun.tcp_timeout_secs,
                                cfg.tun.udp_timeout
                            ),
                        );
                        let icmp_mode = if !cfg!(target_os = "linux") {
                            "仅合成应答（当前平台不支持直连转发）"
                        } else if !cfg.tun.icmp_forward {
                            "仅合成应答（icmp_forward=false）"
                        } else if cfg.tun.fwmark == 0 {
                            "仅合成应答（fwmark=0，无法直连转发）"
                        } else {
                            "Linux 直连转发（真实单播）+ 合成应答（fake-IP/非单播）"
                        };
                        state.log(LogLevel::Info, format!("TUN ICMP 模式：{icmp_mode}"));
                        if cfg.general.max_connections != 0
                            && cfg.tun.max_sessions > cfg.general.max_connections
                        {
                            state.log(
                                LogLevel::Warn,
                                format!(
                                    "TUN 会话上限 {} 大于 max_connections {}；内部回环连接同样计入连接许可，可能提前触发限流",
                                    cfg.tun.max_sessions, cfg.general.max_connections
                                ),
                            );
                        }
                        // 数据面运行期意外退出（适配器被系统重置、设备读包失败……）：路由与
                        // DNS 接管还在却没人转发，等于全机断网——必须立刻回滚
                        tokio::spawn(watch_data_plane(
                            rt.embed.exit_watcher(),
                            tun_abort_tx.clone(),
                            tun_abort_rx.clone(),
                            stop_rx.clone(),
                        ));
                        // 上游豁免周期刷新（上游重启后规则自动重装）+ 环路看门狗
                        tokio::spawn(rt.exempt.clone().run(stop_rx.clone()));
                        // 旁路表周期同步（对照 main 表 reassert/清理；Windows 为空壳）
                        tokio::spawn(rt.bypass.clone().run(stop_rx.clone()));
                        tokio::spawn(super::tun_watch::run(
                            ctx.clone(),
                            tun_abort_tx.clone(),
                            stop_rx.clone(),
                        ));
                        tun = Some(rt);
                    }
                    Err(e) => {
                        state.log(
                            LogLevel::Error,
                            format!("TUN 启用失败: {e}（入口继续提供代理服务）"),
                        );
                    }
                }
            }
        }
    }

    loop {
        tokio::select! {
            _ = stop_rx.changed() => break,
            _ = tun_abort_rx.changed() => {
                let reason = tun_abort_rx.borrow_and_update().clone();
                if reason.is_empty() {
                    continue;
                }
                state.log(
                    LogLevel::Error,
                    format!(
                        "⛔ TUN 已自动关闭：{reason}。网络已恢复直连，引擎继续以普通代理模式运行（不会自动重试）"
                    ),
                );
                if let Some(rt) = tun.take() {
                    tun_teardown(rt, 0, &state).await;
                }
            }
        }
    }
    state.log(LogLevel::Info, "收到停止命令，正在退出…");
    state.set_phase(Phase::Stopping, &addr, None);
    if let Some(rt) = tun.take() {
        tun_teardown(rt, cfg.tun.drain_secs, &state).await;
    }
    srv.abort();
    hlth.abort();
    rates.abort();
    cf.abort();
    rule_test.abort();
    rules_task.abort();
    tokio::time::sleep(Duration::from_millis(150)).await;
    state.log(LogLevel::Info, "引擎已停止");
    state.set_phase(Phase::Stopped, &addr, None);
}

/// TUN 启用序列：权限 / 残留清理 / 基线 → 路由 pre → 上游豁免 → 数据面 →
/// 路由 post → 自检。
///
/// 任一步失败都经 [`tun_release`] 回滚已完成步骤（停数据面 / 打标清零 /
/// 豁免清理 / 路由还原），不留「路由已拆分但数据面未启动」的半死状态。
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn tun_setup(cfg: &Arc<Config>, state: &Arc<StateStore>) -> std::io::Result<TunRuntime> {
    use crate::platform::{tun_auth, tun_embed, tun_env, tun_exempt, tun_routes};

    let t = &cfg.tun;
    if !tun_embed::has_cap_net_admin() {
        let hint = tun_auth::grant_hint();
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            if hint.is_empty() {
                "TUN 权限不足".to_string()
            } else {
                hint
            },
        ));
    }
    if !tun_env::has_tun_device() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            tun_env::tun_device_hint(),
        ));
    }
    for advisory in tun_env::environment_advisories() {
        state.log(LogLevel::Warn, advisory);
    }
    let (spec_opt, warns) =
        TunRouteSpec::from_config(t, crate::platform::tun_routes_spec::detect_default());
    let Some(spec) = spec_opt else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "未探测到 IPv4 默认路由",
        ));
    };
    for w in warns {
        state.log(LogLevel::Warn, w);
    }
    // 上次崩溃留下的豁免表：此时 TUN 已不在，规则只会给本机上游流量白白打标
    if let Ok(Err(e)) = tokio::task::spawn_blocking(tun_exempt::clear_stale_table).await {
        state.log(
            LogLevel::Warn,
            format!("清理上次残留的 TUN 豁免表失败：{e}"),
        );
    }
    // 基线不致命：只用来区分「自检失败是 TUN 造成的」与「链路本来就不通」
    let baseline_ok = matches!(
        super::tun_gate::baseline(cfg).await,
        Ok(c) if super::tun_gate::reachable(c)
    );
    // 顺序关键：① 打标/绑定 + pre（不依赖设备）→ ② 上游出站豁免
    // → ③ 启动数据面（创建 TUN 设备）→ ④ 拆分路由（post，设备就绪后安装）。
    // pre 与豁免先行消除空窗：数据面一旦产生流量，本机旁路立即生效。
    #[cfg(target_os = "linux")]
    super::egress::set_egress_mark(t.fwmark);
    #[cfg(target_os = "windows")]
    {
        let idx = tun_routes::dev_ifindex(&spec.dev).map_err(|e| {
            std::io::Error::new(e.kind(), format!("探测物理出口接口 {spec:?} 失败: {e}"))
        })?;
        super::egress::set_egress_iface(idx);
    }
    if let Err(e) = tun_routes::pre_apply(&spec).await {
        tun_release(None, &spec, None, 0, state).await;
        return Err(e);
    }
    // 旁路表已建：立即做首次同步（同步失败只记告警，不阻断启用）
    #[cfg(target_os = "linux")]
    {
        let report = tun_routes::sync_bypass_initial(&spec).await;
        if !report.is_empty() {
            state.log(LogLevel::Info, report.summary());
        }
    }
    // 上次会话（异常退出后归属账本丢失）残留在 fake-IP 池内的 bypass 路由是黑洞：
    // 先清掉，再起数据面
    #[cfg(target_os = "windows")]
    purge_fake_ip_routes(&spec, state);
    let logger: Arc<dyn Fn(&str) + Send + Sync> = {
        let s = state.clone();
        Arc::new(move |m: &str| s.log(LogLevel::Info, m.to_string()))
    };
    // 无回环上游时 new 返回空壳，run/teardown 均为空操作
    let exempt = match ExemptWatcher::new(t, &spec, &cfg.upstreams, logger.clone()) {
        Ok(w) => Arc::new(w),
        Err(e) => {
            tun_release(None, &spec, None, 0, state).await;
            return Err(e);
        }
    };
    // Linux：安装走 nft 批处理（spawn_blocking 避免占死 worker）；
    // Windows：安装含代解析（本身已是 async + spawn_blocking 内部实现）
    #[cfg(target_os = "linux")]
    let installed = tokio::task::spawn_blocking({
        let w = exempt.clone();
        move || w.install()
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    #[cfg(target_os = "windows")]
    // install 取走一份 Arc 以登记逐流拦截；本函数随后还要用 exempt 做回滚
    let installed = exempt.clone().install().await;
    if let Err(e) = installed {
        tun_release(None, &spec, Some(&exempt), 0, state).await;
        return Err(e);
    }
    let embed_spec = tun_embed::TunEmbedSpec {
        tun_name: spec.tun_name.clone(),
        proxy_url: format!(
            "socks5://{}",
            cfg.general.listen.trim_start_matches("http://")
        ),
        mtu: t.mtu,
        fake_ip_pool: t.fake_ip_pool.clone(),
        ipv6_enabled: t.ipv6_enabled,
        max_sessions: t.max_sessions,
        tcp_timeout_secs: t.tcp_timeout_secs,
        udp_timeout_secs: t.udp_timeout,
        icmp_forward: t.icmp_forward,
        icmp_mark: if cfg!(target_os = "linux") {
            t.fwmark
        } else {
            0
        },
    };
    let handle = match tun_embed::start(&embed_spec, logger).await {
        Ok(h) => h,
        Err(e) => {
            tun_release(None, &spec, Some(&exempt), 0, state).await;
            return Err(e);
        }
    };
    let data_plane_started = Instant::now();
    // post 可能已部分安装（如拆分路由），失败时必须全量回滚
    if let Err(e) = tun_routes::post_apply(&spec).await {
        // 数据面自己先退出了（适配器没建起来，或刚起步就被系统重置）：报它的退出
        // 原因而不是「适配器未就绪」，并且属可重试
        if let Some(reason) = handle.exited() {
            return Err(undo_setup_on_data_plane_exit(handle, &spec, &exempt, reason, state).await);
        }
        tun_release(Some(handle), &spec, Some(&exempt), 0, state).await;
        return Err(e);
    }
    // 装路由期间就已退出：不必再接管 DNS，按可重试失败回滚
    if let Some(reason) = handle.exited() {
        return Err(undo_setup_on_data_plane_exit(handle, &spec, &exempt, reason, state).await);
    }
    // Windows：把 TUN 适配器设为系统解析出口（fake-IP 生效前提），失败即回滚
    // ——DNS 没接管时域名规则静默失效，属「带病运行」。
    #[cfg(target_os = "windows")]
    {
        let dns_done = crate::platform::tun_dns::set_tun_dns(&spec.tun_name)
            .and_then(|()| crate::platform::tun_dns::flush_dns_cache());
        if let Err(e) = dns_done {
            tun_release(Some(handle), &spec, Some(&exempt), 0, state).await;
            return Err(std::io::Error::new(
                e.kind(),
                format!("TUN DNS 接管失败: {e}"),
            ));
        }
        state.log(
            LogLevel::Info,
            format!(
                "TUN DNS 已接管（适配器 {} → {}）",
                spec.tun_name,
                crate::platform::tun_dns::TUN_DNS_ADDR
            ),
        );
    }
    // 起步稳定窗口（见 [`DATA_PLANE_SETTLE`]）：窗口内退出按可重试失败回滚
    let exit = handle.exit_watcher();
    if let Some(reason) = tun_embed::settle(&exit, data_plane_started + DATA_PLANE_SETTLE).await {
        return Err(undo_setup_on_data_plane_exit(handle, &spec, &exempt, reason, state).await);
    }
    match super::tun_gate::probe(cfg).await {
        Ok(g) if g.dns_hijacked => {
            state.log(LogLevel::Info, format!("TUN 自检通过：{}", g.detail));
        }
        Ok(g) => state.log(
            LogLevel::Warn,
            format!(
                "TUN 已启用，但 DNS 没有经过 TUN（本机很可能使用回环 stub 解析器）：域名规则不生效，流量按 IP 分流（{}）",
                g.detail
            ),
        ),
        Err(e) if baseline_ok => {
            tun_release(Some(handle), &spec, Some(&exempt), 0, state).await;
            return Err(std::io::Error::other(format!(
                "启用后自检未通过（{e}），启用前链路正常，已回滚"
            )));
        }
        Err(e) => state.log(
            LogLevel::Warn,
            format!("TUN 已启用，但自检未通过（{e}）；启用前链路同样不通，保留 TUN"),
        ),
    }
    // 自检期间退出同样不算启用成功
    if let Some(reason) = handle.exited() {
        return Err(undo_setup_on_data_plane_exit(handle, &spec, &exempt, reason, state).await);
    }
    let bypass_logger: Arc<dyn Fn(&str) + Send + Sync> = {
        let s = state.clone();
        Arc::new(move |m: &str| s.log(LogLevel::Info, m.to_string()))
    };
    let bypass = Arc::new(crate::platform::tun_bypass::BypassWatcher::new(
        &spec,
        bypass_logger,
    ));
    Ok(TunRuntime {
        embed: handle,
        spec,
        exempt,
        bypass,
    })
}

/// 数据面在启用过程中退出：回滚已完成步骤，返回可重试的 [`tun_embed::DataPlaneExited`]。
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn undo_setup_on_data_plane_exit(
    handle: TunEmbedHandle,
    spec: &TunRouteSpec,
    exempt: &Arc<ExemptWatcher>,
    reason: String,
    state: &Arc<StateStore>,
) -> std::io::Error {
    tun_release(Some(handle), spec, Some(exempt), 0, state).await;
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        tun_embed::DataPlaneExited(reason),
    )
}

/// 非 Linux/Windows 平台：TUN 数据面不存在，配置误开时给出明确告警。
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
async fn tun_setup(_cfg: &Arc<Config>, _state: &Arc<StateStore>) -> std::io::Result<TunRuntime> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux/Windows",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 等到回滚通道收到非空原因并返回它。
    async fn abort_reason(rx: &mut watch::Receiver<String>) -> String {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                rx.changed().await.unwrap();
                let reason = rx.borrow_and_update().clone();
                if !reason.is_empty() {
                    return reason;
                }
            }
        })
        .await
        .expect("回滚通道应收到原因")
    }

    #[tokio::test]
    async fn data_plane_exit_while_running_rolls_back_tun() {
        let (exit_tx, exit_rx) = watch::channel(None);
        let (abort_tx, mut abort_rx) = watch::channel(String::new());
        let (_stop_tx, stop_rx) = watch::channel(false);
        tokio::spawn(watch_data_plane(
            exit_rx,
            abort_tx,
            abort_rx.clone(),
            stop_rx,
        ));
        // 还没退出：不得误报
        tokio::task::yield_now().await;
        assert!(abort_rx.borrow().is_empty());

        exit_tx
            .send(Some("数据面错误退出: Accept Error".into()))
            .unwrap();
        let reason = abort_reason(&mut abort_rx).await;
        assert!(reason.starts_with("数据面异常退出（"), "{reason}");
        assert!(reason.contains("Accept Error"), "{reason}");
    }

    #[tokio::test]
    async fn engine_stop_makes_the_exit_unremarkable() {
        let (exit_tx, exit_rx) = watch::channel(None);
        let (abort_tx, abort_rx) = watch::channel(String::new());
        let (stop_tx, stop_rx) = watch::channel(false);
        let monitor = tokio::spawn(watch_data_plane(
            exit_rx,
            abort_tx,
            abort_rx.clone(),
            stop_rx,
        ));
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), monitor)
            .await
            .expect("监视任务应随引擎停止结束")
            .unwrap();
        // 停止后数据面的退出（发送端无人接收也无妨）
        let _ = exit_tx.send(Some("数据面已停止（共 0 个会话）".into()));
        assert!(abort_rx.borrow().is_empty());
    }

    #[tokio::test]
    async fn watchdog_abort_is_not_reported_twice() {
        let (exit_tx, exit_rx) = watch::channel(None);
        let (abort_tx, mut abort_rx) = watch::channel(String::new());
        let (_stop_tx, stop_rx) = watch::channel(false);
        let monitor = tokio::spawn(watch_data_plane(
            exit_rx,
            abort_tx.clone(),
            abort_rx.clone(),
            stop_rx,
        ));
        // 环路看门狗先回滚；随后数据面被停掉
        let first = "同一目标在 1 秒内被重复请求 30 次以上";
        abort_tx.send(first.into()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), monitor)
            .await
            .expect("监视任务应在看门狗回滚后结束")
            .unwrap();
        let _ = exit_tx.send(Some("数据面已停止（共 3 个会话）".into()));
        assert_eq!(abort_rx.borrow_and_update().as_str(), first);
    }

    #[tokio::test]
    async fn vanished_data_plane_task_is_reported_as_an_exit() {
        let (exit_tx, exit_rx) = watch::channel(None);
        let (abort_tx, mut abort_rx) = watch::channel(String::new());
        let (_stop_tx, stop_rx) = watch::channel(false);
        // 任务 panic：没留下退出信息，发送端直接消失（真机回归补漏：此时 changed()
        // 立刻连续返回错误，监视不能空转，也不能漏报）
        drop(exit_tx);
        tokio::spawn(watch_data_plane(
            exit_rx,
            abort_tx,
            abort_rx.clone(),
            stop_rx,
        ));
        let reason = abort_reason(&mut abort_rx).await;
        assert!(reason.contains("任务异常结束"), "{reason}");
    }
}
