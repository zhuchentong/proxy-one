//! 主动健康检查：经每个上游对测试地址发一次 HTTP 请求，按滞后阈值切换 UP/DOWN。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

use super::state::{EngineCtx, HealthStatus, LogLevel};
use super::upstream;
use super::url::parse_http_target;

pub async fn run(
    ctx: Arc<EngineCtx>,
    mut trigger: mpsc::Receiver<()>,
    mut manual_rx: mpsc::UnboundedReceiver<()>,
    mut stop: watch::Receiver<bool>,
) {
    let interval = Duration::from_secs(ctx.cfg.health.interval_secs.max(1));
    // 一轮结束后的最小冷却间隔，防止一轮期间的触发在轮末立刻引爆下一轮。
    let min_gap = Duration::from_secs((ctx.cfg.health.interval_secs.max(1) / 2).max(1));
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // 消费立即触发的第一次 tick
    'outer: loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {}
            _ = trigger.recv() => {
                while trigger.try_recv().is_ok() {} // 去抖：一轮期间的多次触发合并
            }
            msg = manual_rx.recv() => match msg {
                // 手动测试全部上游：并发执行，不打断周期性检查
                Some(()) => {
                    let ctx = ctx.clone();
                    tokio::spawn(handle_manual_all(ctx));
                    continue;
                }
                None => break,
            },
        }
        if *stop.borrow() {
            break;
        }
        round(&ctx, false).await;
        if *stop.borrow() {
            break;
        }
        // 一轮结束后的最小冷却间隔：期间到达的触发保留在队列中，
        // 冷却结束后再合并触发下一轮，避免轮末立即引爆且不丢触发。
        if !min_gap.is_zero() {
            let until = tokio::time::Instant::now() + min_gap;
            loop {
                if tokio::time::Instant::now() >= until {
                    break;
                }
                tokio::select! {
                    _ = stop.changed() => break 'outer,
                    _ = tokio::time::sleep_until(until) => break,
                    msg = manual_rx.recv() => match msg {
                        Some(()) => {
                            let ctx = ctx.clone();
                            tokio::spawn(handle_manual_all(ctx));
                        }
                        None => break 'outer,
                    },
                }
            }
        }
    }
    ctx.log(LogLevel::Info, "健康检查循环已退出");
}

/// 一次探测的结局：成功、失败（含原因），或根本没探测（含原因）。
/// 耗时与原因的逐行日志在 `check_one` 里已经打过，这里只需要计数。
enum Probe {
    Ok,
    Failed(String),
    Skipped(String),
}

/// TUN 期间跳过本机上游探测的原因（手动测试的逐行日志与汇总里用）。
const TUN_SKIP_REASON: &str = "TUN 模式下该本机上游尚未建立出站豁免，探测会形成环路";

/// 手动「测试全部」：并发探测所有启用的上游，结束时给一行汇总。
///
/// 每个上游的成败已有逐行日志；汇总是给只看一眼界面的人一个结论。
async fn handle_manual_all(ctx: Arc<EngineCtx>) {
    let targets: Vec<usize> = (0..ctx.cfg.upstreams.len())
        .filter(|&i| ctx.state.upstream_enabled(i))
        .collect();
    if targets.is_empty() {
        ctx.log(
            LogLevel::Warn,
            if ctx.cfg.upstreams.is_empty() {
                "没有可测试的上游"
            } else {
                "全部上游已停用，没有可测试的上游"
            },
        );
        return;
    }
    ctx.log(
        LogLevel::Info,
        format!("🔍 开始手动测试全部上游（{} 个）…", targets.len()),
    );
    ctx.state.set_testing_all(true);
    for &i in &targets {
        ctx.state.begin_testing(i);
    }
    let results = round(&ctx, true).await;
    for &i in &targets {
        ctx.state.end_testing(i);
    }
    ctx.state.set_testing_all(false);
    log_manual_summary(&ctx, &results);
}

/// 手动测试的汇总行：全成功是 Ok，有失败是 Warn；被跳过的（如 TUN 环路保护）单独计数。
fn log_manual_summary(ctx: &EngineCtx, results: &[(usize, Probe)]) {
    let mut ok = 0usize;
    let mut skipped = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for &(i, ref probe) in results {
        let name = &ctx.cfg.upstreams[i].name;
        match probe {
            Probe::Ok => ok += 1,
            Probe::Failed(reason) => failed.push(format!("[{name}] {reason}")),
            // 没探测的上游没有逐行日志，这里补一条说明原因，免得看起来像被忽略了
            Probe::Skipped(reason) => {
                skipped += 1;
                ctx.log(
                    LogLevel::Info,
                    format!("🔍 手动测试 [{name}] 跳过：{reason}"),
                );
            }
        }
    }
    let mut msg = format!("🔍 手动测试完成：{ok} 个可用");
    if !failed.is_empty() {
        msg.push_str(&format!(
            "，{} 个失败（{}）",
            failed.len(),
            failed.join("；")
        ));
    }
    if skipped > 0 {
        msg.push_str(&format!("，{skipped} 个跳过"));
    }
    ctx.log(
        if failed.is_empty() {
            LogLevel::Ok
        } else {
            LogLevel::Warn
        },
        msg,
    );
}

/// 一轮探测：只探测启用的上游，并发执行；返回每个 `(序号, 结局)`。
async fn round(ctx: &Arc<EngineCtx>, manual: bool) -> Vec<(usize, Probe)> {
    let mut handles = Vec::with_capacity(ctx.cfg.upstreams.len());
    for i in 0..ctx.cfg.upstreams.len() {
        // 已停用的上游不探测：它的状态停留在停用那一刻
        if !ctx.state.upstream_enabled(i) {
            continue;
        }
        let ctx = ctx.clone();
        handles.push((
            i,
            tokio::spawn(async move { check_one(ctx, i, manual).await }),
        ));
    }
    let mut results = Vec::with_capacity(handles.len());
    for (i, h) in handles {
        // 任务 panic / 被取消：按「没探测到」记，汇总里体现为跳过
        results.push((i, h.await.unwrap_or_else(|e| Probe::Skipped(e.to_string()))));
    }
    results
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    None,
    ToUp,
    ToDown,
}

/// 纯函数：一次探测结果对上游状态的滞后更新。
///
/// 连续成功 `thr_ok` 次才恢复 UP，连续失败 `thr_fail` 次才标记 DOWN，
/// 避免状态在阈值附近来回抖动。
pub(crate) fn transition(
    ok: bool,
    ok_streak: &mut u32,
    fail_streak: &mut u32,
    thr_ok: u32,
    thr_fail: u32,
    status: &mut HealthStatus,
) -> Transition {
    if ok {
        *ok_streak += 1;
        *fail_streak = 0;
        if *ok_streak >= thr_ok && *status != HealthStatus::Up {
            *status = HealthStatus::Up;
            return Transition::ToUp;
        }
    } else {
        *fail_streak += 1;
        *ok_streak = 0;
        if *fail_streak >= thr_fail && *status != HealthStatus::Down {
            *status = HealthStatus::Down;
            return Transition::ToDown;
        }
    }
    Transition::None
}

/// 周期性检查失败时的日志策略（仅用于探测失败，成功路径不经过此函数）。
///
/// - 转 DOWN → [`LogLevel::Error`]（手动测试也保留，与既有行为一致）；
/// - UP 下连续失败第 1 次 → [`LogLevel::Warn`]：每个失败段开头提示一次。
///   注：`fail_threshold = 1` 时首次失败即转 DOWN，本分支不可达，属预期；
/// - DOWN 后的重复失败 → 心跳节流：每逢 `fail_streak` 是 `warn_every` 的
///   整数倍打一条 [`LogLevel::Warn`]（调用方按检查间隔折算，约每分钟一条），
///   其余静默：既保留长 DOWN 的可见性，又不刷屏；
/// - [`HealthStatus::Unknown`]（启动后尚未成功过）期间首败 → `None` 静默：
///   启动即执行一轮检查，距 ERR DOWN 至多一轮，静默无害。
fn failure_log_level(
    t: Transition,
    prev: HealthStatus,
    fail_streak: u32,
    warn_every: u32,
) -> Option<LogLevel> {
    match (t, prev, fail_streak) {
        (Transition::ToDown, _, _) => Some(LogLevel::Error),
        (Transition::None, HealthStatus::Up, 1) => Some(LogLevel::Warn),
        (Transition::None, HealthStatus::Down, n) => {
            (n > 0 && n % warn_every.max(1) == 0).then_some(LogLevel::Warn)
        }
        _ => None,
    }
}

async fn check_one(ctx: Arc<EngineCtx>, idx: usize, manual: bool) -> Probe {
    let target = match parse_http_target(&ctx.cfg.health.test_url) {
        Ok(t) => t,
        Err(e) => {
            if !ctx
                .url_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                ctx.log(
                    LogLevel::Error,
                    format!(
                        "test_url 无效（{}），健康检查已跳过: {e}",
                        ctx.cfg.health.test_url
                    ),
                );
            }
            return Probe::Skipped("test_url 无效".into());
        }
    };
    let (host, port, path) = target;
    let name = ctx.cfg.upstreams[idx].name.clone();
    // 已停用的上游不探测（round 已过滤，这里兜底）
    if !ctx.state.upstream_enabled(idx) {
        return Probe::Skipped("已停用".into());
    }
    // TUN 期间没有出站豁免的本机上游：探测它的流量同样会形成环路，跳过本轮
    if super::egress::upstream_blocked(&ctx.cfg.upstreams[idx].addr) {
        return Probe::Skipped(TUN_SKIP_REASON.into());
    }
    let timeout = Duration::from_secs(ctx.cfg.health.timeout_secs.max(1) * 2 + 2);
    let started = Instant::now();

    let fut = async {
        let mut s = upstream::dial(&ctx, idx, &host, port)
            .await
            .map_err(|e| e.to_string())?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: proxyone-health\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("发送探测请求失败: {e}"))?;
        let (head, _left) = super::stream::read_head(&mut s, 16 * 1024)
            .await
            .map_err(|e| format!("读取探测响应失败: {e}"))?;
        let line = String::from_utf8_lossy(head.split(|&b| b == b'\n').next().unwrap_or(&[]));
        let code = line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok());
        match code {
            Some(c) if (200..400).contains(&c) => Ok(()),
            Some(c) => Err(format!("HTTP {c}")),
            None => Err(format!("响应行异常: {}", line.trim())),
        }
    };

    let outcome = match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("探测超时".to_string()),
    };
    ctx.state.record_check(idx, outcome.is_ok());
    let ms = started.elapsed().as_millis() as u64;
    let now = super::state::now_string();
    // 时间线样本：at 取探测发起时刻，供统计页按 10s 窗口分桶展示
    ctx.state.record_timeline(
        idx,
        super::state::CheckSample {
            at: started,
            stamp: now.clone(),
            latency_ms: if outcome.is_ok() { Some(ms) } else { None },
        },
    );
    let thr_ok = ctx.cfg.health.success_threshold.max(1);
    let thr_fail = ctx.cfg.health.fail_threshold.max(1);

    // 手动测试总会给出一条结果日志；周期性检查仅在 UP 下首次失败（Warn 一次）、
    // 转 DOWN（Err）与 DOWN 心跳（Warn，约每分钟一条）时说话，其余失败静默避免刷屏
    if manual {
        match &outcome {
            Ok(()) => ctx.log(
                LogLevel::Info,
                format!("🔍 手动测试 [{name}] 成功：{ms} ms"),
            ),
            Err(reason) => ctx.log(
                LogLevel::Warn,
                format!("🔍 手动测试 [{name}] 失败：{reason}"),
            ),
        }
    }

    match outcome {
        Ok(()) => {
            let recovered = ctx.state.update(idx, |u| {
                u.latency_ms = Some(ms);
                u.last_check = Some(now);
                u.last_check_failed = false;
                transition(
                    true,
                    &mut u.ok_streak,
                    &mut u.fail_streak,
                    thr_ok,
                    thr_fail,
                    &mut u.status,
                )
            });
            if recovered == Some(Transition::ToUp) {
                ctx.log(
                    LogLevel::Ok,
                    format!("✅ 上游 [{name}] 恢复 UP（连续 {thr_ok} 次成功），延迟 {ms} ms"),
                );
            }
            Probe::Ok
        }
        Err(reason) => {
            // prev 是"本次失败前"的状态，必须在 transition() 之前捕获，
            // 顺序不可颠倒，否则 UP 下首败判定失效。
            let state_change = ctx.state.update(idx, |u| {
                let prev = u.status;
                // 失败的探测不留旧延迟：卡片显示「探测失败」，而不是上一次成功时量到的数字
                u.latency_ms = None;
                u.last_check = Some(now);
                u.last_check_failed = true;
                let t = transition(
                    false,
                    &mut u.ok_streak,
                    &mut u.fail_streak,
                    thr_ok,
                    thr_fail,
                    &mut u.status,
                );
                (t, prev, u.fail_streak)
            });
            if let Some((t, prev, fail_streak)) = state_change {
                // DOWN 心跳节流：按检查间隔折算出「约每 60s 一条」的失败次数
                let warn_every = (60 / ctx.cfg.health.interval_secs.max(1)).max(1) as u32;
                match failure_log_level(t, prev, fail_streak, warn_every) {
                    Some(LogLevel::Error) => ctx.log(
                        LogLevel::Error,
                        format!(
                            "⛔ 上游 [{name}] 健康检查连续失败 {thr_fail} 次 → DOWN（{reason}）"
                        ),
                    ),
                    // 手动测试已有 🔍 结果日志，Warn 抑制（既有行为）
                    Some(LogLevel::Warn) if !manual => {
                        if prev == HealthStatus::Down {
                            ctx.log(
                                LogLevel::Warn,
                                format!(
                                    "上游 [{name}] 健康检查持续失败：已连续 {fail_streak} 次（{reason}）"
                                ),
                            );
                        } else {
                            ctx.log(
                                LogLevel::Warn,
                                format!("上游 [{name}] 健康检查失败（{reason}）"),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Probe::Failed(reason)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::engine::state::StateStore;

    const THR_OK: u32 = 2;
    const THR_FAIL: u32 = 2;

    fn step(
        ok: bool,
        ok_streak: &mut u32,
        fail_streak: &mut u32,
        status: &mut HealthStatus,
    ) -> Transition {
        transition(ok, ok_streak, fail_streak, THR_OK, THR_FAIL, status)
    }

    #[test]
    fn needs_two_consecutive_successes_to_recover() {
        let (mut ok_s, mut fail_s) = (0, 0);
        let mut st = HealthStatus::Down;
        assert_eq!(
            step(true, &mut ok_s, &mut fail_s, &mut st),
            Transition::None
        );
        assert_eq!(st, HealthStatus::Down);
        assert_eq!(
            step(true, &mut ok_s, &mut fail_s, &mut st),
            Transition::ToUp
        );
        assert_eq!(st, HealthStatus::Up);
    }

    #[test]
    fn needs_two_consecutive_failures_to_mark_down() {
        let (mut ok_s, mut fail_s) = (0, 0);
        let mut st = HealthStatus::Up;
        assert_eq!(
            step(false, &mut ok_s, &mut fail_s, &mut st),
            Transition::None
        );
        assert_eq!(st, HealthStatus::Up);
        assert_eq!(
            step(false, &mut ok_s, &mut fail_s, &mut st),
            Transition::ToDown
        );
        assert_eq!(st, HealthStatus::Down);
    }

    #[test]
    fn mixed_results_reset_the_other_streak() {
        let (mut ok_s, mut fail_s) = (0, 0);
        let mut st = HealthStatus::Up;
        step(false, &mut ok_s, &mut fail_s, &mut st);
        step(true, &mut ok_s, &mut fail_s, &mut st);
        assert_eq!(fail_s, 0);
        assert_eq!(ok_s, 1);
        // 一次成功只让失败计数清零，不会意外恢复为 DOWN 的上游
        assert_eq!(st, HealthStatus::Up);
    }

    #[test]
    fn success_keeps_latency_bookkeeping_without_transition() {
        let (mut ok_s, mut fail_s) = (5, 0);
        let mut st = HealthStatus::Up;
        assert_eq!(
            step(true, &mut ok_s, &mut fail_s, &mut st),
            Transition::None
        );
        assert_eq!(ok_s, 6);
    }

    #[test]
    fn failure_log_policy() {
        const EVERY: u32 = 7;
        // 转 DOWN → Error（手动/周期一致）
        assert_eq!(
            failure_log_level(Transition::ToDown, HealthStatus::Up, 2, EVERY),
            Some(LogLevel::Error)
        );
        // UP 下首败 → Warn
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Up, 1, EVERY),
            Some(LogLevel::Warn)
        );
        // DOWN 后非心跳轮次的重复失败 → 静默
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 1, EVERY),
            None
        );
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 8, EVERY),
            None
        );
        // Unknown（启动未成功过）期间首败 → 静默
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Unknown, 1, EVERY),
            None
        );
    }

    #[test]
    fn down_heartbeat_warns_on_multiples_of_warn_every() {
        const EVERY: u32 = 7;
        // DOWN 心跳：每逢 warn_every 整数倍打一条摘要 Warn
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 7, EVERY),
            Some(LogLevel::Warn)
        );
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 14, EVERY),
            Some(LogLevel::Warn)
        );
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 13, EVERY),
            None
        );
    }

    #[test]
    fn warn_every_zero_falls_back_to_one() {
        // warn_every=0（异常配置）按 1 处理：每次失败都提示，不 panic
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 1, 0),
            Some(LogLevel::Warn)
        );
        assert_eq!(
            failure_log_level(Transition::None, HealthStatus::Down, 2, 0),
            Some(LogLevel::Warn)
        );
    }

    #[tokio::test]
    async fn trigger_runs_periodic_health_round() {
        use crate::config::{Config, UpstreamConfig, UpstreamKind};
        use crate::engine::state::StateStore;

        let addr = upstream::mock::http_proxy("dTpw").await; // Basic u:p
        let mut cfg = Config::default();
        cfg.health.interval_secs = 3600;
        cfg.health.timeout_secs = 1;
        cfg.health.fail_threshold = 1;
        cfg.health.success_threshold = 1;
        cfg.health.test_url = "http://health.bench/health".into();
        cfg.upstreams = vec![UpstreamConfig {
            name: "mock".into(),
            addr,
            kind: UpstreamKind::Http,
            priority: 1,
            username: Some("u".into()),
            password: Some("p".into()),
            enabled: true,
        }];
        let state = Arc::new(StateStore::new(&cfg));
        let (health_tx, _health_rx) = mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg), state.clone(), health_tx);
        let (trigger_tx, trigger_rx) = mpsc::channel(1);
        let (_manual_tx, manual_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(ctx, trigger_rx, manual_rx, stop_rx));

        trigger_tx.send(()).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snap = state.snapshot();
            if snap.upstreams[0].checks_total > 0 {
                assert_eq!(snap.upstreams[0].status, HealthStatus::Up);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "健康检查触发后未执行探测"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop_tx.send(true).ok();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    fn health_cfg(upstreams: Vec<crate::config::UpstreamConfig>) -> crate::config::Config {
        let mut cfg = Config::default();
        cfg.health.timeout_secs = 1;
        cfg.health.fail_threshold = 2;
        cfg.health.success_threshold = 1;
        cfg.health.test_url = "http://health.bench/health".into();
        cfg.upstreams = upstreams;
        cfg
    }

    fn upstream(name: &str, addr: &str, enabled: bool) -> crate::config::UpstreamConfig {
        crate::config::UpstreamConfig {
            name: name.into(),
            addr: addr.into(),
            kind: crate::config::UpstreamKind::Http,
            priority: 1,
            username: None,
            password: None,
            enabled,
        }
    }

    fn log_text(state: &StateStore) -> String {
        state
            .snapshot()
            .logs
            .iter()
            .map(|l| l.msg.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 手动「测试全部」：停用的上游不探测；成功的留下延迟，失败的清掉旧延迟并标记，
    /// 最后有一行汇总；整体进行中标记在结束时复位。
    #[tokio::test]
    async fn manual_test_skips_disabled_and_summarizes_results() {
        let good = upstream::mock::http_proxy("dTpw").await; // Basic u:p
        let mut good_up = upstream("good", &good, true);
        good_up.username = Some("u".into());
        good_up.password = Some("p".into());
        let cfg = health_cfg(vec![
            good_up,
            upstream("bad", "127.0.0.1:9", true),
            upstream("off", "127.0.0.1:9", false),
        ]);
        let state = Arc::new(StateStore::new(&cfg));
        // 模拟 bad 之前成功过：失败后不应继续显示这个旧延迟
        state.update(1, |u| u.latency_ms = Some(50));
        let (health_tx, _health_rx) = mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg), state.clone(), health_tx);

        handle_manual_all(ctx).await;

        let snap = state.snapshot();
        assert!(!snap.testing_all, "结束后整体标记复位");
        assert!(snap.upstreams.iter().all(|u| !u.testing));
        assert!(
            !snap.upstreams[0].last_check_failed,
            "成功的上游不留失败标记"
        );
        assert!(snap.upstreams[0].latency_ms.is_some());
        assert!(snap.upstreams[1].last_check_failed, "失败要留下标记");
        assert_eq!(snap.upstreams[1].latency_ms, None, "失败后不留旧延迟");
        assert_eq!(snap.upstreams[2].checks_total, 0, "停用的上游不探测");
        assert!(!snap.upstreams[2].last_check_failed);
        let logs = log_text(&state);
        assert!(logs.contains("🔍 开始手动测试全部上游（2 个）…"), "{logs}");
        assert!(logs.contains("🔍 手动测试 [good] 成功："), "{logs}");
        assert!(logs.contains("🔍 手动测试 [bad] 失败："), "{logs}");
        assert!(
            logs.contains("🔍 手动测试完成：1 个可用，1 个失败（[bad] "),
            "{logs}"
        );
        assert!(
            !logs.contains("[off]"),
            "停用的上游不该出现在测试日志里：{logs}"
        );
    }

    #[tokio::test]
    async fn manual_test_with_everything_disabled_does_nothing() {
        let cfg = health_cfg(vec![upstream("off", "127.0.0.1:9", false)]);
        let state = Arc::new(StateStore::new(&cfg));
        let (health_tx, _health_rx) = mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg), state.clone(), health_tx);

        handle_manual_all(ctx).await;

        let snap = state.snapshot();
        assert!(!snap.testing_all);
        assert_eq!(snap.upstreams[0].checks_total, 0);
        let logs = log_text(&state);
        assert!(logs.contains("全部上游已停用，没有可测试的上游"), "{logs}");
    }

    /// 周期性检查同样跳过停用的上游。
    #[tokio::test]
    async fn periodic_round_leaves_disabled_upstreams_alone() {
        let cfg = health_cfg(vec![upstream("off", "127.0.0.1:9", false)]);
        let state = Arc::new(StateStore::new(&cfg));
        let (health_tx, _health_rx) = mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg), state.clone(), health_tx);

        let results = round(&ctx, false).await;

        assert!(results.is_empty());
        assert_eq!(state.snapshot().upstreams[0].checks_total, 0);
    }
}
