//! TUN 环路看门狗：入口新建连接速率持续异常，且全部上游不可用 → 自动关闭 TUN。
//!
//! 触发后只发一次回滚请求（带原因）并退出，不自动重试；TUN 的关闭与路由还原
//! 由引擎生命周期（`handle.rs`）完成。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::watch;

use super::server::ACCEPTED;
use super::state::{EngineCtx, HealthStatus};

const TICK: Duration = Duration::from_secs(1);
/// 每秒新建连接数阈值。正常桌面使用远低于此；本机上游出站成环时，tun2proxy
/// 的会话会让入口连接数瞬间冲高。阈值待实机验收标定。
const BURST_RATE: u64 = 60;
/// 连续多少个 tick 超阈值才判定为风暴（避免单次突发误判）。
const BURST_TICKS: u32 = 3;

/// 运行看门狗；满足「持续突发 + 全部上游 DOWN」时经 `abort` 发出回滚原因并返回。
pub async fn run(
    ctx: Arc<EngineCtx>,
    abort: watch::Sender<String>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last = ACCEPTED.load(Ordering::Relaxed);
    let mut burst = 0u32;
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(TICK) => {}
        }
        let now = ACCEPTED.load(Ordering::Relaxed);
        let rate = now.saturating_sub(last);
        last = now;
        if rate < BURST_RATE {
            burst = 0;
            continue;
        }
        burst += 1;
        if burst < BURST_TICKS {
            continue;
        }
        let all_down = !ctx.cfg.upstreams.is_empty()
            && ctx
                .state
                .statuses()
                .iter()
                .all(|s| matches!(s, HealthStatus::Down));
        if all_down {
            let _ = abort.send(
                "入口新建连接速率持续过高（疑似本机上游出站环路），且全部上游不可用".to_string(),
            );
            break;
        }
    }
}
