//! Windows TUN 全链路 e2e（S4，需管理员运行；自包含，不依赖真实上游/外网）。
//!
//! 链路：本进程发起对 fake-IP 的连接（未绑定接口）→ 被 TUN 抓走 → 引擎选路到
//! 本地 SOCKS5 前向器（回环上游，忽略目标、固定转发到本地 HTTP 目标）→ 断言
//! 拿到目标内容。覆盖：数据面入站、fake-IP、选路转发、回环上游链路；结束后
//! 引擎停止、适配器销毁（fail-open）。
//!
//! 运行（管理员终端，仓库根目录）：
//! `cargo run --release -p proxyone-core --example tun_e2e`

#[cfg(target_os = "windows")]
mod win {
    use proxyone_core::config::{Config, UpstreamConfig};
    use proxyone_core::engine::EngineHandle;
    use proxyone_core::platform::tun_routes;
    use proxyone_types::config::UpstreamKind;

    /// 本地 HTTP 目标（链路终点）返回的标记体。
    const TARGET_BODY: &str = "PROXYONE-TUN-E2E-OK";
    const TARGET_ADDR: &str = "127.0.0.1:19999";
    const FORWARDER_ADDR: &str = "127.0.0.1:17777";
    const ENGINE_LISTEN: &str = "127.0.0.1:18080";
    /// 引擎选路测试用的域名（经 fake-IP 进入 TUN；域名本身不参与最终转发）。
    const PROBE_HOST: &str = "e2e.proxyone.test";

    pub fn main() {
        let r = e2e();
        if let Err(e) = r {
            eprintln!("\nE2E FAILED: {e}");
            std::process::exit(1);
        }
        println!("\nE2E PASSED: Windows TUN 全链路验证通过");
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

        // 1) 本地 HTTP 目标：任何请求都回 200 + 标记体
        std::thread::spawn(|| {
            let l = std::net::TcpListener::bind(TARGET_ADDR).expect("bind target");
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                use std::io::Read as _;
                let mut scratch = [0u8; 1024];
                let _ = s.read(&mut scratch);
                let body = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TARGET_BODY}",
                    TARGET_BODY.len()
                );
                let _ = std::io::Write::write_all(&mut s, body.as_bytes());
            }
        });
        println!("[1] 本地 HTTP 目标 {TARGET_ADDR}：OK");

        // 2) 本地 SOCKS5 前向器：CONNECT 握手 + 固定转发到目标（忽略请求的地址）
        std::thread::spawn(|| {
            rt_fwd().block_on(async {
                let l = tokio::net::TcpListener::bind(FORWARDER_ADDR)
                    .await
                    .expect("bind fwd");
                loop {
                    let Ok((s, _)) = l.accept().await else {
                        continue;
                    };
                    tokio::spawn(handle_socks5(s));
                }
            });
        });
        println!("[2] 本地 SOCKS5 前向器 {FORWARDER_ADDR}：OK");

        // 3) 引擎配置：TUN 开、上游 = 本地前向器
        let mut cfg = Config::default();
        cfg.general.listen = ENGINE_LISTEN.into();
        cfg.upstreams = vec![UpstreamConfig {
            name: "local-forwarder".into(),
            addr: FORWARDER_ADDR.into(),
            kind: UpstreamKind::Socks5,
            priority: 1,
            username: None,
            password: None,
            enabled: true,
        }];
        cfg.tun.enabled = true;
        let mut start_cfg = cfg.clone();
        start_cfg.routes = Vec::new();

        let mut engine = EngineHandle::new(&cfg);
        engine.start(start_cfg);
        println!("[3] 引擎已启动（{ENGINE_LISTEN}，TUN 开）");

        // 4) 等 DNS 接管生效：不绑定的解析应返回 fake-IP（198.18.0.0/15）
        let pool: cidr::Ipv4Cidr = cfg.tun.fake_ip_pool.parse().expect("pool");
        let mut fake_ip = None;
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(500));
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

        // 5) 全链路：连 fake-IP:80（不绑定接口）→ TUN → 引擎 → 前向器 → 目标
        let body: Result<String, String> = rt.block_on(async {
            let mut s = tokio::net::TcpStream::connect((fake_ip, 80))
                .await
                .map_err(|e| format!("经 TUN 连接 {fake_ip}:80 失败: {e}"))?;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            s.write_all(
                format!("GET / HTTP/1.1\r\nHost: {PROBE_HOST}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .map_err(|e| format!("发送失败: {e}"))?;
            let mut buf = Vec::new();
            s.read_to_end(&mut buf)
                .await
                .map_err(|e| format!("读取失败: {e}"))?;
            Ok(String::from_utf8_lossy(&buf).to_string())
        });
        let body = body?;
        if !body.contains("200 OK") || !body.contains(TARGET_BODY) {
            return Err(format!("全链路响应异常：{:.200}", body).into());
        }
        println!("[5] 全链路流量：fake-IP → TUN → 引擎 → 前向器 → 目标，响应 200 + 标记体 ✅");

        // 6) 停引擎 + fail-open 校验
        engine.stop();
        std::thread::sleep(std::time::Duration::from_secs(2));
        if tun_routes::dev_ifindex(&cfg.tun.tun_name).is_ok() {
            return Err("引擎停止后适配器残留".into());
        }
        println!("[6] 引擎停止，适配器已销毁（fail-open）");
        Ok(())
    }

    fn rt_fwd() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("forwarder runtime")
    }

    /// 本地 SOCKS5 前向器：只做 CONNECT 握手（无认证），固定转发到本地目标。
    async fn handle_socks5(mut s: tokio::net::TcpStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0u8; 2];
        if s.read_exact(&mut buf).await.is_err() {
            return;
        }
        let n = buf[1] as usize;
        let mut methods = vec![0u8; n];
        if s.read_exact(&mut methods).await.is_err() {
            return;
        }
        if s.write_all(&[5, 0]).await.is_err() {
            return;
        }
        // CONNECT 请求头（VER CMD RSV ATYP ADDR PORT）——地址内容不关心，读掉即可
        let mut head = [0u8; 4];
        if s.read_exact(&mut head).await.is_err() || head[1] != 1 {
            let _ = s.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return;
        }
        let skip = match head[3] {
            1 => 4,
            3 => {
                let mut l = [0u8; 1];
                if s.read_exact(&mut l).await.is_err() {
                    return;
                }
                l[0] as usize
            }
            4 => 16,
            _ => return,
        } + 2;
        let mut rest = vec![0u8; skip];
        if s.read_exact(&mut rest).await.is_err() {
            return;
        }
        let Ok(mut up) = tokio::net::TcpStream::connect(TARGET_ADDR).await else {
            let _ = s.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return;
        };
        if s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.is_err() {
            return;
        }
        let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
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
