//! Linux TUN + UDP 全链路 e2e（需 root / CAP_NET_ADMIN；自包含，不依赖真实上游/外网）。
//!
//! 链路：本进程 UDP socket 发往 fake-IP（未绑定接口）→ 被 TUN 抓走 → tun2proxy
//! 以 SOCKS5 UDP ASSOCIATE 交引擎 → `udp_relay` 选路（上游优先级链）→ 本机上游
//! 前向器（SOCKS5 UDP ASSOCIATE 服务端，忽略目标、固定转发到本机 UDP 回声目标）
//! → 回声 → 原路回到本进程的 UDP socket。覆盖：Linux TUN 入站 UDP、Linux
//! 回环上游出站豁免（nft cgroup）、UDP ASSOCIATE、NAT 表、上游 UDP 级联、流量
//! 统计；结束后引擎停止、适配器销毁（fail-open）。
//!
//! 为避免影响宿主机的 TUN / 路由，可在独立 network namespace 中运行：
//! ```text
//! sudo ip netns add po-udp-test
//! sudo ip link add veth-po type veth peer name veth-po-ns
//! sudo ip link set veth-po-ns netns po-udp-test
//! sudo ip addr add 192.168.50.2/24 dev veth-po && sudo ip link set veth-po up
//! sudo ip netns exec po-udp-test ip link set lo up
//! sudo ip netns exec po-udp-test ip link set veth-po-ns up
//! sudo ip netns exec po-udp-test ip addr add 192.168.50.1/24 dev veth-po-ns
//! sudo ip netns exec po-udp-test ip route add default via 192.168.50.2
//! cargo build -p proxyone-core --example tun_udp_e2e_linux
//! sudo ip netns exec po-udp-test ./target/debug/examples/tun_udp_e2e_linux
//! ```
//! 为保证跨平台 `cargo test --workspace` / `clippy --all-targets` 在 Windows 上也能
//! 编译本示例，不设 crate 级 `cfg(target_os = "linux")`；在非 Linux 上运行会在
//! 入口直接提示不支持并退出。
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use proxyone_core::config::{Config, UpstreamConfig};
use proxyone_core::engine::EngineHandle;
use proxyone_core::platform::tun_embed;
use proxyone_types::config::UpstreamKind;
use socks5_impl::Address;
use socks5_impl::server::auth::NoAuth;
use socks5_impl::server::connection::associate::AssociatedUdpSocket;
use socks5_impl::server::{AuthAdaptor, ClientConnection, IncomingConnection, Server};

/// 本地 UDP 回声目标（链路终点）。
const ECHO_ADDR: &str = "127.0.0.1:19998";
/// 本地 HTTP 目标（TUN 自检 / 上游健康检查走 TCP CONNECT 到这里）。
const TARGET_ADDR: &str = "127.0.0.1:19999";
const TARGET_BODY: &str = "PROXYONE-LINUX-TUN-UDP-OK";
/// 本地 SOCKS5 前向器（模拟本机 clash/mihomo 的回环上游）。用**非回环地址**
/// 监听：与引擎同进程的回环上游会被判为「监听方是 proxyone 自身」而拒绝豁免。
/// 可用 `PROXYONE_E2E_LAN_IP` 覆盖（默认 `192.168.50.1`，即示例 netns 的 veth 地址）。
const FORWARDER_PORT: u16 = 17778;
fn forwarder_addr() -> String {
    let ip = std::env::var("PROXYONE_E2E_LAN_IP").unwrap_or_else(|_| "192.168.50.1".into());
    format!("{ip}:{FORWARDER_PORT}")
}
/// 引擎混合入口。
const ENGINE_LISTEN: &str = "127.0.0.1:18081";
/// 经 fake-IP 进入 TUN 的域名（域名本身不参与最终转发）。
const PROBE_HOST: &str = "udp-e2e.proxyone.test";
/// 发往目标的 UDP 载荷（前向器/回声原样回传）。
const PAYLOAD: &[u8] = b"PROXYONE-LINUX-TUN-UDP";

fn main() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("该示例仅支持 Linux（Windows 请使用 tun_udp_e2e）");
        std::process::exit(2);
    }
    #[cfg(target_os = "linux")]
    {
        if let Err(e) = e2e() {
            eprintln!("\nLINUX UDP E2E FAILED: {e}");
            std::process::exit(1);
        }
        println!("\nLINUX UDP E2E PASSED: Linux TUN UDP 全链路验证通过");
    }
}

fn e2e() -> Result<(), Box<dyn std::error::Error>> {
    if !tun_embed::has_cap_net_admin() {
        return Err("需要 root 或 CAP_NET_ADMIN（可 sudo 运行）".into());
    }
    println!("[0] CAP_NET_ADMIN：OK");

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

    // 2) 本地 HTTP 目标（TUN 自检 / 上游健康检查）
    rt.spawn(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(TARGET_ADDR)
            .await
            .expect("bind target");
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    TARGET_BODY.len(),
                    TARGET_BODY
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    println!("[2] 本地 HTTP 目标 {TARGET_ADDR}：OK");

    // 3) 本地 SOCKS5 前向器：CONNECT → HTTP 目标；UDP ASSOCIATE → 回声目标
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
    println!("[3] 本地 SOCKS5 前向器 {}：OK", forwarder_addr());

    // 4) 引擎配置：TUN 开（默认 udp_enabled=true）、上游 = 本地前向器（socks5）
    let mut cfg = Config::default();
    cfg.general.listen = ENGINE_LISTEN.into();
    cfg.general.sysproxy = false;
    cfg.upstreams = vec![UpstreamConfig {
        name: "local-udp-forwarder".into(),
        addr: forwarder_addr(),
        kind: UpstreamKind::Socks5,
        priority: 1,
        username: None,
        password: None,
        enabled: true,
    }];
    cfg.cf_pool.enabled = false;
    // 可选：直连分支验证。目标为经 TUN 网段但仍走直连规则的非回环目标（如 1.2.3.4:20001），
    // 由测试环境通过 veth 对端主机提供回声；旁路 UDP socket 未打 SO_MARK 会被 TUN 抓回形成环路。
    let direct_target = std::env::var("PROXYONE_E2E_DIRECT_TARGET").ok();
    if direct_target.is_some() {
        cfg.routes.push(proxyone_core::config::RouteRule {
            host: "1.2.3.4".into(),
            action: proxyone_core::config::RouteAction::Direct,
            ..Default::default()
        });
    }
    cfg.tun.enabled = true;
    cfg.tun.udp_enabled = true;
    cfg.tun.udp_timeout = 5;
    cfg.tun.drain_secs = 0;
    // 引擎启动配置里清空转发规则（与 tun_udp_e2e 先例一致）
    let mut start_cfg = cfg.clone();
    start_cfg.routes = Vec::new();

    let mut engine = EngineHandle::new(&cfg);
    engine.start(start_cfg);
    println!("[4] 引擎已启动（{ENGINE_LISTEN}，TUN 开，udp_enabled=true）");

    // 5) 等 DNS 接管生效：不绑定的解析应返回 fake-IP（198.18.0.0/15）
    let pool: cidr::Ipv4Cidr = cfg.tun.fake_ip_pool.parse().expect("pool");
    let tun_dev = std::path::Path::new("/sys/class/net").join(&cfg.tun.tun_name);
    let started = std::time::Instant::now();
    let mut fake_ip = None;
    while started.elapsed() < Duration::from_secs(30) {
        if started.elapsed() > Duration::from_secs(3) && !tun_dev.exists() {
            print_logs(&engine);
            engine.stop();
            return Err("TUN 设备未创建（TUN 启用失败）".into());
        }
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
        std::thread::sleep(Duration::from_millis(300));
    }
    let Some(fake_ip) = fake_ip else {
        print_logs(&engine);
        engine.stop();
        return Err("30 秒内未见 DNS 接管生效（fake-IP）".into());
    };
    println!("[5] DNS 接管生效：{PROBE_HOST} → fake-IP {fake_ip}");

    // 6) 全链路 UDP：发往 fake-IP:20000（不绑定接口）→ TUN → 引擎 → 前向器 → 回声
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
                println!("[6] 收到 UDP 应答 {n} 字节，来自 {from}");
                Ok(buf)
            }
            Ok(Err(e)) => Err(format!("接收 UDP 失败: {e}")),
            Err(_) => Err("8 秒内无 UDP 应答（TUN → 引擎 → 前向器 → 回声 链路未通）".into()),
        }
    });
    let reply = match reply {
        Ok(r) => r,
        Err(e) => {
            print_logs(&engine);
            return Err(e.into());
        }
    };
    let mut expected = b"ECHO:".to_vec();
    expected.extend_from_slice(PAYLOAD);
    if reply != expected {
        print_logs(&engine);
        return Err(format!("应答内容不符：{:?}", String::from_utf8_lossy(&reply)).into());
    }
    println!("[6] UDP 全链路往返成功：fake-IP → TUN → 引擎 → 前向器 → 回声 ✅");

    // 7) 统计：上游的累计流量应体现这次 UDP 往返
    std::thread::sleep(Duration::from_millis(300));
    let snap = engine.snapshot();
    let up = &snap.upstreams[0];
    if up.bytes_up == 0 || up.bytes_down == 0 {
        print_logs(&engine);
        return Err(format!(
            "上游流量统计未计入 UDP：bytes_up={} bytes_down={}",
            up.bytes_up, up.bytes_down
        )
        .into());
    }
    println!(
        "[7] 上游流量统计：bytes_up={} bytes_down={} conns={}",
        up.bytes_up, up.bytes_down, up.conns
    );

    // 7b) 直连分支：目标 IP 经 TUN 进入引擎 → 规则直连 → 打标旁路 UDP socket 出站
    if let Some(target) = direct_target {
        let target: SocketAddr = target.parse()?;
        let payload = b"DIRECT-PING".to_vec();
        let reply: Result<Vec<u8>, String> = rt.block_on(async move {
            let sock = tokio::net::UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|e| format!("绑定 UDP socket 失败: {e}"))?;
            sock.send_to(&payload, target)
                .await
                .map_err(|e| format!("发送直连 UDP 失败: {e}"))?;
            let mut buf = vec![0u8; 2048];
            match tokio::time::timeout(Duration::from_secs(8), sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    buf.truncate(n);
                    println!("[7b] 收到直连 UDP 应答 {n} 字节，来自 {from}");
                    Ok(buf)
                }
                Ok(Err(e)) => Err(format!("接收直连 UDP 失败: {e}")),
                Err(_) => Err("8 秒内无直连 UDP 应答（SO_MARK 旁路未生效？）".into()),
            }
        });
        let reply = match reply {
            Ok(r) => r,
            Err(e) => {
                print_logs(&engine);
                engine.stop();
                return Err(e.into());
            }
        };
        let mut expected = b"DIRECT-ECHO:".to_vec();
        expected.extend_from_slice(b"DIRECT-PING");
        if reply != expected {
            print_logs(&engine);
            engine.stop();
            return Err(format!(
                "直连 UDP 应答内容不符：{:?}",
                String::from_utf8_lossy(&reply)
            )
            .into());
        }
        println!("[7b] 直连 UDP 分支往返成功（SO_MARK 旁路绕过 TUN）✅");
    }

    // 8) 停引擎 + fail-open 校验（Linux 设备消失即路由随设备失效）
    engine.stop();
    std::thread::sleep(Duration::from_secs(2));
    if std::path::Path::new("/sys/class/net")
        .join(&cfg.tun.tun_name)
        .exists()
    {
        return Err("引擎停止后适配器残留".into());
    }
    println!("[8] 引擎停止，适配器已销毁（fail-open）");
    Ok(())
}

fn print_logs(engine: &EngineHandle) {
    let snap = engine.snapshot();
    eprintln!("--- 引擎日志 ---");
    for l in &snap.logs {
        eprintln!("{}", l.line());
    }
}

/// 上游前向器的一条 SOCKS5 会话：
/// - CONNECT → 固定转发到 HTTP 目标；
/// - UDP ASSOCIATE → 固定转发到 UDP 回声目标。
async fn forwarder_session(incoming: IncomingConnection) -> std::io::Result<()> {
    let conn = incoming
        .authenticate()
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    match conn
        .wait_request()
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
    {
        ClientConnection::Connect(connect, _addr) => {
            let mut up = tokio::net::TcpStream::connect(TARGET_ADDR).await?;
            let mut conn = connect
                .reply(
                    socks5_impl::protocol::Reply::Succeeded,
                    Address::unspecified_v4(),
                )
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let _ = tokio::io::copy_bidirectional(&mut conn, &mut up).await;
        }
        ClientConnection::UdpAssociate(assoc, _) => {
            let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
            let relay_port = udp.local_addr()?.port();
            let mut assoc = assoc
                .reply(
                    socks5_impl::protocol::Reply::Succeeded,
                    Address::from(SocketAddr::from((Ipv4Addr::LOCALHOST, relay_port))),
                )
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let sock = AssociatedUdpSocket::from((udp, 4096));
            let target: SocketAddr = ECHO_ADDR.parse().expect("echo addr");
            let mut upstream: Option<tokio::net::UdpSocket> = None;
            loop {
                tokio::select! {
                    _ = assoc.wait_until_closed() => break,
                    r = sock.recv_from() => {
                        let Ok((pkt, frag, _dst, client)) = r else { break };
                        if frag != 0 || pkt.is_empty() {
                            continue;
                        }
                        if upstream.is_none() {
                            let u = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
                            u.connect(target).await?;
                            upstream = Some(u);
                        }
                        let up = upstream.as_ref().expect("upstream set");
                        let _ = up.send(&pkt).await;
                        let mut buf = vec![0u8; 2048];
                        let Ok(Ok(n)) =
                            tokio::time::timeout(Duration::from_secs(5), up.recv(&mut buf)).await
                        else {
                            continue;
                        };
                        let _ = sock
                            .send_to(&buf[..n], 0, Address::from(target), client)
                            .await;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}
