//! TUN 环路看门狗：入口出现过连接风暴，且随后全部上游不可用 → 自动关闭 TUN。
//!
//! 环路风暴往往在一秒内把数据面会话占满，随后新建连接反而归零；而上游要等
//! 拨号超时才转 DOWN。两个信号在时间上是错开的，所以这里用「锁存风暴 +
//! 时间窗」而不是要求两者同时成立。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::server::ACCEPTED;
use super::state::{EngineCtx, HealthStatus};

const TICK: Duration = Duration::from_secs(1);
/// 单个 tick（1 秒）内新建连接数达到此值即记为一次风暴。正常桌面使用远低于
/// 此；环路时数据面的会话会瞬间冲高。阈值待验收标定。
const BURST_RATE: u64 = 60;
/// 风暴之后这么多秒内全部上游不可用，即判定为环路。
const WINDOW: Duration = Duration::from_secs(15);

pub async fn run(
    ctx: Arc<EngineCtx>,
    abort: watch::Sender<String>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last = ACCEPTED.load(Ordering::Relaxed);
    let mut burst_at: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(TICK) => {}
        }
        let now = ACCEPTED.load(Ordering::Relaxed);
        let rate = now.saturating_sub(last);
        last = now;
        if rate >= BURST_RATE {
            burst_at = Some(Instant::now());
        }
        let Some(at) = burst_at else {
            continue;
        };
        if at.elapsed() > WINDOW {
            burst_at = None;
            continue;
        }
        let all_down = !ctx.cfg.upstreams.is_empty()
            && ctx
                .state
                .statuses()
                .iter()
                .all(|s| matches!(s, HealthStatus::Down));
        if all_down {
            let _ = abort
                .send("入口出现过连接风暴（疑似本机上游出站环路），且全部上游不可用".to_string());
            break;
        }
    }
}
