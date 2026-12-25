//! TUN 内 IPv4 ICMP Echo Request 处理。
//!
//! 首版只处理 IPv4 Echo Request：
//! - fake-IP 池 / 非单播目标：本地合成 Echo Reply；
//! - 真实单播目标：Linux 在 `forward=true` 且具备 `egress_mark` 时直连转发，
//!   其余情况丢弃（限频日志）；
//! - Windows 首版不创建 raw ICMP socket，只做合成应答。

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ipstack::{IpNumber, IpStackUnknownTransport};
use tproxy_config::IpCidr;

const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_HEADER_LEN: usize = 8;
const ICMP_TIMEOUT_SECS: i64 = 3;
const LOG_INTERVAL_SECS: u64 = 60;
/// 同时进行中的 ICMP 直连转发上限，防止 ping 风暴耗尽任务/socket。
pub(crate) const MAX_ICMP_PENDING: usize = 64;
/// 全局 ICMP 处理速率上限（每秒）。
const ICMP_RATE_PER_SEC: u32 = 128;

/// 传给 tun2proxy 的 ICMP 选项。
#[derive(Debug, Clone, Copy, Default)]
pub struct IcmpOptions {
    /// 是否允许真实单播 IPv4 Echo Request 直连转发（仅 Linux 生效）。
    pub forward: bool,
    /// Linux 直连 ICMP socket 的 `SO_MARK`（0 表示不允许直连转发）。
    pub egress_mark: u32,
}

pub(crate) enum IcmpAction {
    /// 本地合成 Echo Reply，直接写回 TUN。
    Synthetic(Vec<u8>),
    /// 直连转发；失败时由调用方降级为合成应答。
    Forward(Vec<u8>),
    /// 已识别为 ICMP，但按策略丢弃。
    Drop(&'static str),
}

static LAST_DROP_LOG: AtomicU64 = AtomicU64::new(0);

/// 简单的一秒窗口 ICMP 速率限制器。
pub(crate) struct IcmpLimiter {
    state: Mutex<(Instant, u32)>,
}

impl IcmpLimiter {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new((Instant::now(), 0)),
        }
    }

    pub(crate) fn allow(&self) -> bool {
        let mut guard = self.state.lock().unwrap();
        let (start, count) = &mut *guard;
        if start.elapsed().as_secs() >= 1 {
            *start = Instant::now();
            *count = 0;
        }
        if *count >= ICMP_RATE_PER_SEC {
            return false;
        }
        *count += 1;
        true
    }
}

/// 直连转发 pending 计数守卫；任务结束/取消时自动减一。
pub(crate) struct PendingGuard {
    counter: Arc<AtomicUsize>,
}

impl PendingGuard {
    pub(crate) fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if current >= max {
                return None;
            }
            match counter.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => {
                    return Some(Self { counter: counter.clone() });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 限频记录丢弃/降级原因（每类共用一个 60s 窗口，避免 ICMP 风暴刷屏）。
pub(crate) fn log_throttled(msg: &str) {
    let now = unix_now();
    let last = LAST_DROP_LOG.load(Ordering::Relaxed);
    if now.saturating_sub(last) < LOG_INTERVAL_SECS {
        return;
    }
    if LAST_DROP_LOG
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        log::info!("{msg}");
    }
}

/// 判断一次 UnknownTransport 是否属于需要处理的 ICMP；返回 `None` 表示交给
/// 原有 unhandled transport 路径。
pub(crate) fn classify(u: &IpStackUnknownTransport, pool: &IpCidr, options: IcmpOptions) -> Option<IcmpAction> {
    if u.ip_protocol() != IpNumber::ICMP {
        return None;
    }
    let payload = u.payload();
    if payload.len() < ICMP_HEADER_LEN {
        return Some(IcmpAction::Drop("ICMP 报文长度不足"));
    }
    if payload[0] != ICMP_ECHO_REQUEST || payload[1] != 0 {
        return Some(IcmpAction::Drop("非 ICMPv4 Echo Request，丢弃"));
    }
    if checksum(payload) != 0 {
        return Some(IcmpAction::Drop("ICMP 校验和非法，丢弃"));
    }
    let IpAddr::V4(dst) = u.dst_addr() else {
        return Some(IcmpAction::Drop("非 IPv4 ICMP 目标，丢弃"));
    };
    if is_synthetic_target(dst, pool) {
        return echo_reply(payload)
            .map(IcmpAction::Synthetic)
            .or(Some(IcmpAction::Drop("无法构造 ICMP Echo Reply")));
    }
    #[cfg(target_os = "linux")]
    {
        if options.forward && options.egress_mark != 0 {
            return Some(IcmpAction::Forward(payload.to_vec()));
        }
    }
    let _ = options;
    Some(IcmpAction::Drop("真实单播 ICMP 未开启直连转发或平台不支持，丢弃"))
}

/// fake-IP 池、非单播或本地保留地址走合成应答。
fn is_synthetic_target(dst: Ipv4Addr, pool: &IpCidr) -> bool {
    pool.contains(&IpAddr::V4(dst)) || !is_unicast(dst)
}

fn is_unicast(ip: Ipv4Addr) -> bool {
    !ip.is_multicast() && !ip.is_broadcast() && !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() && ip.octets()[0] < 240
}

/// 由 Echo Request 构造 Echo Reply（IPv4）：type 8→0，保留 id/seq/data，重算校验和。
pub(crate) fn echo_reply(request: &[u8]) -> Option<Vec<u8>> {
    if request.len() < ICMP_HEADER_LEN || request[0] != ICMP_ECHO_REQUEST || request[1] != 0 {
        return None;
    }
    let mut reply = request.to_vec();
    reply[0] = ICMP_ECHO_REPLY;
    reply[1] = 0;
    reply[2] = 0;
    reply[3] = 0;
    let sum = checksum(&reply).to_be_bytes();
    reply[2] = sum[0];
    reply[3] = sum[1];
    Some(reply)
}

/// 对直连转发返回的 Echo Reply 重写 id/seq 并重算校验和。
fn rewrite_reply(reply: &[u8], original: &[u8]) -> Option<Vec<u8>> {
    if reply.len() < ICMP_HEADER_LEN || reply[0] != ICMP_ECHO_REPLY || reply[1] != 0 {
        return None;
    }
    if original.len() < ICMP_HEADER_LEN {
        return None;
    }
    let mut out = reply.to_vec();
    out[4..6].copy_from_slice(&original[4..6]);
    out[6..8].copy_from_slice(&original[6..8]);
    out[2] = 0;
    out[3] = 0;
    let sum = checksum(&out).to_be_bytes();
    out[2] = sum[0];
    out[3] = sum[1];
    Some(out)
}

/// RFC 1071 16 位反码校验和；验证时对整个 ICMP 报文计算结果应为 0。
pub(crate) fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Linux 直连转发：优先非特权 ping socket，失败回退 raw socket；两者都打
/// `SO_MARK` 走旁路路由表，避免再次被 TUN 捕获。返回带原始 id/seq 的 Echo Reply。
#[cfg(target_os = "linux")]
pub(crate) fn forward_ipv4(request: &[u8], dst: Ipv4Addr, mark: u32) -> Option<Vec<u8>> {
    use std::os::fd::{FromRawFd, OwnedFd};

    if mark == 0 || request.len() < ICMP_HEADER_LEN {
        return None;
    }

    // 1) 非特权 ping socket（SOCK_DGRAM + IPPROTO_ICMP）。
    let dgram_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::IPPROTO_ICMP) };
    if dgram_fd >= 0 {
        let fd = unsafe { OwnedFd::from_raw_fd(dgram_fd) };
        if let Some(reply) = send_recv_icmp(&fd, request, dst, mark, false) {
            return rewrite_reply(&reply, request);
        }
    }

    // 2) 回退 raw socket（需要 CAP_NET_RAW）。
    let raw_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_ICMP) };
    if raw_fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let reply = send_recv_icmp(&fd, request, dst, mark, true)?;
    rewrite_reply(&reply, request)
}

#[cfg(target_os = "linux")]
fn send_recv_icmp(fd: &std::os::fd::OwnedFd, request: &[u8], dst: Ipv4Addr, mark: u32, raw: bool) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;

    let raw_fd = fd.as_raw_fd();
    let mark_val = mark as libc::c_uint;
    let rc = unsafe {
        libc::setsockopt(
            raw_fd,
            libc::SOL_SOCKET,
            libc::SO_MARK,
            &mark_val as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return None;
    }

    let timeout = libc::timeval {
        tv_sec: ICMP_TIMEOUT_SECS,
        tv_usec: 0,
    };
    for opt in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
        let rc = unsafe {
            libc::setsockopt(
                raw_fd,
                libc::SOL_SOCKET,
                opt,
                &timeout as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return None;
        }
    }

    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(dst).to_be(),
        },
        sin_zero: [0; 8],
    };
    let sent = unsafe {
        libc::sendto(
            raw_fd,
            request.as_ptr() as *const libc::c_void,
            request.len(),
            0,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return None;
    }

    let mut buf = [0u8; 1500];
    let n = unsafe {
        libc::recvfrom(
            raw_fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if n < 0 {
        return None;
    }
    let data = &buf[..n as usize];
    let icmp = if raw {
        if data.len() < 20 {
            return None;
        }
        let ihl = ((data[0] & 0x0f) as usize) * 4;
        if ihl < 20 || data.len() < ihl + ICMP_HEADER_LEN {
            return None;
        }
        &data[ihl..]
    } else {
        data
    };
    if icmp.len() < ICMP_HEADER_LEN || icmp[0] != ICMP_ECHO_REPLY || icmp[1] != 0 {
        return None;
    }
    Some(icmp.to_vec())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn forward_ipv4(_request: &[u8], _dst: Ipv4Addr, _mark: u32) -> Option<Vec<u8>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_request() -> Vec<u8> {
        let mut p = vec![8, 0, 0, 0, 0x12, 0x34, 0x00, 0x01, b'h', b'i'];
        let sum = checksum(&p).to_be_bytes();
        p[2] = sum[0];
        p[3] = sum[1];
        p
    }

    #[test]
    fn checksum_validates_and_reply_roundtrips() {
        let req = echo_request();
        assert_eq!(checksum(&req), 0);
        let reply = echo_reply(&req).unwrap();
        assert_eq!(reply[0], 0);
        assert_eq!(reply[1], 0);
        assert_eq!(&reply[4..8], &req[4..8]);
        assert_eq!(&reply[8..], &req[8..]);
        assert_eq!(checksum(&reply), 0);
    }

    #[test]
    fn rewrite_reply_restores_original_id_and_checksum() {
        let req = echo_request();
        let mut reply = echo_reply(&req).unwrap();
        reply[4] = 0x99;
        reply[5] = 0x88;
        reply[2] = 0;
        reply[3] = 0;
        let sum = checksum(&reply).to_be_bytes();
        reply[2] = sum[0];
        reply[3] = sum[1];
        let out = rewrite_reply(&reply, &req).unwrap();
        assert_eq!(&out[4..8], &req[4..8]);
        assert_eq!(checksum(&out), 0);
    }

    #[test]
    fn rejects_non_echo_and_bad_checksum() {
        let mut req = echo_request();
        req[0] = 3;
        assert!(echo_reply(&req).is_none());
        let mut req = echo_request();
        req[2] ^= 0xff;
        assert_ne!(checksum(&req), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "需要 cap_net_admin/cap_net_raw 且依赖已安装的 fwmark 旁路路由表"]
    fn forward_ipv4_real_ping_manual() {
        let req = echo_request();
        let reply = forward_ipv4(&req, "1.1.1.1".parse().unwrap(), 666).expect("ping socket / raw socket 直连转发应成功");
        assert_eq!(reply[0], ICMP_ECHO_REPLY);
        assert_eq!(&reply[4..8], &req[4..8]);
        assert_eq!(checksum(&reply), 0);
    }

    #[test]
    fn limiter_and_pending_guard_bound_work() {
        let limiter = IcmpLimiter::new();
        assert!(limiter.allow());
        let pending = Arc::new(AtomicUsize::new(0));
        let guard = PendingGuard::try_acquire(&pending, 1).unwrap();
        assert!(PendingGuard::try_acquire(&pending, 1).is_none());
        drop(guard);
        assert_eq!(pending.load(Ordering::Relaxed), 0);
        assert!(PendingGuard::try_acquire(&pending, 1).is_some());
    }

    #[test]
    fn non_unicast_and_fake_pool_are_synthetic() {
        let pool: IpCidr = "198.18.0.0/15".parse().unwrap();
        assert!(is_synthetic_target("198.18.1.2".parse().unwrap(), &pool));
        assert!(is_synthetic_target("224.0.0.1".parse().unwrap(), &pool));
        assert!(is_synthetic_target("127.0.0.1".parse().unwrap(), &pool));
        assert!(!is_synthetic_target("1.1.1.1".parse().unwrap(), &pool));
    }
}
