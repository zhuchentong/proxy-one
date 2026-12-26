//! UDP 中继：SOCKS5 UDP ASSOCIATE 的数据面（TUN 模式下 tun2proxy 把 UDP 交来）。
//!
//! 结构：一条控制连接 = 一个中继实例 = 一张 NAT 表。表项按（客户端源地址，目标
//! [`Address`]）区分——同一客户端 socket 发往多个目标各自独立出站（spike V2 实证）。
//! 出站两种形态：
//! - Direct：直连 UDP socket，经 [`egress::udp_socket_bound`] 打标 / 绑物理口旁路 TUN；
//!   域名目标由引擎解析（fake-IP 场景 tun2proxy 在头里给的是域名，无需反查 fake-IP）；
//! - Upstream：对该 socks5 上游做 UDP ASSOCIATE 级联（每表项一条）。应答经各自 socket
//!   天然分流，无需按上游回填的地址形态（可能是解析后的 IP）反查表项。
//!
//! 选路复用 [`router::plan_route_with_split`]：规则 / 零上游 / 自动分流 / 优先级链
//! 与 TCP 一致。资源约束：空闲超时回收、控制连接关闭即整体回收、全局表项上限；
//! 分片报文（FRAG≠0）与 53 端口丢弃。流量经 [`traffic_callbacks`] 实时入账。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use socks5_impl::client::SocksDatagram;
use socks5_impl::protocol::Reply;
use socks5_impl::server::connection::associate::{NeedReply, Ready};
use socks5_impl::server::{AssociatedUdpSocket, UdpAssociate};
use socks5_impl::{Address, UserKey};
use tokio::io::BufStream;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;

use super::egress;
use super::router::{self, RoutePlan};
use super::state::{EngineCtx, LogLevel};
use super::stream::{TrafficCallback, noop_callbacks, traffic_callbacks};
use super::upstream::{self, DialError, ResolvedKind};
use crate::config::RouteAction;

/// NAT 表项空闲超时下限对应的扫描周期。
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// 单包接收缓冲：MTU 1500 − IP/UDP 28 + SOCKS 头（≤ 262），留足余量。
const RECV_BUF: usize = 4096;
/// 全局 UDP 表项上限（含建立中的）。
const MAX_SESSIONS: usize = 1024;
/// 新表项建立（解析 + 拨号 + 级联握手）的总超时。
const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(15);
/// 出站 socket 读侧超时：表项存活由空闲扫描按双向活动判定，读侧只做兜底。
const RECV_IDLE: Duration = Duration::from_secs(3600);
/// 告警限流窗口。
const LOG_INTERVAL_MS: u64 = 10_000;

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// 日志限流器：每 `interval_ms` 至多放行一条，首条恒放行。
struct RateLimit(AtomicU64);

impl RateLimit {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// 纯逻辑：给定上次放行时刻与当前时刻，是否放行。
    fn should_log(last: Option<u64>, now: u64, interval_ms: u64) -> bool {
        match last {
            None => true,
            Some(l) => now.saturating_sub(l) >= interval_ms,
        }
    }

    fn allow(&self) -> bool {
        let now = now_ms();
        let last = self.0.load(Ordering::Relaxed);
        // 0 = 从未放行
        if !Self::should_log((last != 0).then_some(last), now, LOG_INTERVAL_MS) {
            return false;
        }
        self.0.store(now, Ordering::Relaxed);
        true
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 是否允许把该目标送入 UDP 会话表。本机发现协议（SSDP/WS-Discovery、
/// LLMNR、mDNS）会周期性发往组播地址，不能为它们建立代理会话；链路本地、
/// 未指定和广播目标也不应进入代理上游。域名目标（fake-IP 场景）保留，
/// 由后续解析/选路处理。
///
/// 与 `vendor/tun2proxy/src/lib.rs::is_proxyable_unicast` 保持同一套判定口径
/// （有意差异：本层保留 loopback 以兼容本机 SOCKS 测试与用法，tun2proxy 层会过滤
/// loopback）；修改过滤规则时请同步两处及测试向量。
fn is_forwardable_udp_destination(dst: &Address, source_ip: IpAddr) -> bool {
    let host = dst.host();
    let Ok(ip) = host.parse::<IpAddr>() else {
        return true;
    };
    match ip {
        IpAddr::V4(ip) => {
            if let IpAddr::V4(local) = source_ip
                && is_subnet_broadcast(ip, local)
            {
                return false;
            }
            let first = ip.octets()[0];
            !ip.is_multicast()
                && !ip.is_broadcast()
                && !ip.is_unspecified()
                && !ip.is_link_local()
                && first < 240
        }
        IpAddr::V6(ip) => {
            let first_segment = ip.segments()[0];
            !ip.is_multicast() && !ip.is_unspecified() && (first_segment & 0xffc0) != 0xfe80
        }
    }
}

/// 与 tun2proxy 同口径：源地址所在 /8、/16、/24 网段的定向广播不可代理。
fn is_subnet_broadcast(dst: Ipv4Addr, local: Ipv4Addr) -> bool {
    let dst = u32::from(dst);
    let local = u32::from(local);
    [8u32, 16, 24].into_iter().any(|prefix| {
        let mask = u32::MAX << (32 - prefix);
        let host_mask = !mask;
        dst & mask == local & mask && dst & host_mask == host_mask
    })
}

static LOG_DROP: RateLimit = RateLimit::new();
static LOG_LIMIT: RateLimit = RateLimit::new();
static LOG_FAIL: RateLimit = RateLimit::new();
static LOG_HTTP: RateLimit = RateLimit::new();

/// 表项计数守卫：创建时 +1，Drop 时 -1（含建立失败路径）。
struct CountGuard;

impl CountGuard {
    fn acquire() -> Result<Self, &'static str> {
        let mut cur = ACTIVE.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_SESSIONS {
                return Err("UDP 会话数达全局上限");
            }
            match ACTIVE.compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Ok(CountGuard),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for CountGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

type SessionKey = (SocketAddr, Address);

/// 中继主循环持有的 NAT 表状态。
struct NatTable {
    sessions: HashMap<SessionKey, Session>,
    /// 建立中的表项（去重，避免同一目标并发建链）。
    pending: HashSet<SessionKey>,
}

impl NatTable {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            pending: HashSet::new(),
        }
    }
}

/// 表项出站：直连 socket 或上游级联数据报。
enum Outbound {
    Direct {
        sock: UdpSocket,
    },
    Upstream {
        dg: Arc<SocksDatagram<BufStream<TcpStream>>>,
    },
}

impl Outbound {
    async fn send(&self, pkt: &[u8], dst: &Address) -> std::io::Result<usize> {
        match self {
            Outbound::Direct { sock } => sock.send(pkt).await,
            Outbound::Upstream { dg } => dg
                .send_to(pkt, dst.clone())
                .await
                .map_err(|e| std::io::Error::other(e.to_string())),
        }
    }

    /// 读一包应答到 `buf`，返回长度。固定数组缓冲：tokio 对 `Vec<u8>` 的接收
    /// 缓冲在 Windows 上会报 WSAEMSGSIZE（实测），不出所料的尺寸用切片最稳。
    async fn recv(&self, buf: &mut [u8], scratch: &mut Vec<u8>) -> std::io::Result<usize> {
        match self {
            Outbound::Direct { sock } => sock.recv(buf).await,
            Outbound::Upstream { dg } => {
                scratch.clear();
                let (n, _) = dg
                    .recv_from(RECV_IDLE, scratch)
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                if n > buf.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "应答超出缓冲",
                    ));
                }
                buf[..n].copy_from_slice(&scratch[..n]);
                Ok(n)
            }
        }
    }
}

struct WriteJob {
    pkt: Vec<u8>,
    dst: Address,
}

/// 每会话有界出站队列容量；满时丢弃并计数，避免单个慢上游拖住整个中继循环。
const OUTBOUND_QUEUE_CAP: usize = 256;
static OUTBOUND_DROPS: AtomicU64 = AtomicU64::new(0);

/// 一个 NAT 表项。
struct Session {
    /// 出站写侧任务与有界队列；表项回收时中止。
    writer_tx: mpsc::Sender<WriteJob>,
    writer: tokio::task::JoinHandle<()>,
    /// 出站读侧任务；表项回收时中止。
    reader: tokio::task::JoinHandle<()>,
    on_read: TrafficCallback,
    last_active: Instant,
    _count: CountGuard,
}

/// 建立成功的表项部件（读侧任务由主循环在登记表项之后启动——回包先于登记
/// 到达会被当作无主报文丢弃）。
struct SessionParts {
    out: Arc<Outbound>,
    on_write: TrafficCallback,
    on_read: TrafficCallback,
    count: CountGuard,
}

impl Session {
    fn start(
        key: SessionKey,
        parts: SessionParts,
        reader_tx: &mpsc::Sender<FromReader>,
        ctx: Arc<EngineCtx>,
    ) -> Self {
        let (writer_tx, writer_rx) = mpsc::channel::<WriteJob>(OUTBOUND_QUEUE_CAP);
        let writer = spawn_writer(writer_rx, parts.out.clone(), parts.on_write, ctx);
        let reader = spawn_reader(key, parts.out.clone(), reader_tx.clone());
        Session {
            writer_tx,
            writer,
            reader,
            on_read: parts.on_read,
            last_active: Instant::now(),
            _count: parts.count,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/// 读侧任务 → 中继主循环的消息。
enum FromReader {
    Reply { key: SessionKey, pkt: Vec<u8> },
    Closed { key: SessionKey },
}

/// 建立任务 → 中继主循环的结果。
struct Established {
    key: SessionKey,
    result: Result<SessionParts, String>,
}

/// 处理一条 UDP ASSOCIATE：绑定中继端口、回复客户端、运行到控制连接关闭。
pub async fn serve(assoc: UdpAssociate<NeedReply>, ctx: Arc<EngineCtx>) {
    if !ctx.cfg.tun.udp_enabled {
        if super::socks5::unsupported_cmd_ratelimit(0x03) {
            ctx.log(
                LogLevel::Warn,
                "SOCKS5 UDP ASSOCIATE 已按配置关闭（tun.udp_enabled=false），UDP 流量回落 TCP",
            );
        }
        let _ = assoc
            .reply(Reply::CommandNotSupported, Address::unspecified_v4())
            .await;
        return;
    }
    // 中继端口绑在控制连接的本地地址上（客户端能连到的本机地址）；本期数据面仅 v4
    let bind_ip = assoc
        .local_addr()
        .map(|a| a.ip())
        .ok()
        .filter(|ip| matches!(ip, IpAddr::V4(_)))
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let udp = match UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await {
        Ok(s) => s,
        Err(e) => {
            ctx.log(LogLevel::Warn, format!("UDP 中继端口绑定失败: {e}"));
            let _ = assoc
                .reply(Reply::GeneralFailure, Address::unspecified_v4())
                .await;
            return;
        }
    };
    let relay_addr = udp
        .local_addr()
        .map(Address::from)
        .unwrap_or_else(|_| Address::unspecified_v4());
    let assoc = match assoc.reply(Reply::Succeeded, relay_addr).await {
        Ok(a) => a,
        Err(_) => return,
    };
    let sock = AssociatedUdpSocket::from((udp, RECV_BUF));
    let idle = Duration::from_secs(ctx.cfg.tun.udp_timeout.max(3));
    run(assoc, sock, ctx, idle).await;
}

/// 中继主循环：客户端 → 出站（NAT 表），出站 → 客户端（读侧任务回流）。
async fn run(
    mut assoc: UdpAssociate<Ready>,
    sock: AssociatedUdpSocket,
    ctx: Arc<EngineCtx>,
    idle: Duration,
) {
    let (reader_tx, mut reader_rx) = mpsc::channel::<FromReader>(256);
    let (est_tx, mut est_rx) = mpsc::channel::<Established>(64);
    let mut table = NatTable::new();
    let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
    // 无会话且长期无 UDP 活动时回收控制连接，避免 UDP ASSOCIATE 永久占用 TCP/fd/许可。
    let control_idle = idle.saturating_mul(3).max(Duration::from_secs(30));
    let mut last_activity = Instant::now();

    loop {
        tokio::select! {
            _ = assoc.wait_until_closed() => break,
            _ = sweep.tick() => {
                table.sessions.retain(|_, s| s.last_active.elapsed() < idle);
                if table.sessions.is_empty()
                    && table.pending.is_empty()
                    && last_activity.elapsed() >= control_idle
                {
                    break;
                }
            }
            r = sock.recv_from() => {
                match r {
                    Ok((pkt, frag, dst, src)) => {
                        last_activity = Instant::now();
                        inbound(
                            &ctx, &mut table,
                            &pkt, frag, dst, src,
                            &est_tx,
                        )
                        .await;
                    }
                    Err(e) => {
                        if LOG_FAIL.allow() {
                            ctx.log(LogLevel::Warn, format!("UDP 中继读取失败，关闭本中继: {e}"));
                        }
                        break;
                    }
                }
            }
            Some(m) = reader_rx.recv() => match m {
                FromReader::Reply { key, pkt } => {
                    last_activity = Instant::now();
                    if let Some(s) = table.sessions.get_mut(&key) {
                        s.last_active = Instant::now();
                        (s.on_read)(pkt.len() as u64);
                        if let Err(e) = sock.send_to(&pkt, 0, key.1.clone(), key.0).await
                            && LOG_FAIL.allow()
                        {
                            ctx.log(LogLevel::Warn, format!("UDP 回写客户端失败: {e}"));
                        }
                    }
                }
                FromReader::Closed { key } => {
                    table.sessions.remove(&key);
                }
            },
            Some(est) = est_rx.recv() => {
                last_activity = Instant::now();
                table.pending.remove(&est.key);
                match est.result {
                    Ok(parts) => {
                        let s = Session::start(est.key.clone(), parts, &reader_tx, ctx.clone());
                        table.sessions.insert(est.key, s);
                    }
                    Err(e) => {
                        if LOG_FAIL.allow() {
                            ctx.log(LogLevel::Warn, format!("UDP {} 建立出站失败: {e}", est.key.1));
                        }
                    }
                }
            }
        }
    }
    // 控制连接关闭：整张表随 sessions 释放（Session::drop 中止读侧任务）
}

/// 客户端 → 目标：已有表项直接转发；新表项 spawn 建立（避免拨号阻塞其他表项）。
async fn inbound(
    ctx: &Arc<EngineCtx>,
    table: &mut NatTable,
    pkt: &[u8],
    frag: u8,
    dst: Address,
    src: SocketAddr,
    est_tx: &mpsc::Sender<Established>,
) {
    if !is_forwardable_udp_destination(&dst, src.ip()) {
        return;
    }
    if frag != 0 {
        if LOG_DROP.allow() {
            ctx.log(
                LogLevel::Warn,
                "UDP 分片报文（FRAG≠0）已丢弃：本期不支持 UDP 分片",
            );
        }
        return;
    }
    // DNS 由 tun2proxy virtual DNS 接管，到这里的 53 端口属异常流量，静默丢弃
    if dst.port() == 53 {
        return;
    }
    // 字面 fake-IP：virtual DNS 的域名映射已过期，真实目标已无从得知。不建会话、
    // 不转上游（转了上游会替我们去连这个假地址）
    if super::egress::bypass_active() && super::router::is_stale_fake_ip(&ctx.cfg, &dst.host()) {
        if LOG_DROP.allow() {
            ctx.log(
                LogLevel::Warn,
                format!("UDP → {dst} 是无域名映射的 fake-IP（应用缓存了过期的解析结果），已丢弃"),
            );
        }
        return;
    }
    let key = (src, dst);
    if let Some(s) = table.sessions.get_mut(&key) {
        s.last_active = Instant::now();
        let job = WriteJob {
            pkt: pkt.to_vec(),
            dst: key.1.clone(),
        };
        match s.writer_tx.try_send(job) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                OUTBOUND_DROPS.fetch_add(1, Ordering::Relaxed);
                if LOG_DROP.allow() {
                    ctx.log(
                        LogLevel::Warn,
                        format!(
                            "UDP {} 出站队列已满，丢弃报文（累计 {} 条）",
                            key.1,
                            OUTBOUND_DROPS.load(Ordering::Relaxed)
                        ),
                    );
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if LOG_FAIL.allow() {
                    ctx.log(LogLevel::Warn, format!("UDP {} 写侧任务已退出", key.1));
                }
            }
        }
        return;
    }
    if table.pending.contains(&key) {
        // 建立中：触发报文已随任务携带，其余丢弃
        return;
    }
    if ACTIVE.load(Ordering::Relaxed) >= MAX_SESSIONS && LOG_LIMIT.allow() {
        ctx.log(
            LogLevel::Warn,
            format!("UDP 会话数达上限 {MAX_SESSIONS}，新目标 {} 暂不转发", key.1),
        );
        return;
    }
    table.pending.insert(key.clone());
    let ctx = ctx.clone();
    let est_tx = est_tx.clone();
    let first = pkt.to_vec();
    let target = key.1.clone();
    tokio::spawn(async move {
        let result = tokio::time::timeout(ESTABLISH_TIMEOUT, establish(&ctx, &target)).await;
        let result = match result {
            Ok(Ok((out, guard, on_write, on_read))) => {
                let out = Arc::new(out);
                match out.send(&first, &target).await {
                    Ok(_) => {
                        (on_write)(first.len() as u64);
                        Ok(SessionParts {
                            out,
                            on_write,
                            on_read,
                            count: guard,
                        })
                    }
                    Err(e) => Err(format!("首个报文发送失败: {e}")),
                }
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err("建立 UDP 出站超时".into()),
        };
        let _ = est_tx.send(Established { key, result }).await;
    });
}

/// 出站写侧任务：串行发送队列中的报文，成功后按报文长度记账。
fn spawn_writer(
    mut rx: mpsc::Receiver<WriteJob>,
    out: Arc<Outbound>,
    on_write: TrafficCallback,
    ctx: Arc<EngineCtx>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(job) = rx.recv().await {
            match out.send(&job.pkt, &job.dst).await {
                Ok(_) => (on_write)(job.pkt.len() as u64),
                Err(e) => {
                    if LOG_FAIL.allow() {
                        ctx.log(LogLevel::Warn, format!("UDP 转发 {} 失败: {e}", job.dst));
                    }
                }
            }
        }
    })
}

/// 出站读侧任务：应答回流到主循环；出错即通知关闭该表项。
fn spawn_reader(
    key: SessionKey,
    out: Arc<Outbound>,
    tx: mpsc::Sender<FromReader>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; RECV_BUF];
        let mut scratch = Vec::with_capacity(RECV_BUF);
        loop {
            match out.recv(&mut buf, &mut scratch).await {
                Ok(0) => continue,
                Ok(n) => {
                    if tx
                        .send(FromReader::Reply {
                            key: key.clone(),
                            pkt: buf[..n].to_vec(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(FromReader::Closed { key: key.clone() }).await;
                    break;
                }
            }
        }
    })
}

/// 为目标建立出站：选路 → 直连（解析 + 旁路 socket）或上游优先级链（UDP 级联）。
async fn establish(
    ctx: &Arc<EngineCtx>,
    dst: &Address,
) -> Result<(Outbound, CountGuard, TrafficCallback, TrafficCallback), String> {
    let guard = CountGuard::acquire()?;
    let host = dst.host();
    let port = dst.port();
    let (rules, _) = ctx.rules.snapshot();
    let plan = router::plan_route_with_split(&rules, &ctx.cfg, Some(&ctx.split), &host, port);
    if let Some(tag) = direct_tag(&plan) {
        let sa = resolve_v4(dst).await?;
        let std_sock = egress::udp_socket_bound(sa).map_err(|e| format!("旁路 UDP socket: {e}"))?;
        let sock = UdpSocket::from_std(std_sock).map_err(|e| format!("UDP socket 注册: {e}"))?;
        sock.connect(sa)
            .await
            .map_err(|e| format!("直连 {host}:{port} 失败: {e}"))?;
        if ctx.cfg.general.forward_log {
            ctx.log(LogLevel::Info, format!("→ UDP {host}:{port}{tag}"));
        }
        let (on_write, on_read) = noop_callbacks();
        return Ok((Outbound::Direct { sock }, guard, on_write, on_read));
    }

    let priorities: Vec<i32> = ctx.cfg.upstreams.iter().map(|u| u.priority).collect();
    let statuses = ctx.state.statuses();
    let mut last = String::from("无候选上游");
    for i in router::candidate_order(&priorities, &statuses) {
        let name = ctx.cfg.upstreams[i].name.clone();
        let addr = ctx.cfg.upstreams[i].addr.clone();
        if egress::upstream_blocked(&addr) {
            last = format!("[{name}] TUN 模式下尚未建立出站豁免");
            continue;
        }
        let kind = match upstream::resolve_kind(ctx, i).await {
            Ok(k) => k,
            Err(e) => {
                last = format!("[{name}] {e}");
                continue;
            }
        };
        if kind == ResolvedKind::Http {
            if LOG_HTTP.allow() {
                ctx.log(
                    LogLevel::Warn,
                    format!("上游 [{name}] 为 http 类型，不支持 UDP 转发，跳过"),
                );
            }
            last = format!("[{name}] http 上游不支持 UDP");
            continue;
        }
        match associate_upstream(ctx, i, &addr).await {
            Ok(dg) => {
                ctx.state.record_conn(i);
                if ctx.state.set_active(&name) {
                    ctx.log(
                        LogLevel::Ok,
                        format!("🔀 使用上游 [{name}] 服务 UDP {host}:{port}"),
                    );
                }
                if ctx.cfg.general.forward_log {
                    ctx.log(LogLevel::Info, format!("→ UDP {host}:{port} 经 [{name}]"));
                }
                let (on_write, on_read) = traffic_callbacks(ctx.state.clone(), i);
                return Ok((
                    Outbound::Upstream { dg: Arc::new(dg) },
                    guard,
                    on_write,
                    on_read,
                ));
            }
            Err(DialError::ProxyDown(msg)) => {
                let changed = ctx.mark_down(i);
                if changed {
                    ctx.log(
                        LogLevel::Error,
                        format!("⛔ 上游 [{name}] UDP 拨号失败 → 标记 DOWN: {msg}"),
                    );
                } else {
                    ctx.log(
                        LogLevel::Warn,
                        format!("上游 [{name}] UDP 拨号失败（已 DOWN）: {msg}"),
                    );
                }
                let _ = ctx.health_tx.try_send(());
                last = format!("[{name}] {msg}");
            }
            Err(DialError::OriginUnreachable(msg)) => {
                ctx.log(
                    LogLevel::Warn,
                    format!("经上游 [{name}] UDP 关联 {host}:{port} 失败: {msg}"),
                );
                last = format!("[{name}] {msg}");
            }
        }
    }
    Err(format!("所有上游均无法建立 UDP 转发: {last}"))
}

/// 选路结论是否为直连；是则返回日志标注。
fn direct_tag(plan: &RoutePlan) -> Option<&'static str> {
    match plan {
        RoutePlan::Rule {
            action: RouteAction::Direct,
            ..
        } => Some(" [规则直连]"),
        RoutePlan::DirectWithoutRule => Some(" 直连"),
        RoutePlan::Split {
            action: RouteAction::Direct,
            ..
        } => Some(" [自动分流直连]"),
        _ => None,
    }
}

/// 目标的 IPv4 socket 地址：字面量直接用，域名经引擎直连解析（旁路 TUN）。
async fn resolve_v4(dst: &Address) -> Result<SocketAddr, String> {
    match dst {
        Address::SocketAddress(sa) if sa.is_ipv4() => Ok(*sa),
        Address::SocketAddress(_) => Err("本期 UDP 数据面仅支持 IPv4".into()),
        Address::DomainAddress(host, port) => egress::resolve_out(host, *port)
            .await
            .ok()
            .and_then(|v| v.into_iter().next())
            .ok_or_else(|| format!("{host} 无可用 IPv4 地址")),
    }
}

/// 上游地址（`host:port`）→ socket 地址；域名字面上游经旁路解析。
async fn proxy_sockaddr(addr: &str) -> Result<SocketAddr, String> {
    let (host, port) = egress::split_host_port(addr).map_err(|e| e.to_string())?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    egress::resolve_out(host, port)
        .await
        .ok()
        .and_then(|v| v.into_iter().next())
        .ok_or_else(|| format!("上游 {addr} 无可用地址"))
}

/// 对 socks5 上游做 UDP ASSOCIATE（级联）。客户端侧 UDP socket 在上游非回环时同样
/// 旁路 TUN，否则数据报会被 TUN 抓回自己形成环路。
async fn associate_upstream(
    ctx: &Arc<EngineCtx>,
    idx: usize,
    addr: &str,
) -> Result<SocksDatagram<BufStream<TcpStream>>, DialError> {
    let t = Duration::from_secs(ctx.cfg.health.timeout_secs.max(1));
    let auth = upstream::credentials_of(ctx, idx).map(|(u, p)| UserKey::new(u, p));
    let fut = async {
        let stream = upstream::connect_timeout(addr, t)
            .await
            .map_err(|e| DialError::ProxyDown(format!("{addr} 连接失败: {e}")))?;
        let proxy_sa = proxy_sockaddr(addr).await.map_err(DialError::ProxyDown)?;
        let std_udp = egress::udp_socket_bound(proxy_sa)
            .map_err(|e| DialError::ProxyDown(format!("UDP 旁路 socket: {e}")))?;
        let udp = UdpSocket::from_std(std_udp)
            .map_err(|e| DialError::ProxyDown(format!("UDP socket 注册: {e}")))?;
        let mut dg = SocksDatagram::udp_associate(BufStream::new(stream), udp, auth)
            .await
            .map_err(|e| DialError::ProxyDown(format!("UDP ASSOCIATE 失败: {e}")))?;
        // 上游可能回填 0.0.0.0:port（mihomo 等实现）：改为上游 TCP 地址的同口
        if let Address::SocketAddress(sa) = dg.proxy_addr()
            && sa.ip().is_unspecified()
        {
            let port = sa.port();
            dg.get_mut()
                .connect(SocketAddr::new(proxy_sa.ip(), port))
                .await
                .map_err(|e| DialError::ProxyDown(format!("UDP 中继口连接失败: {e}")))?;
        }
        Ok(dg)
    };
    tokio::time::timeout(t * 2, fut)
        .await
        .unwrap_or_else(|_| Err(DialError::ProxyDown("UDP ASSOCIATE 超时".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_first_then_suppress_then_release() {
        let t0 = 1_000_000u64;
        assert!(RateLimit::should_log(None, t0, 10_000));
        assert!(!RateLimit::should_log(Some(t0), t0 + 9_999, 10_000));
        assert!(RateLimit::should_log(Some(t0), t0 + 10_000, 10_000));
    }

    #[test]
    fn udp_destination_filter_drops_discovery_and_non_unicast_targets() {
        let source: IpAddr = "10.0.0.33".parse().unwrap();
        for text in [
            "224.0.0.252:5355",
            "239.255.255.250:1900",
            "239.255.255.250:3702",
            "224.0.0.251:5353",
            "255.255.255.255:67",
            "169.254.1.1:123",
            "0.0.0.0:9000",
            "[ff02::c]:3702",
            "[fe80::1]:5355",
        ] {
            let target: SocketAddr = text.parse().unwrap();
            assert!(
                !is_forwardable_udp_destination(&Address::from(target), source),
                "{text} 不应进入 UDP 代理会话"
            );
        }
        assert!(!is_forwardable_udp_destination(
            &Address::from("10.0.0.255:137".parse::<SocketAddr>().unwrap()),
            source
        ));
        for text in [
            "8.8.8.8:123",
            "39.107.90.188:51820",
            "192.168.1.1:9000",
            "127.0.0.1:9000",
        ] {
            let target: SocketAddr = text.parse().unwrap();
            assert!(
                is_forwardable_udp_destination(&Address::from(target), source),
                "{text} 是单播目标，应允许"
            );
        }
        assert!(is_forwardable_udp_destination(
            &Address::DomainAddress("example.com".into(), 443),
            source
        ));
    }

    #[test]
    fn direct_tag_covers_all_direct_plans() {
        let d = RoutePlan::Rule {
            index: 0,
            action: RouteAction::Direct,
        };
        assert!(direct_tag(&d).is_some());
        assert!(direct_tag(&RoutePlan::DirectWithoutRule).is_some());
        assert!(
            direct_tag(&RoutePlan::Split {
                action: RouteAction::Direct,
                source: crate::split::RuleSource::Gfwlist,
                detail: None,
            })
            .is_some()
        );
        // 代理 / 优选 / 链路都不是直连
        assert!(direct_tag(&RoutePlan::Chain).is_none());
        assert!(
            direct_tag(&RoutePlan::Rule {
                index: 0,
                action: RouteAction::Cf,
            })
            .is_none()
        );
        assert!(
            direct_tag(&RoutePlan::Rule {
                index: 0,
                action: RouteAction::Proxy,
            })
            .is_none()
        );
    }

    #[tokio::test]
    async fn resolve_v4_accepts_literal_and_rejects_v6() {
        let a = Address::from((Ipv4Addr::new(127, 0, 0, 1), 53));
        assert_eq!(
            resolve_v4(&a).await.unwrap(),
            SocketAddr::from(([127, 0, 0, 1], 53))
        );
        let v6: SocketAddr = "[::1]:443".parse().unwrap();
        assert!(resolve_v4(&Address::from(v6)).await.is_err());
    }

    #[tokio::test]
    async fn proxy_sockaddr_parses_literal_and_rejects_garbage() {
        let sa = proxy_sockaddr("127.0.0.1:7890").await.unwrap();
        assert_eq!(sa, SocketAddr::from(([127, 0, 0, 1], 7890)));
        assert!(proxy_sockaddr("no-port").await.is_err());
    }

    #[test]
    fn count_guard_tracks_active_sessions() {
        let before = ACTIVE.load(Ordering::Relaxed);
        let g = CountGuard::acquire().unwrap();
        assert_eq!(ACTIVE.load(Ordering::Relaxed), before + 1);
        drop(g);
        assert_eq!(ACTIVE.load(Ordering::Relaxed), before);
    }

    // ---------------- 集成：真实 SOCKS5 入口 → udp_relay ----------------

    use crate::config::{Config, RouteAction, RouteRule, UpstreamConfig, UpstreamKind};
    use crate::engine::state::StateStore;
    use socks5_impl::client::SocksDatagram;
    use tokio::io::BufStream;
    use tokio::net::TcpListener;

    /// 测试引擎：SOCKS5 入口监听回环随机口；`upstreams` 可为空（全直连）。
    async fn spawn_engine(bypass: &[&str], upstreams: Vec<UpstreamConfig>) -> SocketAddr {
        let mut cfg = Config {
            upstreams,
            ..Config::default()
        };
        cfg.routes = bypass
            .iter()
            .map(|host| RouteRule {
                host: (*host).into(),
                action: RouteAction::Direct,
                ..RouteRule::default()
            })
            .collect();
        cfg.health.timeout_secs = 2;
        cfg.tun.udp_timeout = 5;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg.clone()), Arc::new(StateStore::new(&cfg)), tx);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    super::super::socks5::handle(stream, ctx).await;
                });
            }
        });
        addr
    }

    /// 回环 UDP 回声服务器。
    async fn spawn_echo() -> SocketAddr {
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let mut b = vec![0u8; 2048];
            loop {
                let Ok((n, peer)) = echo.recv_from(&mut b).await else {
                    break;
                };
                if echo.send_to(&b[..n], peer).await.is_err() {
                    break;
                }
            }
        });
        addr
    }

    /// 客户端：与 tun2proxy 同源的 socks5-impl 客户端做 UDP ASSOCIATE。
    async fn associate(engine: SocketAddr) -> SocksDatagram<BufStream<TcpStream>> {
        let stream = TcpStream::connect(engine).await.unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        SocksDatagram::udp_associate(BufStream::new(stream), udp, None)
            .await
            .unwrap()
    }

    async fn echo_once(
        client: &SocksDatagram<BufStream<TcpStream>>,
        target: SocketAddr,
        payload: &[u8],
    ) -> Vec<u8> {
        client
            .send_to(payload, Address::from(target))
            .await
            .unwrap();
        let mut buf = Vec::new();
        let (n, from) = client
            .recv_from(Duration::from_secs(3), &mut buf)
            .await
            .unwrap();
        assert_eq!(from, Address::from(target), "应答头的目标地址应原样回填");
        buf.truncate(n);
        buf
    }

    #[tokio::test]
    async fn direct_udp_round_trips_and_isolates_targets() {
        let engine = spawn_engine(&["127.*"], vec![]).await;
        let e1 = spawn_echo().await;
        let e2 = spawn_echo().await;
        let client = associate(engine).await;

        // 同一客户端 socket 发往两个目标：各自独立表项（V2 语义）
        assert_eq!(
            echo_once(&client, e1, b"first-target").await,
            b"first-target"
        );
        assert_eq!(
            echo_once(&client, e2, b"second-target").await,
            b"second-target"
        );
        // 已建表项复用：再发一次仍通
        assert_eq!(echo_once(&client, e1, b"again").await, b"again");
        // 流量入账：直连不归属上游，但中继不该 panic；ACTIVE 回到基线由超时回收负责
    }

    #[tokio::test]
    async fn cascades_through_socks5_upstream_engine() {
        // 上游引擎 B：全直连；引擎 A：唯一上游 = B（socks5），目标不在直连规则 → 走链
        let b = spawn_engine(&["127.*"], vec![]).await;
        let a = spawn_engine(
            &[],
            vec![UpstreamConfig {
                name: "engine-b".into(),
                addr: b.to_string(),
                kind: UpstreamKind::Socks5,
                priority: 1,
                username: None,
                password: None,
            }],
        )
        .await;
        let echo = spawn_echo().await;
        let client = associate(a).await;

        assert_eq!(
            echo_once(&client, echo, b"via-upstream").await,
            b"via-upstream"
        );
    }

    #[tokio::test]
    async fn udp_disabled_rejects_associate() {
        let mut cfg = Config::default();
        cfg.upstreams.clear();
        cfg.tun.udp_enabled = false;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg.clone()), Arc::new(StateStore::new(&cfg)), tx);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            super::super::socks5::handle(stream, ctx2).await;
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let r = SocksDatagram::udp_associate(BufStream::new(stream), udp, None).await;
        assert!(r.is_err(), "关闭 UDP 时 UDP ASSOCIATE 应被拒绝（0x07）");
    }
}
