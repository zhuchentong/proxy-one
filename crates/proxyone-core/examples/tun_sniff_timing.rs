//! E3：嗅探时效验证——节点连接是按需短命的，必须在流量进行中采到才有意义。
//!
//! 后台持续经 7890/8890 下载，同时高频嗅探，统计「整个下载期间各远端被采到的
//! 次数」与「首次采到的延迟」。

#[cfg(target_os = "windows")]
mod win {
    use std::collections::{BTreeMap, BTreeSet};
    use std::net::Ipv4Addr;
    use std::time::{Duration, Instant};

    use proxyone_core::platform::tun_peers;

    pub fn main() {
        let ports: Vec<u16> = vec![7890, 8890];
        let listeners = tun_peers::listener_pids(&ports).expect("listener table");
        let pids: Vec<u32> = listeners.values().flatten().copied().collect();
        println!("属主 PID：{pids:?}");

        // 后台流量：两路各持续下载 ~8 秒
        let traffic = std::thread::spawn(|| {
            for port in [7890u16, 8890] {
                std::thread::spawn(move || {
                    let _ = std::process::Command::new("curl")
                        .args([
                            "-s",
                            "-o",
                            "NUL",
                            "--max-time",
                            "8",
                            "-x",
                            &format!("http://127.0.0.1:{port}"),
                            "https://speed.cloudflare.com/__down?bytes=50000000",
                        ])
                        .status();
                });
            }
        });
        std::thread::sleep(Duration::from_millis(300)); // 让连接先建立
        let t0 = Instant::now();

        let mut hits: BTreeMap<(u32, Ipv4Addr), usize> = BTreeMap::new();
        let mut first_seen: BTreeMap<(u32, Ipv4Addr), Duration> = BTreeMap::new();
        let mut samples = 0usize;
        let mut samples_with_any = 0usize;
        while t0.elapsed() < Duration::from_secs(8) {
            samples += 1;
            let mut any = false;
            for &pid in &pids {
                for ip in tun_peers::pid_established_peers(pid).unwrap_or_default() {
                    any = true;
                    *hits.entry((pid, ip)).or_default() += 1;
                    first_seen.entry((pid, ip)).or_insert_with(|| t0.elapsed());
                }
            }
            if any {
                samples_with_any += 1;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = traffic.join();

        println!("\n采样 {samples} 次（50ms 间隔），其中 {samples_with_any} 次至少采到 1 个远端");
        let union: BTreeSet<(u32, Ipv4Addr)> = hits.keys().copied().collect();
        println!("并集 {} 个远端：", union.len());
        for (pid, ip) in &union {
            let pct = hits[&(*pid, *ip)] * 100 / samples;
            let delay = first_seen[&(*pid, *ip)];
            println!("   PID {pid}  {ip:15} 采到 {pct:3}% 的采样  首见 {delay:?}");
        }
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
