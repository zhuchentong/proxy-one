//! S1 验证：Windows 下 UDP 出站 socket 绑定物理口（IP_UNICAST_IF）能否绕开 TUN 接管。
//!
//! 流程：建适配器 + 拆分路由（TUN 黑洞，无数据面）→ 对一个公网 UDP 服务
//! （DNS 223.5.5.5:53——最稳定的 UDP 回包源）发查询：
//!   对照组：普通 UDP socket → 应被 TUN 黑洞（超时）
//!   实验组：IP_UNICAST_IF 绑物理口 → 应收到 DNS 应答
//! 证明方案 §4「Direct 出站绕 TUN」在 Windows 上对 UDP 成立。

#[cfg(target_os = "windows")]
mod win {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use proxyone_core::platform::{tun_embed, tun_routes, tun_routes_spec};

    const TUN_NAME: &str = "proxyone-s1";
    const DNS_SERVER: Ipv4Addr = Ipv4Addr::new(223, 5, 5, 5);

    pub fn main() {
        if let Err(e) = run() {
            eprintln!("\nS1 FAILED: {e}");
            cleanup();
            std::process::exit(1);
        }
        println!("\nS1 PASSED: IP_UNICAST_IF 让 UDP 出站绕开 TUN（Windows）");
    }

    fn run() -> Result<(), Box<dyn std::error::Error>> {
        if !tun_embed::is_elevated() {
            return Err("需要管理员令牌".into());
        }
        let Some((gw, dev, plen)) = tun_routes_spec::detect_default() else {
            return Err("无默认路由".into());
        };
        let ifindex = tun_routes::dev_ifindex(&dev)?;
        println!("[0] 默认路由 gw={gw} dev={dev} /{plen} ifindex={ifindex}");

        // 1) 建适配器 + 拆分路由（无数据面 → 黑洞）
        let mut cfg = tun::Configuration::default();
        cfg.tun_name(TUN_NAME)
            .address("10.113.0.1")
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
        println!("[1] TUN 接管已装（黑洞）");

        // 2) 对照组：普通 UDP socket 发 DNS 查询 → 应超时
        let r_plain = dns_query_plain();
        println!("[2] 对照（未绑物理口）：{r_plain}");

        // 3) 实验组：绑物理口的 UDP socket（复用 egress 的旁路实现）
        proxyone_core::engine::egress::set_egress_iface(ifindex);
        let r_bound = dns_query_bound()?;
        proxyone_core::engine::egress::deactivate();
        println!("[3] 实验（IP_UNICAST_IF 绑物理口）：{r_bound}");

        cleanup_with(&spec, device);
        if !r_plain.contains("超时") && !r_plain.contains("失败") {
            return Err(format!("对照组未被 TUN 黑洞（{r_plain}）——实验前提不成立").into());
        }
        if !r_bound.contains("应答") {
            return Err(format!("绑物理口的 UDP 仍不通：{r_bound}").into());
        }
        Ok(())
    }

    fn dns_query_plain() -> String {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let s = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
            s.connect((DNS_SERVER, 53)).await.unwrap();
            let q = build_dns_query("www.example.com");
            s.send(&q).await.unwrap();
            let mut buf = vec![0u8; 512];
            match tokio::time::timeout(Duration::from_secs(4), s.recv(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => format!("收到应答 {n} 字节"),
                Ok(_) => "空应答".into(),
                Err(_) => "超时（被 TUN 黑洞）".into(),
            }
        })
    }

    /// 复用引擎 egress 的 Windows 旁路 socket 实现：设 iface 后经 connect_out 路径不可用于 UDP，
    /// 这里直接复刻其 new_bound_socket 逻辑（SOCK_DGRAM + IP_UNICAST_IF）。
    fn dns_query_bound() -> Result<String, Box<dyn std::error::Error>> {
        use windows_sys::Win32::Networking::WinSock::{
            AF_INET, FIONBIO, IPPROTO_IP, SOCK_DGRAM, SOCKET_ERROR, WSADATA, WSAGetLastError,
            ioctlsocket, setsockopt, socket,
        };
        const IP_UNICAST_IF: i32 = 31;
        unsafe {
            // WSAStartup（example 进程可能未初始化 WinSock）
            let mut wsa: WSADATA = std::mem::zeroed();
            windows_sys::Win32::Networking::WinSock::WSAStartup(0x0202, &mut wsa);
            let ifindex = proxyone_core::engine::egress::egress_iface();
            let s = socket(AF_INET as i32, SOCK_DGRAM, 0);
            if s == SOCKET_ERROR as usize {
                return Err(format!("socket: {}", WSAGetLastError()).into());
            }
            let v = ifindex.to_be();
            let rc = setsockopt(s, IPPROTO_IP, IP_UNICAST_IF, &v as *const _ as *const _, 4);
            if rc == SOCKET_ERROR {
                let e = WSAGetLastError();
                windows_sys::Win32::Networking::WinSock::closesocket(s);
                return Err(format!("setsockopt IP_UNICAST_IF: {e}").into());
            }
            let mut nb: u32 = 1;
            ioctlsocket(s, FIONBIO, &mut nb);
            let std_sock = std::net::UdpSocket::from_raw_socket(s as u64);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let r: std::io::Result<String> = rt.block_on(async {
                // from_std 会向 reactor 注册，必须在 runtime 内调用
                let sock = tokio::net::UdpSocket::from_std(std_sock)?;
                sock.connect((DNS_SERVER, 53)).await?;
                let q = build_dns_query("www.example.com");
                sock.send(&q).await?;
                let mut buf = vec![0u8; 512];
                let out =
                    match tokio::time::timeout(Duration::from_secs(4), sock.recv(&mut buf)).await {
                        Ok(Ok(n)) if n > 0 => format!("收到应答 {n} 字节"),
                        Ok(_) => "空应答".to_string(),
                        Err(_) => "超时".to_string(),
                    };
                Ok(out)
            });
            Ok(r?)
        }
    }

    use std::os::windows::io::FromRawSocket;

    fn build_dns_query(name: &str) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&[0, 1, 0, 1]);
        q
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

    fn cleanup_with(spec: &tun_routes_spec::TunRouteSpec, device: tun::Device) {
        let _ = block_on(tun_routes::revert(spec));
        drop(device);
        std::thread::sleep(Duration::from_secs(1));
        let _ = block_on(tun_routes::revert(spec));
    }

    fn cleanup() {
        let _ = std::process::Command::new("route")
            .args(["delete", "0.0.0.0", "mask", "128.0.0.0"])
            .output();
        let _ = std::process::Command::new("route")
            .args(["delete", "128.0.0.0", "mask", "128.0.0.0"])
            .output();
        let _: Option<SocketAddr> = None;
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
