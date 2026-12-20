//! tun-spike：TUN 集成可行性验证工具（仅 spike 用，后续演化为平台模块或删除）。
//!
//! 子命令：
//! - `proxy`：运行 tun2proxy 数据面（setup=false，纯数据面），SIGINT/SIGTERM 优雅取消，
//!   与计划中的引擎嵌入方式完全一致（tokio::spawn(general_run_async) + CancellationToken）。
//! - `sh <cmd...>`：以本进程权限执行外部命令。配合 filecap cap_net_admin 使用后，
//!   `ip`/`nft`/`wg` 等子进程继承能力，实现全程免 sudo 运行。
//! - `dnstest <domain>`：对同一域名分别用「未打标」与「SO_MARK 打标」socket 做 DNS A 查询，
//!   验证 virtual DNS 劫持（未打标应返回 fake-IP 198.18.x.x）与打标旁路（打标应返回真实 IP）。
//! - `marktest <host> <port>`：SO_MARK 打标 TCP 连接测试（fwmark rule → main 表 → 旁路 TUN）。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[cfg(target_os = "linux")]
mod imp {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::process::exit;
    use std::str::FromStr;

    const MARK: libc::c_uint = 666;

    // ---------- log 门面桥接（~20 行，桥到 stderr） ----------
    struct BridgeLogger;
    impl log::Log for BridgeLogger {
        fn enabled(&self, meta: &log::Metadata) -> bool {
            meta.level() <= log::Level::Info
        }
        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                eprintln!(
                    "[{:>3}.{:03}] {:<5} {}",
                    now.as_secs() % 1000,
                    now.subsec_millis(),
                    record.level(),
                    record.args()
                );
            }
        }
        fn flush(&self) {}
    }

    fn init_logger() {
        let _ = log::set_boxed_logger(Box::new(BridgeLogger));
        log::set_max_level(log::LevelFilter::Info);
    }

    fn usage() -> ! {
        eprintln!(
            "用法:\n  tun-spike proxy --proxy URL [--tun NAME] [--mtu N] [--ipv6] [--bypass CIDR]...\n  tun-spike routes up|down [GW] [DEV] [TUN] [wg_ep ...]\n  tun-spike dnstest <domain> [server]\n  tun-spike marktest <host> <port>"
        );
        exit(2);
    }

    fn flag(args: &[String], name: &str) -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    }

    fn has_flag(args: &[String], name: &str) -> bool {
        args.iter().any(|a| a == name)
    }

    // ---------- proxy 模式 ----------
    async fn run_proxy(rest: Vec<String>) {
        let proxy_url = flag(&rest, "--proxy").unwrap_or_else(|| "socks5://127.0.0.1:18888".into());
        let tun_name = flag(&rest, "--tun").unwrap_or_else(|| "proxyone-spike".into());
        let mtu: u16 = flag(&rest, "--mtu")
            .and_then(|s| s.parse().ok())
            .unwrap_or(tun2proxy::DEFAULT_MTU);
        let ipv6 = has_flag(&rest, "--ipv6");
        let bypass: Vec<String> = {
            let mut out = Vec::new();
            let mut it = rest.into_iter().peekable();
            while let Some(a) = it.next() {
                if a == "--bypass" {
                    if let Some(v) = it.next() {
                        out.push(v);
                    }
                }
            }
            out
        };

        init_logger();

        let mut args = tun2proxy::Args::default();
        args.proxy = tun2proxy::ProxyParameters::try_from(proxy_url.as_str())
            .unwrap_or_else(|e| {
                eprintln!("proxy URL 解析失败: {e:?}");
                exit(2);
            });
        args.dns = tun2proxy::ArgDns::Virtual;
        args.dns_addr = "8.8.8.8".parse().unwrap();
        args.tun = Some(tun_name.clone());
        args.setup = false;
        args.ipv6_enabled = ipv6;
        args.mtu = mtu;
        args.verbosity = log::LevelFilter::Info;
        for b in &bypass {
            let cidr = tproxy_config::IpCidr::from_str(b).unwrap_or_else(|e| {
                eprintln!("bypass CIDR 解析失败 {b}: {e:?}");
                exit(2);
            });
            args.bypass.push(cidr);
        }

        let token = tun2proxy::CancellationToken::new();
        let handle = tokio::spawn(tun2proxy::general_run_async(args, mtu, false, token.clone()));
        eprintln!("tun2proxy 已启动: tun={tun_name} proxy={proxy_url} ipv6={ipv6}");

        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("sigint handler");
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("sigterm handler");

        tokio::select! {
            _ = sigint.recv() => eprintln!("收到 SIGINT，开始优雅停止…"),
            _ = sigterm.recv() => eprintln!("收到 SIGTERM，开始优雅停止…"),
        }
        token.cancel();
        match handle.await {
            Ok(Ok(sessions)) => eprintln!("tun2proxy 干净退出，共 {sessions} 个会话"),
            Ok(Err(e)) => {
                eprintln!("tun2proxy 错误退出: {e}");
                exit(1);
            }
            Err(e) => {
                eprintln!("任务 Join 失败: {e}");
                exit(1);
            }
        }
    }

    fn proxy_mode(rest: Vec<String>) {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(run_proxy(rest));
    }

    // ---------- sh 模式（能力透传） ----------
    // ---------- routes 模式：进程内 rtnetlink 路由管理（P1 平台模块原型） ----------
    const RULE_MARK: u32 = 666;
    const RULE_PRIO: u32 = 5000;
    const FWMARK_TABLE: u32 = 100;

    async fn find_link(handle: &rtnetlink::Handle, name: &str) -> Result<u32, String> {
        use futures::TryStreamExt;
        let mut links = handle.link().get().match_name(name.to_string()).execute();
        match links.try_next().await {
            Ok(Some(l)) => Ok(l.header.index),
            Ok(None) => Err(format!("链路 {name} 不存在")),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn netlink_routes(
        up: bool,
        gw: std::net::Ipv4Addr,
        dev: String,
        tun: String,
        wg_eps: Vec<(std::net::Ipv4Addr, u8)>,
    ) -> Result<(), String> {
        use rtnetlink::packet_route::rule::{RuleAttribute, RuleMessage};
        use rtnetlink::packet_route::AddressFamily;
        use rtnetlink::LinkUnspec;
        let (conn, handle, _) = rtnetlink::new_connection().map_err(|e| e.to_string())?;
        tokio::spawn(conn);
        use std::net::Ipv4Addr;

        let dev_idx = find_link(&handle, &dev).await?;
        let tun_idx = find_link(&handle, &tun).await;

        if up {
            // 1. TUN 设备 up
            let idx = tun_idx?;
            let link_msg = LinkUnspec::new_with_index(idx).up().build();
            handle
                .link()
                .set(link_msg)
                .execute()
                .await
                .map_err(|e| e.to_string())?;
            // 2. 拆分默认路由 0.0.0.0/1 + 128.0.0.0/1（main 表，绑定 tun 设备 → 设备删即失效）
            for (dst, plen) in [(Ipv4Addr::UNSPECIFIED, 1u8), (Ipv4Addr::new(128, 0, 0, 0), 1u8)] {
                let msg = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
                    .destination_prefix(dst, plen)
                    .output_interface(idx)
                    .build();
                handle.route().add(msg).execute().await.map_err(|e| e.to_string())?;
            }
            // 3. fwmark 规则 → 表 100（mihomo 等被 nft 打标的流量旁路 TUN）
            let rule = handle
                .rule()
                .add()
                .v4()
                .fw_mark(RULE_MARK)
                .priority(RULE_PRIO)
                .table_id(FWMARK_TABLE);
            rule.execute().await.map_err(|e| e.to_string())?;
            // 4. 表 100：克隆原默认路由
            let tbl = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
                .destination_prefix(Ipv4Addr::UNSPECIFIED, 0)
                .gateway(gw)
                .output_interface(dev_idx)
                .table_id(FWMARK_TABLE)
                .build();
            handle.route().add(tbl).execute().await.map_err(|e| e.to_string())?;
            // 5. wg endpoint host 路由旁路（main 表，走原网关）
            for (ip, plen) in &wg_eps {
                let msg = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
                    .destination_prefix(*ip, *plen)
                    .gateway(gw)
                    .output_interface(dev_idx)
                    .build();
                handle.route().add(msg).execute().await.map_err(|e| e.to_string())?;
            }
            println!("routes up 完成");
        } else {
            // down：逆序还原。设备绑定路由（/1）若设备仍在需显式删，否则内核已自动移除。
            for (ip, plen) in &wg_eps {
                let msg = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
                    .destination_prefix(*ip, *plen)
                    .gateway(gw)
                    .output_interface(dev_idx)
                    .build();
                let _ = handle.route().del(msg).execute().await;
            }
            let tbl = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
                .destination_prefix(Ipv4Addr::UNSPECIFIED, 0)
                .gateway(gw)
                .output_interface(dev_idx)
                .table_id(FWMARK_TABLE)
                .build();
            let _ = handle.route().del(tbl).execute().await;
            let mut rule_msg = RuleMessage::default();
            rule_msg.header.family = AddressFamily::Inet;
            rule_msg
                .attributes
                .push(RuleAttribute::FwMark(RULE_MARK));
            rule_msg.attributes.push(RuleAttribute::Priority(RULE_PRIO));
            rule_msg.attributes.push(RuleAttribute::Table(FWMARK_TABLE));
            let _ = handle.rule().del(rule_msg).execute().await;
            if let Ok(idx) = tun_idx {
                for (dst, plen) in [(Ipv4Addr::UNSPECIFIED, 1u8), (Ipv4Addr::new(128, 0, 0, 0), 1u8)] {
                    let msg = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
                        .destination_prefix(dst, plen)
                        .output_interface(idx)
                        .build();
                    let _ = handle.route().del(msg).execute().await;
                }
            }
            println!("routes down 完成（残留应由内核随设备删除自动清理）");
        }
        Ok(())
    }

    fn routes_mode(rest: &[String]) {
        let cmd = rest.first().map(String::as_str).unwrap_or_else(|| usage());
        let gw: std::net::Ipv4Addr = rest.get(1).map(|s| s.parse().unwrap()).unwrap_or(std::net::Ipv4Addr::new(192, 168, 10, 1));
        let dev = rest.get(2).cloned().unwrap_or_else(|| "enp3s0".into());
        let tun = rest.get(3).cloned().unwrap_or_else(|| "proxyone-spike".into());
        let wg_eps: Vec<(std::net::Ipv4Addr, u8)> = rest[4..]
            .iter()
            .filter_map(|s| {
                let (ip, plen) = s.split_once('/')?;
                Some((ip.parse().ok()?, plen.parse().ok()?))
            })
            .collect();
        let up = match cmd {
            "up" => true,
            "down" => false,
            _ => usage(),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        if let Err(e) = rt.block_on(netlink_routes(up, gw, dev, tun, wg_eps)) {
            eprintln!("routes {cmd} 失败: {e}");
            exit(1);
        }
    }

    // ---------- SO_MARK 原语 ----------
    fn marked_socket(mark: Option<libc::c_uint>) -> libc::c_int {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0, "socket() 失败");
        if let Some(m) = mark {
            let rc = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_MARK,
                    &m as *const _ as *const libc::c_void,
                    std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
                )
            };
            assert!(rc == 0, "setsockopt(SO_MARK) 失败（需要 CAP_NET_ADMIN）");
        }
        fd
    }

    fn sockaddr_in(addr: Ipv4Addr, port: u16) -> libc::sockaddr_in {
        libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: port.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(addr.octets()),
            },
            sin_zero: [0; 8],
        }
    }

    // ---------- marktest：打标 TCP 连通性 ----------
    fn marktest(rest: &[String]) {
        let host: Ipv4Addr = rest.first().unwrap_or_else(|| usage()).parse().unwrap_or_else(|e| {
            eprintln!("host 解析失败: {e}");
            exit(2);
        });
        let port: u16 = rest.get(1).unwrap_or_else(|| usage()).parse().unwrap_or_else(|e| {
            eprintln!("port 解析失败: {e}");
            exit(2);
        });
        let fd = marked_socket(Some(MARK));
        let sa = sockaddr_in(host, port);
        let rc = unsafe {
            libc::connect(
                fd,
                &sa as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        let ok = rc == 0;
        unsafe { libc::close(fd) };
        println!("marktest {host}:{port} mark={MARK} → {}", if ok { "OK（旁路 TUN）" } else { "FAIL" });
        exit(if ok { 0 } else { 1 });
    }

    // ---------- dnstest：未打标 vs 打标 DNS A 查询 ----------
    fn dns_query_a(domain: &str, server: Ipv4Addr, mark: Option<libc::c_uint>) -> Result<Ipv4Addr, String> {
        use std::net::UdpSocket;
        let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        assert!(socket >= 0);
        if let Some(m) = mark {
            let rc = unsafe {
                libc::setsockopt(
                    socket,
                    libc::SOL_SOCKET,
                    libc::SO_MARK,
                    &m as *const _ as *const libc::c_void,
                    std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
                )
            };
            assert!(rc == 0, "setsockopt(SO_MARK) 失败（需要 CAP_NET_ADMIN）");
        }
        // 转 std UdpSocket（接管 fd）
        use std::os::fd::FromRawFd;
        let udp = unsafe { UdpSocket::from_raw_fd(socket) };
        udp.set_read_timeout(Some(std::time::Duration::from_secs(4)))
            .map_err(|e| e.to_string())?;

        // 构造 A 查询
        let mut q: Vec<u8> = Vec::new();
        q.extend_from_slice(&[0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // id + RD + qdcount=1
        for label in domain.split('.') {
            if label.is_empty() {
                continue;
            }
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&[0, 1, 0, 1]); // type=A class=IN
        let dst = SocketAddr::from((server, 53));
        udp.send_to(&q, dst).map_err(|e| e.to_string())?;

        let mut buf = [0u8; 512];
        let (n, _) = udp.recv_from(&mut buf).map_err(|e| e.to_string())?;
        let b = &buf[..n];
        if b.len() < 12 {
            return Err("响应过短".into());
        }
        let ancount = u16::from_be_bytes([b[6], b[7]]) as usize;
        let mut i = 12;
        // 跳过 question
        let skip_name = |b: &[u8], mut i: usize| -> usize {
            loop {
                if i >= b.len() {
                    return i;
                }
                let l = b[i];
                if l & 0xC0 == 0xC0 {
                    return i + 2;
                }
                if l == 0 {
                    return i + 1;
                }
                i += 1 + l as usize;
            }
        };
        i = skip_name(b, i);
        i += 4;
        for _ in 0..ancount {
            i = skip_name(b, i);
            if i + 10 > b.len() {
                break;
            }
            let rtype = u16::from_be_bytes([b[i], b[i + 1]]);
            let rdlen = u16::from_be_bytes([b[i + 8], b[i + 9]]) as usize;
            let rd = i + 10;
            if rtype == 1 && rdlen == 4 && rd + 4 <= b.len() {
                return Ok(Ipv4Addr::new(b[rd], b[rd + 1], b[rd + 2], b[rd + 3]));
            }
            i = rd + rdlen;
        }
        Err("无 A 记录".into())
    }

    fn dnstest(rest: &[String]) {
        let domain = rest.first().unwrap_or_else(|| usage()).clone();
        let server: Ipv4Addr = rest
            .get(1)
            .map(|s| s.parse().unwrap())
            .unwrap_or(Ipv4Addr::new(223, 5, 5, 5));
        let unmarked = dns_query_a(&domain, server, None);
        let marked = dns_query_a(&domain, server, Some(MARK));
        println!("dnstest {domain} @{server}");
        println!("  未打标（应被 TUN/virtual DNS 劫持 → fake-IP）: {unmarked:?}");
        println!("  打标 mark={MARK}（应旁路 TUN → 真实 IP）: {marked:?}");
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some("proxy") => proxy_mode(args[1..].to_vec()),
            Some("routes") => routes_mode(&args[1..]),
            Some("dnstest") => dnstest(&args[1..]),
            Some("marktest") => marktest(&args[1..]),
            _ => usage(),
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    imp::main();
    #[cfg(not(target_os = "linux"))]
    eprintln!("tun-spike 仅支持 Linux");
}
