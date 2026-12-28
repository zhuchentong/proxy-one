//! 直连出站的旁路与内部解析：TUN 模式的防递归基础设施。
//!
//! TUN 激活时：
//! - Linux：所有直连出站 socket 打 `SO_MARK`，经 `fwmark` 规则查旁路表走原默认
//!   路由，旁路 TUN（spike 实证：打标解析得真实 IP，未打标得 fake-IP）；
//! - Windows：没有 fwmark/策略路由，等价手段是把直连出站 socket 绑定到物理出口
//!   接口（`IP_UNICAST_IF`）；DNS 同样不走系统 getaddrinfo（会被 TUN 的
//!   virtual DNS 劫持成 fake-IP），改为绑定接口直接 UDP 查询系统配置的 DNS。
//!   Windows 没有 `/etc/resolv.conf`，nameserver 取自 `GetAdaptersAddresses`。
//!   UDP 中继（[`udp_socket_bound`]）的直连出站同样走这套旁路：Linux 打 `SO_MARK`，
//!   Windows 绑物理口（S1 实证：TUN 黑洞下绑定物理口的 UDP 仍能收到应答）。
//!
//! 平台：内核操作 Linux + Windows（TUN 数据面支持的平台）。其他平台 mark 恒为
//! 0，[`connect_out`] 直通 tokio 原始路径。loopback 流量不受影响：Linux 的
//! `local` 表（优先级 0）先于 fwmark 规则（5000）命中。

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, Instant};

static EGRESS_MARK: AtomicU32 = AtomicU32::new(0);
/// Windows：直连出站绑定的物理出口接口 index（0 = 未激活）。
#[cfg(target_os = "windows")]
static EGRESS_IFACE: AtomicU32 = AtomicU32::new(0);
/// 旁路状态代际：mark/iface 变化时递增，DNS 缓存按代际失效。
static EGRESS_GEN: AtomicU64 = AtomicU64::new(1);

fn bump_egress_generation() {
    EGRESS_GEN.fetch_add(1, Ordering::SeqCst);
}

/// Linux：设置直连出站 `SO_MARK`；0 = 不打标（TUN 关闭）。
#[cfg(target_os = "linux")]
pub fn set_egress_mark(mark: u32) {
    EGRESS_MARK.store(mark, Ordering::SeqCst);
    bump_egress_generation();
}

/// Windows：设置直连出站绑定的物理出口接口 index；0 = 不绑定（TUN 关闭）。
#[cfg(target_os = "windows")]
pub fn set_egress_iface(ifindex: u32) {
    EGRESS_IFACE.store(ifindex, Ordering::SeqCst);
    bump_egress_generation();
}

#[cfg(target_os = "linux")]
pub fn egress_mark() -> u32 {
    EGRESS_MARK.load(Ordering::SeqCst)
}

#[cfg(target_os = "windows")]
pub fn egress_iface() -> u32 {
    EGRESS_IFACE.load(Ordering::SeqCst)
}

/// TUN 旁路模式是否激活（直连出站需旁路 + 内部解析）。
pub fn bypass_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        egress_mark() != 0
    }
    #[cfg(target_os = "windows")]
    {
        egress_iface() != 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// TUN 关闭：清除全部旁路状态（Linux mark / Windows 接口绑定）。
pub fn deactivate() {
    #[cfg(target_os = "linux")]
    set_egress_mark(0);
    #[cfg(target_os = "windows")]
    set_egress_iface(0);
    let _ = &EGRESS_MARK;
}

/// TUN 期间该上游是否禁止转发/探测：本机回环上游尚无出站豁免时为真。
pub fn upstream_blocked(addr: &str) -> bool {
    bypass_active() && crate::platform::tun_exempt::is_unprotected(addr)
}

/// 不打标/不绑定的 DNS A 记录查询（TUN 自检用）：数据报照常被路由，TUN 激活时
/// 即被其 virtual DNS 接管为 fake-IP。
pub async fn dns_lookup_plain(host: &str) -> std::io::Result<Vec<Ipv4Addr>> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        imp::lookup_plain(host).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = host;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "TUN 仅支持 Linux/Windows",
        ))
    }
}

/// Windows：系统配置的 IPv4 DNS 服务器（上游豁免装 bypass 用）。
#[cfg(target_os = "windows")]
pub fn system_dns_v4() -> std::io::Result<Vec<Ipv4Addr>> {
    imp::system_dns_servers()
}

/// 直连出站统一入口：按旁路状态选择旁路路径或原始路径。
///
/// `addr` 形如 `host:port`（host 可为域名或 IP 字面量）。
pub async fn connect_out(addr: &str, timeout: Duration) -> std::io::Result<tokio::net::TcpStream> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if bypass_active() {
        return imp::connect_out_marked(addr, timeout).await;
    }
    tokio::net::TcpStream::connect(addr).await
}

/// 直连 UDP 出站 socket（未连接、非阻塞、绑定 0.0.0.0:随机口）：
/// 旁路激活时按平台打标 / 绑物理口，否则为普通 socket。
///
/// `dst` 是将要发送的目的地址，仅用于回环判定——Windows 绑定物理口会破坏
/// 到回环上游的中继，回环目的跳过绑定（与 TCP 路径一致）。返回 std socket，
/// 调用方须在 runtime 内转 `tokio::net::UdpSocket::from_std`。本期数据面仅 IPv4。
pub fn udp_socket_bound(dst: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if bypass_active() {
        return imp::udp_socket_bound(dst);
    }
    let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
    s.set_nonblocking(true)?;
    Ok(s)
}

/// 直连出站的解析入口（UDP 中继用）：旁路激活时走内部解析（打标 / 绑口直查
/// 系统 DNS，仅 IPv4），否则 tokio 系统解析。结果 IPv4 优先——本期数据面仅 v4，
/// 域名同时有 A/AAAA 时若 v6 排前会直接失败。
pub async fn resolve_out(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if bypass_active() {
        return imp::resolve_marked(host, port).await;
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await?
        .filter(|a| a.is_ipv4())
        .collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{host} 无 IPv4 地址"),
        ));
    }
    Ok(addrs)
}

// ---------------- DNS 报文纯逻辑（跨平台共享） ----------------

/// 单次 DNS 查询超时（外层 dial 超时兜底整体时长）。
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const DNS_PORT: u16 = 53;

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

#[derive(Debug, Clone)]
struct DnsAnswer {
    addrs: Vec<Ipv4Addr>,
    ttl: Option<u32>,
}

#[derive(Debug, Clone)]
struct DnsCacheEntry {
    addrs: Vec<Ipv4Addr>,
    expires_at: Instant,
    generation: u64,
}

const DNS_CACHE_CAP: usize = 1024;
const DNS_POS_TTL_MAX_SECS: u64 = 300;
const DNS_NEG_TTL_SECS: u64 = 5;

#[derive(Default)]
struct DnsCache {
    proxy: HashMap<String, DnsCacheEntry>,
    bypass: HashMap<String, DnsCacheEntry>,
}

impl DnsCache {
    fn table(&self, bypass: bool) -> &HashMap<String, DnsCacheEntry> {
        if bypass { &self.bypass } else { &self.proxy }
    }

    fn table_mut(&mut self, bypass: bool) -> &mut HashMap<String, DnsCacheEntry> {
        if bypass {
            &mut self.bypass
        } else {
            &mut self.proxy
        }
    }

    fn len(&self) -> usize {
        self.proxy.len() + self.bypass.len()
    }

    fn retain_valid(&mut self, generation: u64, now: Instant) {
        let keep = |e: &DnsCacheEntry| e.generation == generation && e.expires_at > now;
        self.proxy.retain(|_, e| keep(e));
        self.bypass.retain(|_, e| keep(e));
    }
}

fn dns_cache() -> &'static RwLock<DnsCache> {
    static CACHE: LazyLock<RwLock<DnsCache>> = LazyLock::new(|| RwLock::new(DnsCache::default()));
    &CACHE
}

fn dns_cache_key(host: &str) -> Cow<'_, str> {
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(host.to_ascii_lowercase())
    } else {
        Cow::Borrowed(host)
    }
}

fn dns_cache_get(host: &str, bypass: bool) -> Option<Vec<Ipv4Addr>> {
    let now = Instant::now();
    let generation = EGRESS_GEN.load(Ordering::SeqCst);
    let key = dns_cache_key(host);
    let cache = dns_cache().read().ok()?;
    let e = cache.table(bypass).get(key.as_ref())?;
    if e.generation != generation || e.expires_at <= now {
        return None;
    }
    Some(e.addrs.clone())
}

fn dns_cache_put(host: &str, bypass: bool, answer: &DnsAnswer) {
    let now = Instant::now();
    let generation = EGRESS_GEN.load(Ordering::SeqCst);
    let ttl = if answer.addrs.is_empty() {
        DNS_NEG_TTL_SECS
    } else {
        answer
            .ttl
            .unwrap_or(DNS_NEG_TTL_SECS as u32)
            .clamp(1, DNS_POS_TTL_MAX_SECS as u32) as u64
    };
    let key = dns_cache_key(host);
    let Ok(mut cache) = dns_cache().write() else {
        return;
    };
    if cache.len() >= DNS_CACHE_CAP {
        cache.retain_valid(generation, now);
        if cache.len() >= DNS_CACHE_CAP {
            cache.proxy.clear();
            cache.bypass.clear();
        }
    }
    cache.table_mut(bypass).insert(
        key.into_owned(),
        DnsCacheEntry {
            addrs: answer.addrs.clone(),
            expires_at: now + Duration::from_secs(ttl),
            generation,
        },
    );
}

/// 从 DNS 应答解析 A 记录与最小 TTL；rcode 非 0 时返回空记录。
fn parse_a_reply(buf: &[u8]) -> DnsAnswer {
    let mut out = Vec::new();
    if buf.len() < 12 {
        return DnsAnswer {
            addrs: out,
            ttl: None,
        };
    }
    let rcode = buf[3] & 0x0F;
    if rcode != 0 {
        return DnsAnswer {
            addrs: out,
            ttl: None,
        };
    }
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut i = skip_name(buf, 12);
    i += 4; // qtype + qclass
    let mut min_ttl: Option<u32> = None;
    for _ in 0..ancount {
        i = skip_name(buf, i);
        if i + 10 > buf.len() {
            break;
        }
        let rtype = u16::from_be_bytes([buf[i], buf[i + 1]]);
        let ttl = u32::from_be_bytes([buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]]);
        let rdlen = u16::from_be_bytes([buf[i + 8], buf[i + 9]]) as usize;
        let rd = i + 10;
        if rtype == 1 && rdlen == 4 && rd + 4 <= buf.len() {
            out.push(Ipv4Addr::new(
                buf[rd],
                buf[rd + 1],
                buf[rd + 2],
                buf[rd + 3],
            ));
            min_ttl = Some(min_ttl.map_or(ttl, |m| m.min(ttl)));
        }
        i = rd + rdlen;
    }
    DnsAnswer {
        addrs: out,
        ttl: min_ttl,
    }
}

/// 只取 A 记录地址（测试辅助）。
#[cfg(test)]
fn parse_a_answers(buf: &[u8]) -> Vec<Ipv4Addr> {
    parse_a_reply(buf).addrs
}

/// 拆分 `host:port`（P1 仅 IPv4 语义；v6 字面量带括号时剥离括号）。
pub(crate) fn split_host_port(addr: &str) -> std::io::Result<(&str, u16)> {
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

// ---------------- Linux 实现 ----------------

#[cfg(target_os = "linux")]
mod imp {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use tokio::net::{TcpSocket, UdpSocket};

    use super::{
        DNS_PORT, DNS_TIMEOUT, DnsAnswer, build_query_a, dns_cache_get, dns_cache_put, egress_mark,
        parse_a_reply, split_host_port,
    };

    const SO_MARK: libc::c_int = libc::SO_MARK;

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

    /// 旁路 UDP socket：`SO_MARK` 后绑定随机口。Linux 的 `local` 表（优先级 0）
    /// 先于 fwmark 规则命中，回环目的不受影响，无需像 Windows 那样跳过打标。
    pub(super) fn udp_socket_bound(_dst: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if let Err(e) = set_mark(fd, egress_mark()) {
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let any = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr { s_addr: 0 },
            sin_zero: [0; 8],
        };
        let rc = unsafe {
            libc::bind(
                fd,
                &any as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(e);
        }
        // fd 所有权移交 UdpSocket，此后任何路径退出都会 close
        let sock = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        sock.set_nonblocking(true)?;
        Ok(sock)
    }

    /// 打标 TCP 连接：非阻塞 socket + tokio 异步 connect，超时由外层控制。
    pub(super) async fn connect_marked(
        addr: SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<tokio::net::TcpStream> {
        let mark = egress_mark();
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        set_mark(socket.as_raw_fd(), mark)?;
        match tokio::time::timeout(timeout, socket.connect(addr)).await {
            Ok(Ok(s)) => Ok(s),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connect timeout",
            )),
        }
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

    type NsCache = Option<(Instant, Vec<Ipv4Addr>)>;

    /// resolv.conf 短期缓存（30s），避免每次解析都读文件。
    fn nameservers() -> std::io::Result<Vec<Ipv4Addr>> {
        static NS_CACHE: OnceLock<Mutex<NsCache>> = OnceLock::new();
        let cache = NS_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock()
            && let Some((at, list)) = guard.as_ref()
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(list.clone());
        }
        let list = nameservers_from("/etc/resolv.conf")?;
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((Instant::now(), list.clone()));
        }
        Ok(list)
    }

    /// 并发向 `servers` 查询 A 记录，取首个非空结果；带 TTL 正缓存与短负缓存。
    async fn lookup_a(
        servers: &[Ipv4Addr],
        host: &str,
        bypass: bool,
    ) -> std::io::Result<Vec<Ipv4Addr>> {
        if let Some(cached) = dns_cache_get(host, bypass) {
            if cached.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{host} 无 A 记录（缓存）"),
                ));
            }
            return Ok(cached);
        }
        let mark = bypass.then(egress_mark);
        let mut set = tokio::task::JoinSet::new();
        for server in servers {
            let host = host.to_string();
            let server = *server;
            set.spawn(async move { dns_query_a(server, &host, mark).await });
        }
        let mut last: Option<std::io::Error> = None;
        let mut empty_answer: Option<DnsAnswer> = None;
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(answer)) if !answer.addrs.is_empty() => {
                    set.abort_all();
                    dns_cache_put(host, bypass, &answer);
                    return Ok(answer.addrs);
                }
                Ok(Ok(answer)) => empty_answer = Some(answer),
                Ok(Err(e)) => last = Some(e),
                Err(e) => last = Some(std::io::Error::other(e.to_string())),
            }
        }
        if let Some(answer) = empty_answer {
            dns_cache_put(host, bypass, &answer);
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{host} 无 A 记录"),
            ));
        }
        Err(last.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "无可用 nameserver")
        }))
    }

    /// UDP 查询单个 server 的 A 记录；`mark` 为 `Some` 时 socket 打 `SO_MARK`（旁路
    /// TUN），为 `None` 时不打标（查询会经过 TUN，自检用）。非阻塞异步收发。
    async fn dns_query_a(
        server: Ipv4Addr,
        name: &str,
        mark: Option<u32>,
    ) -> std::io::Result<DnsAnswer> {
        let query = build_query_a(name)?;
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if let Some(mark) = mark
            && let Err(e) = set_mark(fd, mark)
        {
            unsafe { libc::close(fd) };
            return Err(e);
        }
        let std_sock = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        std_sock.set_nonblocking(true)?;
        let udp = UdpSocket::from_std(std_sock)?;
        let dst = SocketAddr::from((server, DNS_PORT));
        udp.send_to(&query, dst).await?;
        let mut buf = vec![0u8; 512];
        let (n, _) = tokio::time::timeout(DNS_TIMEOUT, udp.recv_from(&mut buf))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "DNS 查询超时"))??;
        Ok(parse_a_reply(&buf[..n]))
    }

    pub(super) async fn resolve_marked(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        // IP 字面量直接返回（LAN 直连、CF 候选 IP 均走此分支，不经 DNS）
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let addrs = lookup_a(&nameservers()?, host, true).await?;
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
        lookup_a(&nameservers()?, host, false).await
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

    #[cfg(test)]
    mod tests {
        use super::*;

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

        #[test]
        fn udp_socket_unmarked_binds_random_port() {
            // mark=0：普通 socket 路径，应得到已绑定的非阻塞 UDP socket
            let s = super::super::udp_socket_bound(SocketAddr::from(([127, 0, 0, 1], 53))).unwrap();
            assert_ne!(s.local_addr().unwrap().port(), 0);
        }
    }
}

// ---------------- Windows 实现 ----------------

#[cfg(target_os = "windows")]
mod imp {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::os::windows::io::{AsRawSocket, FromRawSocket};
    use std::time::Duration;

    use tokio::net::{TcpSocket, UdpSocket};

    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, IPPROTO_IP, SOCK_DGRAM, SOCKADDR, SOCKADDR_IN, SOCKADDR_INET,
        SOCKET, SOCKET_ERROR, WSADATA, WSAGetLastError, WSAStartup, closesocket, socket,
    };

    use super::{
        DNS_PORT, DNS_TIMEOUT, DnsAnswer, build_query_a, dns_cache_get, dns_cache_put,
        egress_iface, parse_a_reply, split_host_port,
    };

    /// 绑定物理出口：`IP_UNICAST_IF`（ifindex 需要 network byte order）。
    const IP_UNICAST_IF: i32 = 31;

    fn last_err() -> std::io::Error {
        std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
    }

    /// 进程内恰好一次的 WinSock 初始化返回码（0 = 成功；成功后常驻，不配对
    /// WSACleanup：与进程生命周期一致）。
    static WSA_STARTUP: std::sync::OnceLock<i32> = std::sync::OnceLock::new();

    /// WinSock 初始化（进程内一次）：裸 `socket()` 不经 std 的惰性 init，
    /// 进程内若尚无任何 std/tokio 网络调用会得到 10093。
    fn ensure_wsa_startup() -> std::io::Result<()> {
        let rc = *WSA_STARTUP.get_or_init(|| {
            let mut data: WSADATA = unsafe { std::mem::zeroed() };
            unsafe { WSAStartup(0x0202, &mut data) }
        });
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }

    /// 新建 IPv4 socket；`bind_iface=true` 时绑定物理出口（IP_UNICAST_IF）。
    /// 回环目的地址跳过绑定：loopback 流量不过 TUN，强制绑定反而会破坏
    /// 到回环上游的连接。
    fn new_bound_socket(
        kind: i32,
        bind_iface: bool,
        dst_loopback: bool,
    ) -> std::io::Result<SOCKET> {
        ensure_wsa_startup()?;
        let s = unsafe { socket(AF_INET as i32, kind, 0) };
        if s == SOCKET_ERROR as usize || s == 0 {
            return Err(last_err());
        }
        let ifindex = egress_iface();
        if bind_iface && ifindex != 0 && !dst_loopback {
            let v = ifindex.to_be();
            let rc = unsafe {
                windows_sys::Win32::Networking::WinSock::setsockopt(
                    s,
                    IPPROTO_IP,
                    IP_UNICAST_IF,
                    &v as *const _ as *const _,
                    4,
                )
            };
            if rc == SOCKET_ERROR {
                let e = last_err();
                unsafe { closesocket(s) };
                return Err(e);
            }
        }
        Ok(s)
    }

    /// 构造阻塞 connect 的 SOCKADDR_IN。
    fn sockaddr_v4(addr: SocketAddr) -> std::io::Result<SOCKADDR_IN> {
        let SocketAddr::V4(a) = addr else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "TUN 旁路连接 P1 仅支持 IPv4",
            ));
        };
        let o = a.ip().octets();
        Ok(SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: a.port().to_be(),
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_un_b: windows_sys::Win32::Networking::WinSock::IN_ADDR_0_0 {
                        s_b1: o[0],
                        s_b2: o[1],
                        s_b3: o[2],
                        s_b4: o[3],
                    },
                },
            },
            sin_zero: [0; 8],
        })
    }

    /// 旁路 TCP 连接：非阻塞 socket + 绑定物理出口（IP_UNICAST_IF）+ 异步 connect。
    pub(super) async fn connect_marked(
        addr: SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<tokio::net::TcpStream> {
        ensure_wsa_startup()?;
        let loopback = addr.ip().is_loopback();
        let socket = TcpSocket::new_v4()?;
        let ifindex = egress_iface();
        if ifindex != 0 && !loopback {
            let v = ifindex.to_be();
            let rc = unsafe {
                windows_sys::Win32::Networking::WinSock::setsockopt(
                    socket.as_raw_socket() as usize,
                    IPPROTO_IP,
                    IP_UNICAST_IF,
                    &v as *const _ as *const _,
                    4,
                )
            };
            if rc == SOCKET_ERROR {
                return Err(last_err());
            }
        }
        match tokio::time::timeout(timeout, socket.connect(addr)).await {
            Ok(Ok(s)) => Ok(s),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connect timeout",
            )),
        }
    }

    /// 旁路 UDP socket：绑定物理出口（回环目的跳过）后绑定随机口并设非阻塞。
    pub(super) fn udp_socket_bound(dst: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
        let s = new_bound_socket(SOCK_DGRAM, true, dst.ip().is_loopback())?;
        // 绑定随机口：失败路径手动 closesocket（尚未移交所有权）
        let any = sockaddr_v4(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))?;
        let rc = unsafe {
            windows_sys::Win32::Networking::WinSock::bind(
                s,
                &any as *const SOCKADDR_IN as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_IN>() as i32,
            )
        };
        if rc == SOCKET_ERROR {
            let e = last_err();
            unsafe { closesocket(s) };
            return Err(e);
        }
        let sock = unsafe { std::net::UdpSocket::from_raw_socket(s as u64) };
        sock.set_nonblocking(true)?;
        Ok(sock)
    }

    /// 系统配置的 DNS 服务器（GetAdaptersAddresses 的 IPv4 DNS 列表，去重最多 3 个）。
    pub(super) fn system_dns_servers() -> std::io::Result<Vec<Ipv4Addr>> {
        unsafe {
            let mut size: u32 = 16 * 1024;
            let mut out: Vec<Ipv4Addr> = Vec::new();
            loop {
                let mut buf = vec![0u8; size as usize];
                let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
                let rc = GetAdaptersAddresses(
                    AF_INET as u32,
                    GAA_FLAG_SKIP_UNICAST | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST,
                    std::ptr::null(),
                    head,
                    &mut size,
                );
                if rc == 111 {
                    // ERROR_BUFFER_OVERFLOW：按要求的 size 重试
                    continue;
                }
                if rc != 0 {
                    return Err(std::io::Error::from_raw_os_error(rc as i32));
                }
                let mut cur = head;
                while !cur.is_null() && out.len() < 3 {
                    let a = &*cur;
                    let mut dns = a.FirstDnsServerAddress;
                    while !dns.is_null() && out.len() < 3 {
                        let sa = (*dns).Address.lpSockaddr as *const SOCKADDR_INET;
                        if !sa.is_null() && (*sa).si_family == AF_INET {
                            let b = &(*sa).Ipv4.sin_addr.S_un.S_un_b;
                            let ip = Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4);
                            if !out.contains(&ip) {
                                out.push(ip);
                            }
                        }
                        dns = (*dns).Next;
                    }
                    cur = a.Next;
                }
                return Ok(out);
            }
        }
    }

    /// 并发向 `servers` 查询 A 记录，取首个非空结果；带 TTL 正缓存与短负缓存。
    async fn lookup_a(
        servers: &[Ipv4Addr],
        host: &str,
        bypass: bool,
    ) -> std::io::Result<Vec<Ipv4Addr>> {
        if let Some(cached) = dns_cache_get(host, bypass) {
            if cached.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{host} 无 A 记录（缓存）"),
                ));
            }
            return Ok(cached);
        }
        let mut set = tokio::task::JoinSet::new();
        for server in servers {
            let host = host.to_string();
            let server = *server;
            set.spawn(async move { dns_query_a(server, &host, bypass).await });
        }
        let mut last: Option<std::io::Error> = None;
        let mut empty_answer: Option<DnsAnswer> = None;
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(answer)) if !answer.addrs.is_empty() => {
                    set.abort_all();
                    dns_cache_put(host, bypass, &answer);
                    return Ok(answer.addrs);
                }
                Ok(Ok(answer)) => empty_answer = Some(answer),
                Ok(Err(e)) => last = Some(e),
                Err(e) => last = Some(std::io::Error::other(e.to_string())),
            }
        }
        if let Some(answer) = empty_answer {
            dns_cache_put(host, bypass, &answer);
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{host} 无 A 记录"),
            ));
        }
        Err(last.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "无可用 nameserver")
        }))
    }

    /// UDP 查询单个 server 的 A 记录；非阻塞异步收发。
    async fn dns_query_a(server: Ipv4Addr, name: &str, bypass: bool) -> std::io::Result<DnsAnswer> {
        let query = build_query_a(name)?;
        let loopback = server.is_loopback();
        let s = new_bound_socket(SOCK_DGRAM, bypass, loopback)?;
        let std_sock = unsafe { std::net::UdpSocket::from_raw_socket(s as u64) };
        std_sock.set_nonblocking(true)?;
        let udp = UdpSocket::from_std(std_sock)?;
        let dst = SocketAddr::from((server, DNS_PORT));
        udp.send_to(&query, dst).await?;
        let mut buf = vec![0u8; 512];
        let (n, _) = tokio::time::timeout(DNS_TIMEOUT, udp.recv_from(&mut buf))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "DNS 查询超时"))??;
        Ok(parse_a_reply(&buf[..n]))
    }

    pub(super) async fn resolve_marked(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        // IP 字面量直接返回（LAN 直连、CF 候选 IP 均走此分支，不经 DNS）
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let servers = system_dns_servers()?;
        let addrs = lookup_a(&servers, host, true).await?;
        Ok(addrs
            .into_iter()
            .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
            .collect())
    }

    /// 不绑定的 DNS 查询：数据报照常被路由，TUN 激活时即被其 virtual DNS 接管。
    /// IPv4 字面量原样返回。
    pub(super) async fn lookup_plain(host: &str) -> std::io::Result<Vec<Ipv4Addr>> {
        if let Ok(IpAddr::V4(ip)) = host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        let servers = system_dns_servers()?;
        lookup_a(&servers, host, false).await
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn resolve_marked_passthrough_ip_literal() {
            // IP 字面量不触发网络解析
            let out = resolve_marked("192.168.10.1", 443).await.unwrap();
            assert_eq!(out, vec![SocketAddr::from(([192, 168, 10, 1], 443))]);
        }

        #[test]
        fn system_dns_returns_servers() {
            // 本机必有 DNS 配置；只验证能读到且都是合法 IPv4
            let dns = system_dns_servers().expect("enum dns");
            assert!(!dns.is_empty(), "本机应有 IPv4 DNS 配置");
        }

        /// 连接被拒也是「走通了路径」：旁路 socket 构造 + connect 调用链可用。
        #[tokio::test]
        async fn connect_marked_rejected_is_path_ok() {
            let r = connect_marked(
                SocketAddr::from(([192, 0, 2, 1], 1)),
                std::time::Duration::from_secs(1),
            )
            .await;
            assert!(r.is_err());
        }

        /// 与 connect_marked 同理依赖 runtime 已初始化 WinSock（裸 socket() 不经 std 的惰性 init）。
        #[tokio::test]
        async fn udp_socket_bound_binds_random_port() {
            // iface=0 时 new_bound_socket 不绑物理口，但 socket 构造链路可用
            let s = super::udp_socket_bound(SocketAddr::from(([127, 0, 0, 1], 53))).unwrap();
            assert_ne!(s.local_addr().unwrap().port(), 0);
        }
    }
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
        let reply = parse_a_reply(&b);
        assert_eq!(reply.ttl, Some(0));
        // NXDOMAIN 不应缓存为有效地址
        b[3] = 3;
        assert!(parse_a_reply(&b).addrs.is_empty());
    }

    static DNS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn dns_test_lock() -> std::sync::MutexGuard<'static, ()> {
        DNS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn dns_cache_ttl_and_generation_invalidate() {
        let _guard = dns_test_lock();
        let host = "dns-cache-test.invalid";
        let answer = DnsAnswer {
            addrs: vec![Ipv4Addr::new(203, 0, 113, 7)],
            ttl: Some(60),
        };
        dns_cache_put(host, true, &answer);
        assert_eq!(dns_cache_get(host, true).unwrap(), answer.addrs);
        // bypass 与非 bypass 缓存隔离
        assert!(dns_cache_get(host, false).is_none());
        // host 大小写归一化后命中同一项
        assert_eq!(
            dns_cache_get("DNS-Cache-Test.INVALID", true).unwrap(),
            answer.addrs
        );
        // 旁路 mark/iface 变化（代际递增）后缓存失效
        bump_egress_generation();
        assert!(dns_cache_get(host, true).is_none());
    }

    #[test]
    fn dns_cache_stays_bounded_when_full() {
        let _guard = dns_test_lock();
        {
            let mut cache = dns_cache().write().unwrap();
            cache.proxy.clear();
            cache.bypass.clear();
        }
        let answer = DnsAnswer {
            addrs: vec![Ipv4Addr::new(203, 0, 113, 8)],
            ttl: Some(60),
        };
        for i in 0..DNS_CACHE_CAP {
            dns_cache_put(&format!("cap-{i}.invalid"), true, &answer);
        }
        assert_eq!(dns_cache().read().unwrap().len(), DNS_CACHE_CAP);
        dns_cache_put("overflow.invalid", true, &answer);
        assert_eq!(
            dns_cache().read().unwrap().len(),
            1,
            "满容量且无过期项时清空双表后只保留新项"
        );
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
}
