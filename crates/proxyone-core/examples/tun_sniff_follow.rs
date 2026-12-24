//! E4：节点变化跟随性——连接结束后旧远端何时从嗅探中消失、新连接何时被采到。
//!
//! 阶段 1：持续下载 4s → 采到节点；阶段 2：停止下载 → 每 100ms 采样看远端
//! 何时消失（决定 bypass 路由能否及时撤下，避免残留）；阶段 3：再次下载 →
//! 看新连接多快被采到。

#[cfg(target_os = "windows")]
mod win {
    use std::collections::BTreeSet;
    use std::time::{Duration, Instant};

    use proxyone_core::platform::tun_peers;

    pub fn main() {
        let listeners = tun_peers::listener_pids(&[7890]).expect("listener table");
        let pid = *listeners.get(&7890).expect("7890 无监听").first().unwrap();
        println!("mihomo PID {pid}");

        // 阶段 1：建立连接
        let t = spawn_download(4);
        std::thread::sleep(Duration::from_millis(800));
        let during = tun_peers::pid_established_peers(pid).unwrap_or_default();
        println!("[阶段1] 下载中远端：{during:?}");
        let _ = t.join();

        // 阶段 2：断开后看消失延迟
        let t_off = Instant::now();
        let mut gone_at = None;
        while t_off.elapsed() < Duration::from_secs(10) {
            let now: BTreeSet<_> = tun_peers::pid_established_peers(pid)
                .unwrap_or_default()
                .into_iter()
                .collect();
            if now.is_empty() {
                gone_at = Some(t_off.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        match gone_at {
            Some(d) => println!("[阶段2] 旧远端在断开后 {d:?} 从嗅探中消失"),
            None => println!("[阶段2] 10s 内旧远端仍存在（可能是 keep-alive 长连接）"),
        }

        // 阶段 3：再连，看跟上速度
        let t2 = spawn_download(4);
        let t_on = Instant::now();
        let mut seen_at = None;
        while t_on.elapsed() < Duration::from_secs(8) {
            if !tun_peers::pid_established_peers(pid)
                .unwrap_or_default()
                .is_empty()
            {
                seen_at = Some(t_on.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        match seen_at {
            Some(d) => println!("[阶段3] 新连接在 {d:?} 后被采到（含 curl 启动+握手时间）"),
            None => println!("[阶段3] 8s 内未采到新连接"),
        }
        let _ = t2.join();
    }

    fn spawn_download(secs: u16) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let _ = std::process::Command::new("curl")
                .args([
                    "-s",
                    "-o",
                    "NUL",
                    "--max-time",
                    &secs.to_string(),
                    "-x",
                    "http://127.0.0.1:7890",
                    "https://speed.cloudflare.com/__down?bytes=50000000",
                ])
                .status();
        })
    }
}

#[cfg(target_os = "windows")]
fn main() {
    win::main();
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("该示例仅支持 Windows");
}
