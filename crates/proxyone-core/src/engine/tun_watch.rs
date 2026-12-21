//! TUN 环路看门狗：同一目标在极短时间内被反复请求，且随后全部上游不可用
//! → 自动关闭 TUN。
//!
//! 环路的特征是「同一个 host:port 像回声一样被反复请求」（本机上游的出站被
//! TUN 捕获后又回到引擎）；而上游短暂重启时全机流量虽然也会突发失败，但目标
//! 是分散的。因此这里不看总连接数，而是盯「单目标重复率」，再用时间窗等上游
//! 超时转 DOWN。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::state::{EngineCtx, HealthStatus};

/// 同一目标在这个窗口内被请求达到 [`REPEAT_LIMIT`] 次即记为一次环路信号。
const REPEAT_WINDOW: Duration = Duration::from_secs(1);
const REPEAT_LIMIT: u32 = 30;
/// 环路信号之后这么多秒内全部上游不可用，即判定为环路。
const WINDOW: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_secs(1);

/// `(最近的目标 key, 窗口起点, 窗口内次数)`。
type Track = (String, Option<Instant>, u32);

static REPEAT: Mutex<Track> = Mutex::new((String::new(), None, 0));
static LOOP_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// 记录一次经 TUN 进来的目标；同一目标短时间反复出现即锁存环路信号。
pub fn note_target(host: &str, port: u16) {
    let key = format!("{host}:{port}");
    let now = Instant::now();
    let Ok(mut track) = REPEAT.lock() else {
        return;
    };
    if !bump(&mut track, &key, now) {
        return;
    }
    drop(track);
    if let Ok(mut at) = LOOP_AT.lock() {
        *at = Some(now);
    }
}

/// 更新窗口计数；返回本次是否达到阈值。纯函数，便于单测。
fn bump(track: &mut Track, key: &str, now: Instant) -> bool {
    let same = track.0 == key
        && track
            .1
            .is_some_and(|t| now.duration_since(t) <= REPEAT_WINDOW);
    if same {
        track.2 += 1;
    } else {
        *track = (key.to_owned(), Some(now), 1);
    }
    track.2 >= REPEAT_LIMIT
}

pub async fn run(
    ctx: Arc<EngineCtx>,
    abort: watch::Sender<String>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(TICK) => {}
        }
        let looped = LOOP_AT.lock().ok().and_then(|g| *g);
        let Some(at) = looped else {
            continue;
        };
        if at.elapsed() > WINDOW {
            if let Ok(mut g) = LOOP_AT.lock() {
                *g = None;
            }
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
                "同一目标在 1 秒内被重复请求 30 次以上，且全部上游不可用（疑似本机上游出站环路）"
                    .to_string(),
            );
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_target_trips_only_at_limit() {
        let t0 = Instant::now();
        let mut track = (String::new(), None, 0);
        for i in 1..REPEAT_LIMIT {
            assert!(!bump(&mut track, "a:443", t0), "第 {i} 次不应触发");
        }
        assert!(bump(&mut track, "a:443", t0));
    }

    #[test]
    fn switching_target_or_window_expiry_restarts_counting() {
        let t0 = Instant::now();
        let mut track = (String::new(), None, 0);
        for _ in 0..REPEAT_LIMIT - 1 {
            bump(&mut track, "a:443", t0);
        }
        assert!(!bump(&mut track, "b:443", t0));
        assert_eq!(track.2, 1);
        for _ in 0..REPEAT_LIMIT - 1 {
            bump(&mut track, "c:443", t0);
        }
        assert!(!bump(
            &mut track,
            "c:443",
            t0 + REPEAT_WINDOW + Duration::from_millis(1)
        ));
        assert_eq!(track.2, 1);
    }
}
