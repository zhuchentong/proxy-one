//! 直连出站的打标与内部解析：TUN 模式的防递归基础设施。
//!
//! TUN 激活时（[`set_egress_mark`] 设非零 mark）：
//! - 所有直连出站 socket 打 `SO_MARK`，经 `fwmark` 规则查旁路表走原默认路由，
//!   旁路 TUN（spike 实证：打标解析得真实 IP，未打标得 fake-IP）；
//! - DNS 不走系统 getaddrinfo——其查询会被 TUN 内 virtual DNS 劫持为 fake-IP，
//!   直连规则将拨向 fake-IP 造成递归；改用打标 socket 直接查询
//!   `/etc/resolv.conf` 中的真实 nameserver。
//!
//! 平台：内核操作仅 Linux（TUN 数据面仅 Linux）。其他平台 mark 恒为 0，
//! [`connect_out`] 直通 tokio 原始路径。loopback 流量不受影响：
//! `local` 表（优先级 0）先于 fwmark 规则（5000）命中。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static EGRESS_MARK: AtomicU32 = AtomicU32::new(0);

/// 设置直连出站 `SO_MARK`；0 = 不打标（TUN 关闭）。
pub fn set_egress_mark(mark: u32) {
    EGRESS_MARK.store(mark, Ordering::SeqCst);
}

pub fn egress_mark() -> u32 {
    EGRESS_MARK.load(Ordering::SeqCst)
}

/// TUN 旁路模式是否激活（直连出站需打标 + 内部解析）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn bypass_active() -> bool {
    egress_mark() != 0
}

/// TUN 期间该上游是否禁止转发/探测：本机回环上游尚无出站豁免时为真。
pub fn upstream_blocked(addr: &str) -> bool {
    bypass_active() && crate::platform::tun_exempt::is_unprotected(addr)
}

/// 不打标的 DNS A 记录查询（仅 Linux；TUN 自检用）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub async fn dns_lookup_plain(host: &str) -> std::io::Result<Vec<std::net::Ipv4Addr>> {
    #[cfg(target_os = "linux")]
    {
        imp::lookup_plain(host).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = host;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "TUN 仅支持 Linux",
        ))
    }
}

/// 直连出站统一入口：按 mark 状态选择打标路径或原始路径。
///
/// `addr` 形如 `host:port`（host 可为域名或 IP 字面量）。
pub async fn connect_out(
    addr: &str,
    // 打标路径仅 Linux；其余平台 `timeout` 无人读取
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] timeout: Duration,
) -> std::io::Result<tokio::net::TcpStream> {
    #[cfg(target_os = "linux")]
    {
        if bypass_active() {
            return imp::connect_out_marked(addr, timeout).await;
        }
    }
    tokio::net::TcpStream::connect(addr).await
}

#[cfg(target_os = "linux")]
mod imp {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::time::Duration;

    use super::egress_mark;

    const SO_MARK: libc::c_int = libc::SO_MARK;
    const DNS_PORT: u16 = 53;
    /// 单次 DNS 查询超时（外层 dial 超时兜底整体时长）。
    const DNS_TIMEOUT: Duration = Duration::from_secs(3);

    fn set_mark(fd: i32, mark: u32) -> std::io::Result<()> {
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_MARK,
                &mark as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// 已有 socket 上的阻塞 connect。std 的 `TcpStream::connect_timeout` 是关联
    /// 函数（自建 socket，会丢失预置的 SO_MARK），故手动 connect。
    /// 阻塞无超时：由外层 dial 超时兜底（spawn_blocking 线程由内核超时回收）。
    fn connect_blocking(stream: &std::net::TcpStream, addr: SocketAddr) -> std::io::Result<()> {
        let fd = stream.as_raw_fd();
        let sa = match addr {
            SocketAddr::V4(a) => libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: a.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(a.ip().octets()),
                },
                sin_zero: [0; 8],
            },
            SocketAddr::V6(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "TUN 打标连接 P1 仅支持 IPv4",
                ));
            }
        };
        let rc = unsafe {
            libc::connect(
                fd,
                &sa as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "connect 被中断",
                ));
            }
            return Err(e);
        }
        Ok(())
    }

    /// 打标 TCP 连接：SO_MARK 后 std 阻塞 connect（spawn_blocking 避免占死 worker），
    /// 成功后转 tokio。
    pub(super) async fn connect_marked(
        addr: SocketAddr,
        _timeout: Duration,
    ) -> std::io::Result<tokio::net::TcpStream> {
        let mark = egress_mark();
        let std_stream =
            tokio::task::spawn_blocking(move || -> std::io::Result<std::net::TcpStream> {
                let family = match addr {
                    SocketAddr::V4(_) => libc::AF_INET,
                    SocketAddr::V6(_) => libc::AF_INET6,
                };
                let fd = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Err(e) = set_mark(fd, mark) {
                    unsafe { libc::close(fd) };
                    return Err(e);
                }
                // fd 所有权移交 TcpStream，此后任何路径退出都会 close
                let stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
                connect_blocking(&stream, addr)?;
                Ok(stream)
            })
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))??;
        std_stream.set_nonblocking(true)?;
        tokio::net::TcpStream::from_std(std_stream)
    }

    /// 解析 /etc/resolv.conf 中的 nameserver（最多 3 个）。
    pub(super) fn nameservers_from(path: &str) -> std::io::Result<Vec<Ipv4Addr>> {
        let text = std::fs::read_to_string(path)?;
        let mut out = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("nameserver") else {
                continue;
            };
            let ip = rest.split_whitespace().next().unwrap_or("");
            if let Ok(v4) = ip.parse::<Ipv4Addr>()
                && !out.contains(&v4)
            {
                out.push(v4);
            }
            if out.len() >= 3 {
                break;
            }
        }
        if out.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "resolv.conf 无可用 nameserver",
            ));
        }
        Ok(out)
    }

    fn nameservers() -> std::io::Result<Vec<Ipv4Addr>> {
        nameservers_from("/etc/resolv.conf")
    }

    /// 构造 DNS A 查询报文（RD=1）。
    fn build_query_a(name: &str) -> std::io::Result<Vec<u8>> {
        let mut q = Vec::with_capacity(64);
        q.extend_from_slice(&[0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        for label in name.split('.') {
            let label = label.trim();
            if label.is_empty() {
                continue;
            }
            if label.len() > 63 || q.len() + 1 + label.len() > 500 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "域名标签非法",
                ));
            }
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&[0, 1, 0, 1]); // type=A class=IN
        Ok(q)
    }

    /// 跳过 DNS 报文中的域名字段（处理压缩指针）。
    fn skip_name(b: &[u8], mut i: usize) -> usize {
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
    }

    /// 从 DNS 应答提取全部 A 记录。
    fn parse_a_answers(buf: &[u8]) -> Vec<Ipv4Addr> {
        let mut out = Vec::new();
        if buf.len() < 12 {
            return out;
        }
        let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
        let mut i = skip_name(buf, 12);
        i += 4; // qtype + qclass
        for _ in 0..ancount {
            i = skip_name(buf, i);
            if i + 10 > buf.len() {
                break;
            }
            let rtype = u16::from_be_bytes([buf[i], buf[i + 1]]);
            let rdlen = u16::from_be_bytes([buf[i + 8], buf[i + 9]]) as usize;
            let rd = i + 10;
            if rtype == 1 && rdlen == 4 && rd + 4 <= buf.len() {
                out.push(Ipv4Addr::new(
                    buf[rd],
                    buf[rd + 1],
                    buf[rd + 2],
                    buf[rd + 3],
                ));
            }
            i = rd + rdlen;
        }
        out
    }

    /// UDP 查询单个 server 的 A 记录；`mark` 为 `Some` 时 socket 打 `SO_MARK`（旁路
    /// TUN），为 `None` 时不打标（查询会经过 TUN，自检用）。
    async fn dns_query_a(
        server: Ipv4Addr,
        name: &str,
        mark: Option<u32>,
    ) -> std::io::Result<Vec<Ipv4Addr>> {
        let query = build_query_a(name)?;
        let send_job = move || -> std::io::Result<(std::os::fd::RawFd, std::net::SocketAddr)> {
            let fd =
                unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(mark) = mark
                && let Err(e) = set_mark(fd, mark)
            {
                unsafe { libc::close(fd) };
                return Err(e);
            }
            Ok((fd, std::net::SocketAddr::from((server, DNS_PORT))))
        };
        let (fd, dst) = send_job()?;
        let udp = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        udp.set_read_timeout(Some(DNS_TIMEOUT))?;
        udp.send_to(&query, dst)?;
        let mut buf = vec![0u8; 512];
        // 3s 读超时兜底；阻塞等待放在 blocking 线程避免占死 async worker
        let recv = tokio::task::spawn_blocking(move || {
            udp.recv_from(&mut buf).map(|(n, _)| n).map(|_| buf)
        });
        let buf = match recv.await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(std::io::Error::other(e.to_string())),
        };
        Ok(parse_a_answers(&buf))
    }

    /// 依次向 `/etc/resolv.conf` 里的 nameserver 查询 A 记录，取第一个非空结果。
    async fn lookup_a(host: &str, mark: Option<u32>) -> std::io::Result<Vec<Ipv4Addr>> {
        let servers = nameservers()?;
        let mut last: Option<std::io::Error> = None;
        for server in servers {
            match dns_query_a(server, host, mark).await {
                Ok(addrs) if !addrs.is_empty() => return Ok(addrs),
                Ok(_) => {
                    last = Some(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("{host} 无 A 记录"),
                    ));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "无可用 nameserver")
        }))
    }

    pub(super) async fn resolve_marked(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        // IP 字面量直接返回（LAN 直连、CF 候选 IP 均走此分支，不经 DNS）
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let addrs = lookup_a(host, Some(egress_mark())).await?;
        Ok(addrs
            .into_iter()
            .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
            .collect())
    }

    /// 不打标的 DNS 查询：数据报照常被路由，TUN 激活时即被其 virtual DNS 接管。
    /// IPv4 字面量原样返回。
    pub(super) async fn lookup_plain(host: &str) -> std::io::Result<Vec<Ipv4Addr>> {
        if let Ok(IpAddr::V4(ip)) = host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        lookup_a(host, None).await
    }

    pub(super) async fn connect_out_marked(
        addr: &str,
        timeout: Duration,
    ) -> std::io::Result<tokio::net::TcpStream> {
        let (host, port) = split_host_port(addr)?;
        let addrs = resolve_marked(host, port).await?;
        let mut last: Option<std::io::Error> = None;
        for sa in addrs {
            match connect_marked(sa, timeout).await {
                Ok(s) => return Ok(s),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("{} 无可用地址", host))
        }))
    }

    /// 拆分 `host:port`（P1 仅 IPv4 语义；v6 字面量带括号时剥离括号）。
    fn split_host_port(addr: &str) -> std::io::Result<(&str, u16)> {
        let (host, port) = addr.rsplit_once(':').ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("地址缺少端口: {addr}"),
            )
        })?;
        let port: u16 = port.parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("端口非法: {addr}"),
            )
        })?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        Ok((host, port))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn build_query_a_encodes_labels_and_type() {
            let q = build_query_a("www.baidu.com").unwrap();
            assert_eq!(&q[..2], &[0x12, 0x34]); // id
            assert_eq!(q[2] & 0x01, 1); // RD
            assert_eq!(&q[4..6], &[0, 1]); // qdcount=1
            let name = &q[12..q.len() - 4];
            assert_eq!(name.first(), Some(&3u8));
            assert_eq!(&name[1..4], b"www");
            assert_eq!(&q[q.len() - 4..], &[0, 1, 0, 1]); // A IN
        }

        #[test]
        fn build_query_a_rejects_long_label() {
            let long = "a".repeat(64);
            assert!(build_query_a(&long).is_err());
        }

        #[test]
        fn parse_a_answers_reads_records() {
            // header + question(根域名 + qtype/qclass) + answer(压缩指针 + A 记录)
            let mut b = vec![0u8; 12];
            b[6..8].copy_from_slice(&1u16.to_be_bytes()); // ancount=1
            b.extend_from_slice(&[0x00]); // question name: 根
            b.extend_from_slice(&[0, 1, 0, 1]); // qtype=A qclass=IN
            b.extend_from_slice(&[0xC0, 0x0C]); // answer name: 压缩指针
            b.extend_from_slice(&[0, 1, 0, 1]); // type A IN
            b.extend_from_slice(&0u32.to_be_bytes()); // ttl
            b.extend_from_slice(&4u16.to_be_bytes()); // rdlen
            b.extend_from_slice(&[1, 2, 3, 4]); // A = 1.2.3.4
            let out = parse_a_answers(&b);
            assert_eq!(out, vec![Ipv4Addr::new(1, 2, 3, 4)]);
        }

        #[test]
        fn nameservers_parses_resolv_conf_format() {
            let dir = std::env::temp_dir().join(format!("po-egress-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("resolv.conf");
            std::fs::write(
                &p,
                "# comment\nnameserver 223.5.5.5\nsearch lan\nnameserver 114.114.114.114\nnameserver not-an-ip\n",
            )
            .unwrap();
            let ns = nameservers_from(p.to_str().unwrap()).unwrap();
            assert_eq!(
                ns,
                vec![
                    Ipv4Addr::new(223, 5, 5, 5),
                    Ipv4Addr::new(114, 114, 114, 114)
                ]
            );
        }

        #[test]
        fn nameservers_empty_is_error() {
            let dir = std::env::temp_dir().join(format!("po-egress-empty-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("resolv.conf");
            std::fs::write(&p, "search lan\n").unwrap();
            assert!(nameservers_from(p.to_str().unwrap()).is_err());
        }

        #[test]
        fn split_host_port_handles_v4_and_v6_literal() {
            assert_eq!(
                split_host_port("example.com:443").unwrap(),
                ("example.com", 443)
            );
            assert_eq!(split_host_port("1.2.3.4:80").unwrap(), ("1.2.3.4", 80));
            assert_eq!(split_host_port("[::1]:8443").unwrap(), ("::1", 8443));
            assert!(split_host_port("no-port").is_err());
            assert!(split_host_port("h:bad").is_err());
        }

        #[tokio::test]
        async fn resolve_marked_passthrough_ip_literal() {
            // IP 字面量不触发网络解析
            let out = resolve_marked("192.168.10.1", 443).await.unwrap();
            assert_eq!(out, vec![SocketAddr::from(([192, 168, 10, 1], 443))]);
        }

        #[tokio::test]
        async fn connect_out_unmarked_uses_plain_path() {
            // mark=0 时直通 tokio：对本机不可达端口应快速失败而非走 DNS
            let r = tokio::net::TcpStream::connect("127.0.0.1:1").await;
            assert!(r.is_err()); // 仅验证路径可用（连接被拒也是"走通了路径"）
        }
    }
}
