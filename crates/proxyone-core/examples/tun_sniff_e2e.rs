//! E6：端到端语义——TUN 接管期间，装了 bypass 的节点流量能否正常通行。
//!
//! 流程：建适配器 + 拆分路由（TUN 接管，但**没有数据面**——被 TUN 抓到的流量
//! 会直接黑洞）→ 对 mihomo 当前节点 IP 装 bypass → 经 clash 访问外网。
//! 预期：bypass 让节点连接绕开 TUN，访问成功；对照组（不装 bypass）应失败。
//! 这直接证明方案 A 的豁免在路由层面真实有效。

#[cfg(target_os = "windows")]
mod win {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use proxyone_core::platform::{tun_embed, tun_peers, tun_routes, tun_routes_spec};

    const TUN_NAME: &str = "proxyone-e6";

    pub fn main() {
        if let Err(e) = run() {
            eprintln!("\nE6 FAILED: {e}");
            cleanup();
            std::process::exit(1);
        }
        println!("\nE6 PASSED: bypass 路由确实让节点流量绕开 TUN");
    }

    fn run() -> Result<(), Box<dyn std::error::Error>> {
        if !tun_embed::is_elevated() {
            return Err("需要管理员令牌".into());
        }
        let Some((gw, dev, plen)) = tun_routes_spec::detect_default() else {
            return Err("无默认路由".into());
        };
        println!("[0] 默认路由 gw={gw} dev={dev} /{plen}");

        // 1) 让 mihomo 建立节点连接，轮询直到采到（curl 启动+握手需要时间；E4 实测 ~120ms 热连，冷启动更久）
        let listeners = tun_peers::listener_pids(&[7890])?;
        let pid = *listeners
            .get(&7890)
            .and_then(|v| v.first())
            .ok_or("7890 无监听")?;
        let mut download = vec![spawn_download(30), spawn_download(30)];
        let t0 = std::time::Instant::now();
        let nodes = loop {
            let n = tun_peers::pid_established_peers(pid)?;
            if !n.is_empty() {
                break n;
            }
            if t0.elapsed() > Duration::from_secs(12) {
                return Err(format!(
                    "12s 内未采到 mihomo 节点（PID {pid}）；请确认 clash 正常工作"
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        println!(
            "[1] mihomo 节点（{}ms 后采到）：{nodes:?}",
            t0.elapsed().as_millis()
        );
        let node = *nodes.first().ok_or("未采到节点")?;

        // 2) 建适配器 + 拆分路由（无数据面 → TUN 内流量黑洞）
        let mut cfg = tun::Configuration::default();
        cfg.tun_name(TUN_NAME)
            .address("10.112.0.1")
            .netmask("255.255.255.0")
            .up();
        let device = tun::Device::new(&cfg).map_err(|e| format!("建适配器: {e}"))?;
        let spec = tun_routes_spec::TunRouteSpec {
            tun_name: TUN_NAME.into(),
            gateway: gw,
            dev: dev.clone(),
            fwmark: 0,
            table: 0,
            bypass_hosts: vec![],
            bypass_prefixes: vec![],
            auto_bypass_direct: false,
            prio: 0,
            onlink_prefix: plen,
            fake_ip_pool: tun_routes_spec::fake_ip_pool_from_config("198.18.0.0/15"),
        };
        block_on(tun_routes::post_apply(&spec))?;
        println!("[2] 适配器 + 拆分路由已装（TUN 内无数据面 = 黑洞）");

        // 3) 对照：不装 bypass，新连接应被 TUN 黑洞掉
        let r = probe_via_clash("对照组-无bypass");
        println!("[3] 对照（无 bypass）：{r}");

        // 4) 装上 bypass，新连接应绕开 TUN 成功
        block_on(tun_routes::install_bypass(&[node], &spec))?;
        std::thread::sleep(Duration::from_millis(300));
        let r2 = probe_via_clash("实验组-有bypass");
        println!("[4] 实验（有 bypass）：{r2}");
        for d in download.drain(..) {
            let _ = d.join();
        }

        cleanup_with_spec(&spec, device);
        // curl -w "%{http_code}" 输出的是纯数字状态码（如 "204"），2xx/3xx 即通行
        let code_ok = |s: &str| {
            s.rsplit_once(": ")
                .and_then(|(_, v)| v.split_whitespace().next())
                .and_then(|c| c.parse::<u16>().ok())
                .is_some_and(|c| (200..400).contains(&c))
        };
        let control_blocked = !code_ok(&r);
        let experiment_ok = code_ok(&r2);
        println!("[5] 对照组被黑洞：{control_blocked}   实验组通行：{experiment_ok}");
        if !control_blocked {
            return Err(
                format!("对照组未被 TUN 黑洞（{r}）——实验前提不成立，bypass 效果无法证明").into(),
            );
        }
        if !experiment_ok {
            return Err(format!("装 bypass 后仍不通：{r2}").into());
        }
        Ok(())
    }

    fn probe_via_clash(tag: &str) -> String {
        let out = std::process::Command::new("curl")
            .args([
                "-s",
                "-o",
                "NUL",
                "-w",
                "%{http_code} %{time_total}s",
                "--max-time",
                "8",
                "-x",
                "http://127.0.0.1:7890",
                "https://www.gstatic.com/generate_204",
            ])
            .output()
            .expect("curl");
        format!("{tag}: {}", String::from_utf8_lossy(&out.stdout).trim())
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

    fn block_on(
        f: impl std::future::Future<Output = std::io::Result<()>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(f)?;
        Ok(())
    }

    fn cleanup_with_spec(spec: &tun_routes_spec::TunRouteSpec, device: tun::Device) {
        let _ = block_on(tun_routes::revert(spec));
        drop(device);
        std::thread::sleep(Duration::from_secs(1));
        let _ = block_on(tun_routes::revert(spec));
    }

    fn cleanup() {
        // 异常路径兜底：尽力还原路由（适配器随进程死亡自动销毁）
        let _ = std::process::Command::new("route")
            .args(["delete", "0.0.0.0", "mask", "128.0.0.0"])
            .output();
        let _ = std::process::Command::new("route")
            .args(["delete", "128.0.0.0", "mask", "128.0.0.0"])
            .output();
        let _ = Ipv4Addr::UNSPECIFIED;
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
