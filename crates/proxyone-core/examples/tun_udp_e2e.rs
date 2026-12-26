//! Windows TUN + UDP 全链路 e2e（S7，需管理员运行；自包含，不依赖真实上游/外网）。
//!
//! 链路：本进程 UDP socket 发往 fake-IP（未绑定接口）→ 被 TUN 抓走 → tun2proxy
//! 以 SOCKS5 UDP ASSOCIATE 交引擎 → `udp_relay` 选路（上游优先级链）→ 本地上游
//! 前向器（SOCKS5 UDP ASSOCIATE 服务端，忽略目标、固定转发到本地 UDP 回声目标）
//! → 回声 → 原路回到本进程的 UDP socket。覆盖：TUN 入站 UDP、UDP ASSOCIATE、
//! NAT 表、上游 UDP 级联、流量统计；结束后引擎停止、适配器销毁（fail-open）。
//!
//! 运行（管理员终端，仓库根目录）：
//! `cargo run --release -p proxyone-core --example tun_udp_e2e`

#[cfg(target_os = "windows")]
mod win {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use proxyone_core::config::{Config, UpstreamConfig};
    use proxyone_core::engine::EngineHandle;
    use proxyone_core::platform::tun_routes;
    use proxyone_types::config::UpstreamKind;
    use socks5_impl::Address;
    use socks5_impl::server::auth::NoAuth;
    use socks5_impl::server::connection::associate::AssociatedUdpSocket;
    use socks5_impl::server::{AuthAdaptor, ClientConnection, IncomingConnection, Server};

    /// 本地 UDP 回声目标（链路终点）。
    const ECHO_ADDR: &str = "127.0.0.1:19998";
    /// 本地 SOCKS5 UDP 前向器（模拟 clash/mihomo 这类本机上游）。
    ///
    /// 用**本机物理网卡 IP**而非 127.0.0.1 监听：Windows 的反环豁免只嗅探回环上游
    /// （127.0.0.1:port）所在进程的节点连接；本示例的前向器没有真实远端节点连接，
    /// 走回环地址会被判为 UNPROTECTED 而拒转发。用 LAN IP 不触发豁免检查，
    /// 出站经 `IP_UNICAST_IF` 绑物理口直连到本机自己的 LAN 地址（与真实上游等价）。
    /// 可用环境变量 `PROXYONE_E2E_LAN_IP` 覆盖（默认 192.168.1.59）。
    const FORWARDER_PORT: u16 = 17778;
    fn forwarder_addr() -> String {
        let ip = std::env::var("PROXYONE_E2E_LAN_IP").unwrap_or_else(|_| "192.168.1.59".into());
        format!("{ip}:{FORWARDER_PORT}")
    }
    const ENGINE_LISTEN: &str = "127.0.0.1:18081";
    /// 经 fake-IP 进入 TUN 的域名（域名本身不参与最终转发）。
    const PROBE_HOST: &str = "udp-e2e.proxyone.test";
    /// 发往目标的 UDP 载荷（前向器/回声原样回传）。
    const PAYLOAD: &[u8] = b"PROXYONE-TUN-UDP-E2E";

    pub fn main() {
        if let Err(e) = e2e() {
            eprintln!("\nUDP E2E FAILED: {e}");
            std::process::exit(1);
        }
        println!("\nUDP E2E PASSED: Windows TUN UDP 全链路验证通过");
    }

    fn e2e() -> Result<(), Box<dyn std::error::Error>> {
        use proxyone_core::platform::tun_embed;

        if !tun_embed::is_elevated() {
            return Err("需要管理员令牌（请以管理员终端运行）".into());
        }
        println!("[0] 管理员令牌：OK");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        // 1) 本地 UDP 回声目标：原样回传，回复前缀带标记便于确认
        rt.spawn(async {
            let echo = tokio::net::UdpSocket::bind(ECHO_ADDR)
                .await
                .expect("bind echo");
            let mut buf = vec![0u8; 2048];
            loop {
                let Ok((n, peer)) = echo.recv_from(&mut buf).await else {
                    break;
                };
                let mut reply = b"ECHO:".to_vec();
                reply.extend_from_slice(&buf[..n]);
                let _ = echo.send_to(&reply, peer).await;
            }
        });
        println!("[1] 本地 UDP 回声目标 {ECHO_ADDR}：OK");

        // 2) 本地 SOCKS5 UDP 前向器：只实现 UDP ASSOCIATE，固定转发到回声目标
        rt.spawn(async {
            let listener = tokio::net::TcpListener::bind(("0.0.0.0", FORWARDER_PORT))
                .await
                .expect("bind forwarder");
            let auth: AuthAdaptor = Arc::new(NoAuth);
            let server = Server::new(listener, auth);
            loop {
                let Ok((incoming, _)) = server.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = forwarder_session(incoming).await;
                });
            }
        });
        println!("[2] 本地 SOCKS5 UDP 前向器 {}：OK", forwarder_addr());

        // 3) 引擎配置：TUN 开（默认 udp_enabled=true）、上游 = 本地前向器（socks5）
        let mut cfg = Config::default();
        cfg.general.listen = ENGINE_LISTEN.into();
        cfg.upstreams = vec![UpstreamConfig {
            name: "local-udp-forwarder".into(),
            addr: forwarder_addr(),
            kind: UpstreamKind::Socks5,
            priority: 1,
            username: None,
            password: None,
            enabled: true,
        }];
        cfg.tun.enabled = true;
        // 引擎启动配置里清空转发规则（与 tun_e2e 先例一致）
        let mut start_cfg = cfg.clone();
        start_cfg.routes = Vec::new();

        let mut engine = EngineHandle::new(&cfg);
        engine.start(start_cfg);
        println!("[3] 引擎已启动（{ENGINE_LISTEN}，TUN 开，udp_enabled=true）");

        // 4) 等 DNS 接管生效：不绑定的解析应返回 fake-IP（198.18.0.0/15）
        let pool: cidr::Ipv4Cidr = cfg.tun.fake_ip_pool.parse().expect("pool");
        let mut fake_ip = None;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(500));
            let ips = rt.block_on(async {
                proxyone_core::engine::egress::dns_lookup_plain(PROBE_HOST)
                    .await
                    .unwrap_or_default()
            });
            if let Some(ip) = ips.first()
                && pool.contains(ip)
            {
                fake_ip = Some(*ip);
                break;
            }
        }
        let Some(fake_ip) = fake_ip else {
            return Err("30 秒内未见 DNS 接管生效（fake-IP）".into());
        };
        println!("[4] DNS 接管生效：{PROBE_HOST} → fake-IP {fake_ip}");

        // 5) 全链路 UDP：发往 fake-IP:20000（不绑定接口）→ TUN → 引擎 → 前向器 → 回声
        let payload = PAYLOAD.to_vec();
        let reply: Result<Vec<u8>, String> = rt.block_on(async move {
            let sock = tokio::net::UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|e| format!("绑定 UDP socket 失败: {e}"))?;
            let dst = SocketAddr::from((fake_ip, 20000));
            sock.send_to(&payload, dst)
                .await
                .map_err(|e| format!("发送 UDP 失败: {e}"))?;
            let mut buf = vec![0u8; 2048];
            match tokio::time::timeout(Duration::from_secs(8), sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    buf.truncate(n);
                    println!("[5] 收到 UDP 应答 {n} 字节，来自 {from}");
                    Ok(buf)
                }
                Ok(Err(e)) => Err(format!("接收 UDP 失败: {e}")),
                Err(_) => Err("8 秒内无 UDP 应答（TUN → 引擎 → 前向器 → 回声 链路未通）".into()),
            }
        });
        let reply = reply?;
        let mut expected = b"ECHO:".to_vec();
        expected.extend_from_slice(PAYLOAD);
        if reply != expected {
            return Err(format!("应答内容不符：{:?}", String::from_utf8_lossy(&reply)).into());
        }
        println!("[5] UDP 全链路往返成功：fake-IP → TUN → 引擎 → 前向器 → 回声 ✅");

        // 6) 统计：上游的累计流量应体现这次 UDP 往返
        std::thread::sleep(Duration::from_millis(300));
        let snap = engine.snapshot();
        let up = &snap.upstreams[0];
        if up.bytes_up == 0 || up.bytes_down == 0 {
            return Err(format!(
                "上游流量统计未计入 UDP：bytes_up={} bytes_down={}",
                up.bytes_up, up.bytes_down
            )
            .into());
        }
        println!(
            "[6] 上游流量统计：bytes_up={} bytes_down={} conns={}",
            up.bytes_up, up.bytes_down, up.conns
        );

        // 7) 停引擎 + fail-open 校验
        engine.stop();
        std::thread::sleep(Duration::from_secs(2));
        if tun_routes::dev_ifindex(&cfg.tun.tun_name).is_ok() {
            return Err("引擎停止后适配器残留".into());
        }
        println!("[7] 引擎停止，适配器已销毁（fail-open）");
        Ok(())
    }

    /// 上游前向器的一条 UDP ASSOCIATE 会话：收 SOCKS5 UDP 报文 → 发给固定回声目标 →
    /// 把回声应答按 SOCKS5 UDP 报文回给客户端。
    async fn forwarder_session(incoming: IncomingConnection) -> std::io::Result<()> {
        let conn = incoming
            .authenticate()
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let ClientConnection::UdpAssociate(assoc, _) = conn
            .wait_request()
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
        else {
            return Ok(());
        };
        // 回给上游的 relay 地址必须是可达的 LAN IP（0.0.0.0 不是有效目标）
        let udp = tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await?;
        let relay_ip =
            std::env::var("PROXYONE_E2E_LAN_IP").unwrap_or_else(|_| "192.168.1.59".into());
        let relay_ip: std::net::Ipv4Addr = relay_ip.parse().map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("LAN IP 非法: {e}"),
            )
        })?;
        let mut assoc = assoc
            .reply(
                socks5_impl::protocol::Reply::Succeeded,
                Address::from(SocketAddr::from((relay_ip, udp.local_addr()?.port()))),
            )
            .await?;
        let sock = AssociatedUdpSocket::from((udp, 4096));
        let target: SocketAddr = ECHO_ADDR.parse().expect("echo addr");

        let mut upstream = None;
        loop {
            tokio::select! {
                _ = assoc.wait_until_closed() => break,
                r = sock.recv_from() => {
                    let Ok((pkt, frag, _dst, client)) = r else { break };
                    if frag != 0 || pkt.is_empty() {
                        continue;
                    }
                    if upstream.is_none() {
                        let u = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
                        u.connect(target).await?;
                        upstream = Some(u);
                    }
                    let up = upstream.as_ref().expect("upstream set");
                    let _ = up.send(&pkt).await;
                    let mut buf = vec![0u8; 2048];
                    let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), up.recv(&mut buf)).await
                    else {
                        continue;
                    };
                    // 回给客户端：源地址标注为固定回声目标
                    let _ = sock
                        .send_to(&buf[..n], 0, Address::from(target), client)
                        .await;
                }
            }
        }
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
