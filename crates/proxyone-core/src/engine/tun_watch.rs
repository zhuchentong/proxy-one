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

#[cfg(not(target_os = "windows"))]
static REPEAT: Mutex<Track> = Mutex::new((String::new(), None, 0));
/// Windows：本机上游的环路会在同一瞬间冲击多个目标，单槽计数会被夹在中间的
/// 其他流量不断重置；这里每个目标各占一个 [`Track`]，判定逻辑不变。
#[cfg(target_os = "windows")]
static REPEAT: Mutex<RepeatMap> = Mutex::new(RepeatMap::new());
static LOOP_AT: Mutex<Option<Instant>> = Mutex::new(None);

#[cfg(target_os = "windows")]
struct RepeatMap {
    entries: Vec<(String, Track)>,
    pruned: Option<Instant>,
}

#[cfg(target_os = "windows")]
impl RepeatMap {
    /// 在途目标数上限：端口扫描等场景下整表让位，不无界增长。
    const MAX: usize = 256;

    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            pruned: None,
        }
    }

    fn prune(&mut self, now: Instant) {
        if self
            .pruned
            .is_some_and(|t| now.duration_since(t) < REPEAT_WINDOW)
        {
            return;
        }
        self.pruned = Some(now);
        self.entries.retain(|(_, t)| {
            t.1.is_some_and(|at| now.duration_since(at) <= REPEAT_WINDOW)
        });
    }

    /// 记一次目标；窗口内达到 [`REPEAT_LIMIT`] 返回 true。
    fn bump(&mut self, key: &str, now: Instant) -> bool {
        self.prune(now);
        let Some((_, track)) = self.entries.iter_mut().find(|(k, _)| k.as_str() == key) else {
            if self.entries.len() >= Self::MAX {
                self.entries.clear();
            }
            self.entries
                .push((key.to_owned(), (key.to_owned(), Some(now), 1)));
            return false;
        };
        bump(track, key, now)
    }
}

/// 记录一次经 TUN 进来的目标；同一目标短时间反复出现即锁存环路信号。
pub fn note_target(host: &str, port: u16) {
    let key = format!("{host}:{port}");
    let now = Instant::now();
    let Ok(mut track) = REPEAT.lock() else {
        return;
    };
    #[cfg(not(target_os = "windows"))]
    let tripped = bump(&mut track, &key, now);
    #[cfg(target_os = "windows")]
    let tripped = track.bump(&key, now);
    drop(track);
    if !tripped {
        return;
    }
    if let Ok(mut at) = LOOP_AT.lock() {
        *at = Some(now);
    }
    // Windows：确认重复请求确实源自本机上游进程时，把该目标降级为直连并豁免，
    // 而不是等上游被拖垮、全部 DOWN 之后才关闭 TUN。
    #[cfg(target_os = "windows")]
    crate::platform::tun_guard::on_repeat(host, port, REPEAT_LIMIT);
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
        // 已停用的上游不算：只要还有一个启用的上游没 DOWN，就不是「全部不可用」
        let statuses = ctx.state.statuses();
        let enabled = ctx.state.enabled_flags();
        let all_down = enabled.iter().any(|&on| on)
            && statuses
                .iter()
                .zip(enabled.iter())
                .all(|(s, on)| !on || matches!(s, HealthStatus::Down));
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

    #[cfg(target_os = "windows")]
    #[test]
    fn interleaved_targets_keep_their_own_counts() {
        let t0 = Instant::now();
        let mut map = RepeatMap::new();
        // 真机回归：环路的回声之间夹着其他流量，单槽计数会被反复清零
        for _ in 0..REPEAT_LIMIT - 1 {
            assert!(!map.bump("node:14501", t0));
            assert!(!map.bump("other:443", t0));
        }
        assert!(map.bump("node:14501", t0));
        let (_, other) = map
            .entries
            .iter()
            .find(|(k, _)| k == "other:443")
            .expect("other:443 仍在计数");
        assert_eq!(other.2, REPEAT_LIMIT - 1);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn stale_entries_are_pruned_and_table_is_bounded() {
        let t0 = Instant::now();
        let mut map = RepeatMap::new();
        map.bump("a:443", t0);
        let later = t0 + REPEAT_WINDOW + Duration::from_millis(1);
        map.bump("b:443", later);
        assert_eq!(map.entries.len(), 1);
        for i in 0..RepeatMap::MAX + 3 {
            map.bump(&format!("{i}:443"), later);
        }
        assert!(map.entries.len() <= RepeatMap::MAX);
    }
}
