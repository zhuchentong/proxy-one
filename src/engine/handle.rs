//! 引擎生命周期：在后台线程中运行 tokio runtime，并提供启动/停止控制。

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use crate::config::Config;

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

    let _ = stop_rx.changed().await;
    state.log(LogLevel::Info, "收到停止命令，正在退出…");
    state.set_phase(Phase::Stopping, &addr, None);
    srv.abort();
    hlth.abort();
    rates.abort();
    cf.abort();
    rule_test.abort();
    tokio::time::sleep(Duration::from_millis(150)).await;
    state.log(LogLevel::Info, "引擎已停止");
    state.set_phase(Phase::Stopped, &addr, None);
}
