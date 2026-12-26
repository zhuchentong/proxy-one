//! 真实上游 UDP 探针（S7 补充，无需管理员/无需 TUN）。
//!
//! 流程：本进程起一个关闭 TUN 的引擎（`tun.enabled=false`），上游指向给定的本机
//! SOCKS5 上游（如 clash/mihomo 7890、fmclient 8890）；用 socks5-impl 客户端对
//! 引擎做 UDP ASSOCIATE，发一个 NTP 查询（UDP/123）；打印是否收到应答与上游
//! 流量统计。用来验证「引擎 udp_relay → 真实上游 UDP ASSOCIATE → 节点 → Internet」
//! 这一段的实际可用性（上游节点是否支持 UDP 由上游自己决定）。
//!
//! 运行（仓库根目录）：
//! `cargo run --release -p proxyone-core --example udp_upstream_probe -- 127.0.0.1:7890
//! time.cloudflare.com:123`
use std::time::Duration;

use proxyone_core::config::{Config, UpstreamConfig};
use proxyone_core::engine::EngineHandle;
use proxyone_types::config::UpstreamKind;
use socks5_impl::Address;
use socks5_impl::client::SocksDatagram;
use tokio::io::BufStream;
use tokio::net::{TcpStream, UdpSocket};

const LISTEN: &str = "127.0.0.1:18082";

fn main() {
    let mut args = std::env::args().skip(1);
    let upstream = args.next().unwrap_or_else(|| "127.0.0.1:7890".into());
    let target = args
        .next()
        .unwrap_or_else(|| "time.cloudflare.com:123".into());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let cfg = {
        let mut c = Config::default();
        c.general.listen = LISTEN.into();
        c.upstreams = vec![UpstreamConfig {
            name: "probe-upstream".into(),
            addr: upstream.clone(),
            kind: UpstreamKind::Auto,
            priority: 1,
            username: None,
            password: None,
            enabled: true,
        }];
        c.health.timeout_secs = 3;
        c
    };
    let mut engine = EngineHandle::new(&cfg);
    engine.start(cfg.clone());

    let ok = rt.block_on(async {
        // 等引擎进入 Running
        for _ in 0..50 {
            if engine.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!("[1] 引擎已启动（{LISTEN}，TUN 关），上游 {upstream}，目标 {target}");

        let stream = match TcpStream::connect(LISTEN).await {
            Ok(s) => s,
            Err(e) => {
                println!("[!] 连接引擎失败: {e}");
                return false;
            }
        };
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dg = match SocksDatagram::udp_associate(BufStream::new(stream), udp, None).await {
            Ok(d) => d,
            Err(e) => {
                println!("[!] UDP ASSOCIATE 失败: {e}");
                return false;
            }
        };
        println!("[2] UDP ASSOCIATE 成功，relay={}", dg.proxy_addr());

        // NTP 客户端查询包：LI=0 VN=3 Mode=3 (0x1B)，其余 47 字节为 0
        let mut req = vec![0u8; 48];
        req[0] = 0x1B;
        let (host, port) = target.rsplit_once(':').unwrap();
        let port: u16 = port.parse().expect("端口");
        let addr = Address::from((host, port));
        dg.send_to(&req, addr.clone()).await.unwrap();
        let mut buf = Vec::new();
        let got = dg.recv_from(Duration::from_secs(6), &mut buf).await;
        let received = match got {
            Ok((n, from)) => {
                println!(
                    "[3] 收到 UDP 应答 {n} 字节（from {from}），首字节 0x{:02x}",
                    buf[0]
                );
                n > 0
            }
            Err(e) => {
                println!("[3] 6 秒内无 UDP 应答：{e}");
                false
            }
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        let snap = engine.snapshot();
        for u in &snap.upstreams {
            println!(
                "[4] 上游 [{}] status={:?} detected={:?} conns={} bytes_up={} bytes_down={}",
                u.name, u.status, u.detected, u.conns, u.bytes_up, u.bytes_down
            );
        }
        for l in snap.logs.iter().rev().take(25).rev() {
            if l.msg.contains("UDP") || l.msg.contains("上游") {
                println!("    {}", l.line());
            }
        }
        // 保留一点时间给读取
        let _ = &dg;
        received
    });

    engine.stop();
    std::thread::sleep(Duration::from_millis(300));
    println!(
        "\nUDP UPSTREAM PROBE: {}",
        if ok {
            "PASSED（真实上游 UDP 往返成功）"
        } else {
            "未收到应答（见上方日志）"
        }
    );
    std::process::exit(if ok { 0 } else { 2 });
}
