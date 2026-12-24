//! E5：嗅探结果与系统 netstat 逐条对照（无遗漏/无误报）。

#[cfg(target_os = "windows")]
mod win {
    use std::collections::BTreeSet;
    use std::net::Ipv4Addr;

    use proxyone_core::platform::tun_peers;

    pub fn main() {
        let listeners = tun_peers::listener_pids(&[7890, 8890]).expect("listener table");
        let t = spawn_downloads();
        std::thread::sleep(std::time::Duration::from_millis(800));

        for (port, pids) in &listeners {
            for pid in pids {
                let ours: BTreeSet<Ipv4Addr> = tun_peers::pid_established_peers(*pid)
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let sys: BTreeSet<Ipv4Addr> = netstat_established_remotes(*pid)
                    .into_iter()
                    .filter(|ip| is_global(*ip))
                    .collect();
                println!("端口 {port} PID {pid}");
                println!("   嗅探   ({}): {:?}", ours.len(), ours);
                println!("   netstat({}): {:?}", sys.len(), sys);
                let missing: Vec<_> = sys.difference(&ours).collect();
                let extra: Vec<_> = ours.difference(&sys).collect();
                if missing.is_empty() && extra.is_empty() {
                    println!("   ✅ 完全一致");
                } else {
                    println!("   ❌ 遗漏 {missing:?}  多报 {extra:?}");
                }
            }
        }
        let _ = t.join();
    }

    fn netstat_established_remotes(pid: u32) -> Vec<Ipv4Addr> {
        let out = std::process::Command::new("netstat")
            .args(["-ano", "-p", "tcp"])
            .output()
            .expect("netstat");
        let text = String::from_utf8_lossy(&out.stdout);
        let pid_s = format!("{pid}");
        let mut v = Vec::new();
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // Proto Local Foreign State PID
            if cols.len() >= 5
                && cols[3] == "ESTABLISHED"
                && cols[4] == pid_s
                && let Some(ip) = cols[2].rsplit_once(':').and_then(|(ip, _)| ip.parse().ok())
            {
                v.push(ip);
            }
        }
        v.sort();
        v.dedup();
        v
    }

    fn is_global(ip: Ipv4Addr) -> bool {
        !(ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_multicast())
    }

    fn spawn_downloads() -> std::thread::JoinHandle<()> {
        std::thread::spawn(|| {
            for port in [7890u16, 8890] {
                std::thread::spawn(move || {
                    let _ = std::process::Command::new("curl")
                        .args([
                            "-s",
                            "-o",
                            "NUL",
                            "--max-time",
                            "6",
                            "-x",
                            &format!("http://127.0.0.1:{port}"),
                            "https://speed.cloudflare.com/__down?bytes=50000000",
                        ])
                        .status();
                });
            }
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
