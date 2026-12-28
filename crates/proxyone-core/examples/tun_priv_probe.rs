//! Windows TUN 特权链路探针（S4 端到端验证，需管理员运行）。
//!
//! 覆盖并逐项回收：wintun 建适配器（open-or-create）→ 适配器就绪检测 →
//! 拆分路由安装/校验/回收 → DNS 接管/校验/清除 → fail-open（适配器销毁后
//! 拆分路由随消失）。全部操作可逆，退出后系统恢复原状。
//!
//! 运行（管理员终端，仓库根目录）：
//! `cargo run --release -p proxyone-core --example tun_priv_probe`
//!
//! 非 Windows 平台编译为 no-op。

#[cfg(target_os = "windows")]
mod win {
    pub fn main() {
        let r = probe();
        if let Err(e) = r {
            eprintln!("\nPROBE FAILED: {e}");
            std::process::exit(1);
        }
        println!("\nPROBE PASSED: 特权链路全部验证通过");
    }

    fn step(n: usize, name: &str) {
        println!("[{n}] {name} …");
    }

    fn probe() -> Result<(), Box<dyn std::error::Error>> {
        use proxyone_core::platform::{tun_dns, tun_embed, tun_routes, tun_routes_spec};

        if !tun_embed::is_elevated() {
            return Err("需要管理员令牌（请以管理员终端运行）".into());
        }
        println!("[0] 管理员令牌：OK");

        // 1) 默认路由探测（非特权即可，一并核对）
        let Some((gw, dev, plen)) = tun_routes_spec::detect_default() else {
            return Err("未探测到 IPv4 默认路由".into());
        };
        println!("[1] 默认路由：gw={gw} dev={dev} onlink=/{plen}");

        // 2) 建 wintun 适配器（open-or-create）
        step(2, "创建 wintun 适配器 proxyone-probe");
        let mut cfg = tun::Configuration::default();
        cfg.tun_name("proxyone-probe")
            .address("10.111.0.1")
            .netmask("255.255.255.0")
            .mtu(1500)
            .up();
        let device = tun::Device::new(&cfg).map_err(|e| format!("建适配器失败: {e}"))?;
        println!("    适配器已创建");

        // 3) 就绪检测（ifIndex）
        step(3, "适配器就绪检测");
        let idx = {
            let _ = &device;
            tun_routes::dev_ifindex("proxyone-probe").map_err(|e| format!("适配器未就绪: {e}"))?
        };
        println!("    ifIndex={idx}");

        // 4) 拆分路由安装 + 校验
        step(4, "安装拆分路由 0/1 + 128/1");
        let spec = tun_routes_spec::TunRouteSpec {
            tun_name: "proxyone-probe".into(),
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
        futures_block(tun_routes::post_apply(&spec))?;
        verify_split_routes(true)?;

        // 5) DNS 接管 + 校验 + 清除
        step(5, "DNS 接管（适配器 DNS → 198.18.0.1 + flush）");
        tun_dns::set_tun_dns("proxyone-probe")?;
        tun_dns::flush_dns_cache()?;
        let dns_out = std::process::Command::new("netsh")
            .args(["interface", "ip", "show", "dns", "name=proxyone-probe"])
            .output()?;
        let dns_txt = String::from_utf8_lossy(&dns_out.stdout);
        if !dns_txt.contains("198.18.0.1") {
            return Err(format!("适配器 DNS 未生效：{dns_txt}").into());
        }
        println!("    适配器 DNS 已接管");
        tun_dns::clear_tun_dns("proxyone-probe").ok();
        tun_dns::flush_dns_cache().ok();

        // 6) fail-open：drop 适配器 → 拆分路由应随之消失
        step(6, "fail-open：销毁适配器，拆分路由应自动消失");
        drop(device);
        std::thread::sleep(std::time::Duration::from_secs(2));
        if tun_routes::dev_ifindex("proxyone-probe").is_ok() {
            return Err("适配器未被销毁（wintun 句柄生命周期语义不符）".into());
        }
        verify_split_routes(false)?;

        // 7) 显式 revert（应幂等无错）
        futures_block(tun_routes::revert(&spec))?;
        println!("[7] revert 幂等回收：OK");
        Ok(())
    }

    fn verify_split_routes(expect: bool) -> Result<(), Box<dyn std::error::Error>> {
        let rows = route_table();
        // route print 的列是对齐空格分隔；拆分路由 = 目的 0.0.0.0/128.0.0.0 且掩码 128.0.0.0
        let split = rows.iter().any(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            cols.len() >= 2
                && cols[1] == "128.0.0.0"
                && (cols[0] == "0.0.0.0" || cols[0] == "128.0.0.0")
        });
        match (expect, split) {
            (true, true) => println!("    拆分路由已安装"),
            (false, false) => println!("    拆分路由已随适配器消失（fail-open 成立）"),
            (true, false) => {
                // 诊断输出：把 active 路由段的相关行打出来辅助定位
                println!("    --- route print 相关行 ---");
                for l in rows
                    .iter()
                    .filter(|l| l.contains("128.0.0.0") || l.contains("On-link"))
                {
                    println!("    |{l}|");
                }
                return Err("拆分路由未出现".into());
            }
            (false, true) => return Err("拆分路由残留——fail-open 不成立！".into()),
        }
        Ok(())
    }

    fn route_table() -> Vec<String> {
        let out = std::process::Command::new("route")
            .args(["print", "-4"])
            .output()
            .expect("route print");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect()
    }

    /// examples 无 tokio runtime，用临时 current_thread runtime 驱动 async 模块 API
    /// 并收拢 io::Result。
    fn futures_block(
        f: impl std::future::Future<Output = std::io::Result<()>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(f)?;
        Ok(())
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
