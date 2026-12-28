//! Linux 旁路表周期同步（显式 bypass 与自动同步直连/子网路由）。
//!
//! 启用 TUN 时由 [`crate::platform::tun_routes::sync_bypass_initial`] 做首次同步；
//! 本模块的 [`BypassWatcher`] 随后每 2 秒对照 main 表源路由 reassert/清理旁路表，
//! 使 WireGuard 等直连网段的路由变化（down/up、网关调整）自动收敛到旁路表。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::platform::tun_exempt::LogSink;
use crate::platform::tun_routes;
use crate::platform::tun_routes_spec::TunRouteSpec;

const REFRESH: Duration = Duration::from_secs(2);

pub struct BypassWatcher {
    spec: TunRouteSpec,
    logger: LogSink,
    active: AtomicBool,
    generation: u64,
    last_summary: Mutex<String>,
}

impl BypassWatcher {
    /// 记录当前旁路会话代号；旧会话的 watcher 在下次 tick 自动失效。
    pub fn new(spec: &TunRouteSpec, logger: LogSink) -> Self {
        Self {
            spec: spec.clone(),
            logger,
            active: AtomicBool::new(true),
            generation: tun_routes::bypass_generation(),
            last_summary: Mutex::new(String::new()),
        }
    }

    /// 周期同步；显式 bypass 与自动同步都关闭时直接退出。
    pub async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        if !self.spec.auto_bypass_direct && self.spec.bypass_prefixes.is_empty() {
            return;
        }
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(REFRESH) => {}
            }
            if !self.active.load(Ordering::SeqCst) {
                break;
            }
            let report = tun_routes::sync_bypass_once(&self.spec, self.generation).await;
            if !self.active.load(Ordering::SeqCst) {
                break;
            }
            let summary = report.summary();
            if summary.is_empty() {
                if let Ok(mut last) = self.last_summary.lock() {
                    last.clear();
                }
                continue;
            }
            let changed = match self.last_summary.lock() {
                Ok(last) if *last == summary => false,
                Ok(mut last) => {
                    *last = summary.clone();
                    true
                }
                Err(_) => true,
            };
            if changed {
                (self.logger)(&summary);
            }
        }
    }

    /// TUN 关闭前调用：停止后续 tick，避免与 revert 竞争。
    pub async fn teardown(&self) {
        self.active.store(false, Ordering::SeqCst);
    }
}
