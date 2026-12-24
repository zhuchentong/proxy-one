//! 方案 A 多轮验证探针：嗅探上游进程节点连接的稳定性/延迟/覆盖面。
//!
//! 用法（普通权限即可）：
//! `cargo run --release -p proxyone-core --example tun_sniff_probe -- [采样次数] [间隔ms]`
//! 对 7890/8890 两个端口的属主进程做多次采样，打印每次的远端集合与并集。

#[cfg(target_os = "windows")]
mod win {
    use std::collections::{BTreeMap, BTreeSet};
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use proxyone_core::platform::tun_peers;

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        let rounds: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
        let gap_ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1000);
        let ports: Vec<u16> = vec![7890, 8890];

        let listeners = tun_peers::listener_pids(&ports).expect("listener table");
        println!("监听端口 → PID：{listeners:?}");
        let pids: Vec<u32> = listeners.values().flatten().copied().collect();

        let mut union: BTreeMap<u32, BTreeSet<Ipv4Addr>> = BTreeMap::new();
        let mut seen_rounds: BTreeMap<(u32, Ipv4Addr), usize> = BTreeMap::new();

        for round in 1..=rounds {
            println!("\n=== 第 {round}/{rounds} 轮采样 ===");
            let mut round_set: BTreeMap<u32, Vec<Ipv4Addr>> = BTreeMap::new();
            for &pid in &pids {
                let peers = tun_peers::pid_established_peers(pid).expect("connections");
                println!("  PID {pid}: {} 个远端 {peers:?}", peers.len());
                round_set.insert(pid, peers.clone());
                for ip in peers {
                    union.entry(pid).or_default().insert(ip);
                    *seen_rounds.entry((pid, ip)).or_default() += 1;
                }
            }
            if round < rounds {
                std::thread::sleep(Duration::from_millis(gap_ms));
            }
        }

        println!("\n=== 汇总：各 PID 远端并集（出现轮次/总轮次）===");
        for (pid, ips) in &union {
            println!("PID {pid} 并集 {} 个：", ips.len());
            for ip in ips {
                let n = seen_rounds[&(*pid, *ip)];
                let tag = if n == rounds { "稳定" } else { "间歇" };
                println!("   {ip}  {n}/{rounds} {tag}");
            }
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
