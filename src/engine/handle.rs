//! 引擎生命周期：在后台线程中运行 tokio runtime，并提供启动/停止控制。

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::config::Config;
use crate::platform::tun_routes_spec as platform_tun_spec;

use super::health;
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
}

impl EngineHandle {
    pub fn new(cfg: &Config) -> Self {
        EngineHandle {
            state: Arc::new(StateStore::new(cfg)),
            worker: None,
            test_tx: None,
            pool_tx: None,
            rule_test_tx: None,
        }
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

    pub fn start(&mut self, cfg: Config) {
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

        let cfg = Arc::new(cfg);
        self.state = Arc::new(StateStore::new(&cfg));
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
                rt.block_on(engine_main(
                    cfg,
                    state,
                    test_rx,
                    pool_rx,
                    rule_test_rx,
                    stop_rx,
                ));
                rt.shutdown_timeout(Duration::from_secs(1));
                let _ = done_tx.send(());
            });
        match spawn_result {
            Ok(_join) => {
                self.worker = Some(Worker { stop_tx, done_rx });
                self.test_tx = Some(test_tx);
                self.pool_tx = Some(pool_tx);
                self.rule_test_tx = Some(rule_test_tx);
            }
            Err(e) => {
                self.state
                    .log(LogLevel::Error, format!("引擎线程创建失败: {e}"));
            }
        }
    }

    /// 停止引擎并等待线程退出；线程卡死时最多阻塞 8 秒后放弃等待。
    pub fn stop(&mut self) {
        self.test_tx = None;
        self.pool_tx = None;
        self.rule_test_tx = None;
        if let Some(w) = self.worker.take() {
            let _ = w.stop_tx.send(true);
            let _ = w.done_rx.recv_timeout(Duration::from_secs(8));
        }
    }
}

async fn engine_main(
    cfg: Arc<Config>,
    state: Arc<StateStore>,
    test_rx: mpsc::UnboundedReceiver<()>,
    pool_rx: mpsc::UnboundedReceiver<()>,
    rule_test_rx: mpsc::UnboundedReceiver<usize>,
    mut stop_rx: watch::Receiver<bool>,
) {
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

    let (health_tx, health_rx) = mpsc::unbounded_channel();
    let ctx = EngineCtx::new(cfg.clone(), state.clone(), health_tx.clone());

    state.set_phase(Phase::Running, &addr, None);
    state.log(
        LogLevel::Ok,
        format!("✅ 开始监听 {addr}（HTTP + SOCKS5 混合入口）"),
    );
    if cfg.upstreams.is_empty() {
        state.log(LogLevel::Warn, "未配置任何上游，请求将全部直连");
    }
    if !cfg.routes.is_empty() {
        state.log(
            LogLevel::Info,
            format!("转发规则 {} 条（first-match）", cfg.routes.len()),
        );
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
    let _ = health_tx.send(()); // 启动即做一轮健康检查

    // ---- TUN 模式：前置检查 → 数据面 + 路由 + 出站打标（失败降级为纯代理模式） ----
    let mut tun: Option<(
        crate::platform::tun_embed::TunEmbedHandle,
        platform_tun_spec::TunRouteSpec,
    )> = None;
    if cfg.tun.enabled {
        if cfg.general.sysproxy {
            state.log(
                LogLevel::Warn,
                "TUN 与系统代理（sysproxy）同时启用：TUN 已接管全机流量，建议关闭系统代理以避免链路叠加",
            );
        }
        if !crate::platform::tun_embed::has_cap_net_admin() {
            state.log(
                LogLevel::Warn,
                "缺少 cap_net_admin（setcap cap_net_admin+ep <可执行文件>），TUN 可能启动失败",
            );
        }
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
                match tun_setup(&cfg, &state).await {
                    Ok(pair) => {
                        state.log(
                            LogLevel::Ok,
                            format!(
                                "🌐 TUN 已启用：设备 {}，旁路 fwmark {} → 表 {}，fake-IP {}",
                                pair.1.tun_name, pair.1.fwmark, pair.1.table, cfg.tun.fake_ip_pool
                            ),
                        );
                        tun = Some(pair);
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

    let _ = stop_rx.changed().await;
    state.log(LogLevel::Info, "收到停止命令，正在退出…");
    state.set_phase(Phase::Stopping, &addr, None);
    // TUN teardown：cancel（含排水）→ 出站 mark 清零 → 路由逆序恢复。
    // 顺序保证：cancel 后 mark 仍非零的窗口内，引擎直连流量打标走旁路表（安全）；
    // mark 清零必须在路由 revert 之前完成，否则未打标流量会落进残留的拆分路由。
    if let Some((h, spec)) = tun.take() {
        if let Err(e) = crate::platform::tun_embed::stop(h, cfg.tun.drain_secs).await {
            state.log(LogLevel::Warn, format!("TUN 数据面停止异常: {e}"));
        }
        super::egress::set_egress_mark(0);
        if let Err(e) = crate::platform::tun_routes::revert(&spec).await {
            state.log(
                LogLevel::Warn,
                format!("TUN 路由还原异常: {e}（可用 ip rule/route 手动核查）"),
            );
        } else {
            state.log(LogLevel::Info, "TUN 已关闭：路由已还原，网络恢复直连");
        }
    }
    srv.abort();
    hlth.abort();
    rates.abort();
    cf.abort();
    rule_test.abort();
    tokio::time::sleep(Duration::from_millis(150)).await;
    state.log(LogLevel::Info, "引擎已停止");
    state.set_phase(Phase::Stopped, &addr, None);
}

/// TUN 启用序列：探测默认路由 → 装路由 → 出站打标 → 启动数据面。
///
/// 任一步失败时回滚已完成步骤（打标清零 / 路由还原），保证不留下
/// 「路由已拆分但数据面未启动」的半死状态。
#[cfg(target_os = "linux")]
async fn tun_setup(
    cfg: &Config,
    state: &Arc<StateStore>,
) -> std::io::Result<(
    crate::platform::tun_embed::TunEmbedHandle,
    platform_tun_spec::TunRouteSpec,
)> {
    use crate::platform::{tun_embed, tun_routes};

    let t = &cfg.tun;
    let (spec_opt, warns) =
        platform_tun_spec::TunRouteSpec::from_config(t, platform_tun_spec::detect_default());
    let Some(spec) = spec_opt else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "未探测到 IPv4 默认路由",
        ));
    };
    for w in warns {
        state.log(LogLevel::Warn, w);
    }
    // 顺序关键：① 打标 + fwmark 规则/旁路表（pre，不依赖设备）→ ② 启动数据面
    // （创建 TUN 设备）→ ③ 拆分路由（post，设备就绪后安装）。pre 先行消除豁免
    // 空窗：数据面一旦产生流量，本地打标流量立即走旁路表，无循环窗口。
    super::egress::set_egress_mark(t.fwmark);
    if let Err(e) = tun_routes::pre_apply(&spec).await {
        super::egress::set_egress_mark(0);
        return Err(e);
    }
    let logger: Arc<dyn Fn(&str) + Send + Sync> = {
        let s = state.clone();
        Arc::new(move |m: &str| s.log(LogLevel::Info, m.to_string()))
    };
    let embed_spec = tun_embed::TunEmbedSpec {
        tun_name: spec.tun_name.clone(),
        proxy_url: format!(
            "socks5://{}",
            cfg.general.listen.trim_start_matches("http://")
        ),
        mtu: t.mtu,
        fake_ip_pool: t.fake_ip_pool.clone(),
        ipv6_enabled: t.ipv6_enabled,
    };
    let handle = match tun_embed::start(&embed_spec, logger).await {
        Ok(h) => h,
        Err(e) => {
            // 数据面失败：回滚打标与路由，不留半死状态
            super::egress::set_egress_mark(0);
            let _ = tun_routes::revert(&spec).await;
            return Err(e);
        }
    };
    if let Err(e) = tun_routes::post_apply(&spec).await {
        super::egress::set_egress_mark(0);
        let _ = tun_embed::stop(handle, 0).await;
        // post 可能已部分安装（如拆分路由），必须全量 revert
        let _ = tun_routes::revert(&spec).await;
        return Err(e);
    }
    Ok((handle, spec))
}

/// 非 Linux 平台：TUN 数据面不存在，配置误开时给出明确告警。
#[cfg(not(target_os = "linux"))]
async fn tun_setup(
    _cfg: &Config,
    _state: &Arc<StateStore>,
) -> std::io::Result<(
    crate::platform::tun_embed::TunEmbedHandle,
    platform_tun_spec::TunRouteSpec,
)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux",
    ))
}
