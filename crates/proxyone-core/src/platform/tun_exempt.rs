//! TUN 上游出站豁免：让「本机回环地址上的上游代理」自身的出站流量绕过 TUN。
//!
//! 没有豁免时，本机上游 → TUN → proxyone → 本机上游 会形成环路，瞬间耗尽连接。
//! 做法是在 nftables 的 `output` 链（route 类型）里给上游进程的 socket 打上与
//! proxyone 直连出站相同的 fwmark，由同一张旁路路由表放行：
//! - 上游属于其他用户（典型的 root 系统服务，如 clash-verge-service）：
//!   `meta skuid <uid>`——不需要找到进程，但该用户的全部进程都会绕过 TUN；
//! - 上游与 proxyone 同用户：`socket cgroupv2 level N "<路径>"`。
//!
//! 识别链路：上游端口 → `/proc/net/tcp{,6}` 里的监听 socket（uid、inode）→
//! `/proc/<pid>/fd` → cgroup。监听 socket 的 inode 在上游重启后会变化，据此在
//! 周期刷新里重新识别并整批替换规则（nft 的 cgroupv2 匹配存的是加载时的
//! 数字 id，上游重启后旧规则即失效）。
//!
//! 系统相关的读写都在 Linux 实现里；本文件只放跨平台纯逻辑与状态机。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(target_os = "linux")]
use tokio::sync::watch;

use crate::config::{TunConfig, UpstreamConfig};

#[cfg(target_os = "linux")]
#[path = "tun_exempt_linux.rs"]
pub(crate) mod imp;

/// nftables 表名与链名（固定；TUN 启用时按名字清理上次崩溃留下的残留）。
pub const NFT_TABLE: &str = "proxyone_tun";
pub const NFT_CHAIN: &str = "output";

/// 周期刷新间隔：监听 socket 指纹没变就不扫 `/proc`，开销极小。
const REFRESH: Duration = Duration::from_secs(2);

pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// 一条豁免规则：让某类进程的出站 socket 带上旁路 fwmark。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExemptRule {
    /// cgroup v2 路径（不含前导 `/`）与其层级数。
    Cgroup { level: usize, path: String },
    /// 按 socket 属主 UID 匹配。
    Skuid(u32),
}

impl ExemptRule {
    /// `nft -f` 批处理里的一条 `add rule`。
    pub fn render(&self, fwmark: u32) -> String {
        match self {
            ExemptRule::Cgroup { level, path } => format!(
                "add rule inet {NFT_TABLE} {NFT_CHAIN} socket cgroupv2 level {level} \"{path}\" counter meta mark set {fwmark}"
            ),
            ExemptRule::Skuid(uid) => format!(
                "add rule inet {NFT_TABLE} {NFT_CHAIN} meta skuid {uid} counter meta mark set {fwmark}"
            ),
        }
    }
}

impl std::fmt::Display for ExemptRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExemptRule::Cgroup { path, .. } => write!(f, "cgroup {path}"),
            ExemptRule::Skuid(uid) => write!(f, "用户 {uid} 的全部进程"),
        }
    }
}

/// `/proc/net/tcp{,6}` 里的一个监听 socket。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ListenEntry {
    pub local: IpAddr,
    pub port: u16,
    pub uid: u32,
    pub inode: u64,
}

/// 解析 `/proc/net/tcp` 或 `/proc/net/tcp6` 的文本，只保留 LISTEN（st=0A）行。
pub fn parse_proc_net_tcp(text: &str) -> Vec<ListenEntry> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 || f[3] != "0A" {
            continue;
        }
        let Some((local, port)) = parse_proc_addr(f[1]) else {
            continue;
        };
        let (Ok(uid), Ok(inode)) = (f[7].parse::<u32>(), f[9].parse::<u64>()) else {
            continue;
        };
        out.push(ListenEntry {
            local,
            port,
            uid,
            inode,
        });
    }
    out.dedup();
    out
}

/// `/proc` 的地址形式是 `十六进制地址:十六进制端口`，每 8 位 hex 是一个小端 u32。
fn parse_proc_addr(s: &str) -> Option<(IpAddr, u16)> {
    let (ip, port) = s.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    match ip.len() {
        8 => {
            let b = proc_word(ip)?;
            Some((IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])), port))
        }
        32 => {
            let mut bytes = [0u8; 16];
            for (i, chunk) in ip.as_bytes().chunks(8).enumerate() {
                let txt = std::str::from_utf8(chunk).ok()?;
                bytes[i * 4..i * 4 + 4].copy_from_slice(&proc_word(txt)?);
            }
            Some((IpAddr::V6(Ipv6Addr::from(bytes)), port))
        }
        _ => None,
    }
}

fn proc_word(hex: &str) -> Option<[u8; 4]> {
    Some(u32::from_str_radix(hex, 16).ok()?.to_le_bytes())
}

/// 只关心绑定在未指定地址或回环地址上的监听（上游配置的是回环地址）。
pub fn is_local_bind(ip: &IpAddr) -> bool {
    ip.is_unspecified() || ip.is_loopback()
}

/// 上游地址（`host:port`）是回环地址时返回其端口；远端上游不需要豁免。
pub fn loopback_upstream_port(addr: &str) -> Option<u16> {
    let (host, port) = addr.rsplit_once(':')?;
    let port = port.parse::<u16>().ok()?;
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    loopback.then_some(port)
}

/// 从 `/proc/<pid>/cgroup` 文本取 cgroup v2 路径（`0::/a/b` → `/a/b`）。
pub fn cgroup_v2_path(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.strip_prefix("0::"))
}

/// 把 v2 路径拆成 nft 规则需要的 `(层级数, 相对路径)`；根 cgroup 无法用于匹配。
pub fn cgroup_rule_parts(path: &str) -> Option<(usize, &str)> {
    let rel = path.strip_prefix('/')?;
    if !is_safe_cgroup_path(rel) {
        return None;
    }
    Some((rel.split('/').count(), rel))
}

/// 路径会原样拼进 `nft -f` 的批处理文本，只允许这些字符（防止引号/分号注入）。
pub fn is_safe_cgroup_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.ends_with('/')
        && rel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b'/'))
}

/// 生成 `nft -f` 批处理：建表建链 → 清空链 → 逐条加规则。整批原子生效。
pub fn build_batch(rules: &[ExemptRule], fwmark: u32) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "add table inet {NFT_TABLE}");
    let _ = writeln!(
        s,
        "add chain inet {NFT_TABLE} {NFT_CHAIN} {{ type route hook output priority mangle; policy accept; }}"
    );
    let _ = writeln!(s, "flush chain inet {NFT_TABLE} {NFT_CHAIN}");
    for r in rules {
        let _ = writeln!(s, "{}", r.render(fwmark));
    }
    s
}

/// 统计 `nft -j list chain` 输出里的规则条数。
pub fn count_rules(json: &serde_json::Value) -> Option<usize> {
    let items = json.get("nftables")?.as_array()?;
    Some(items.iter().filter(|i| i.get("rule").is_some()).count())
}

// ---------------- 未豁免登记表：硬性防环路 ----------------

static UNPROTECTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 登记尚无豁免的回环上游地址（配置里的 `host:port` 原文）。
pub fn set_unprotected(addrs: Vec<String>) {
    if let Ok(mut g) = UNPROTECTED.lock() {
        *g = addrs;
    }
}

pub fn clear_unprotected() {
    set_unprotected(Vec::new());
}

/// TUN 激活期间，该上游是否禁止转发/探测（没有豁免的本机回环上游）。
pub fn is_unprotected(addr: &str) -> bool {
    UNPROTECTED
        .lock()
        .map(|g| g.iter().any(|a| a == addr))
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortState {
    Exempted,
    /// 该端口当前没有监听：允许启用 TUN，但登记为未豁免，上游起来后自动补上。
    NotListening,
    /// 在监听却识别不出来：启用阶段直接拒绝启用。
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct PortIdent {
    pub port: u16,
    pub rules: Vec<ExemptRule>,
    pub state: PortState,
}

/// 把监听 socket 归属到豁免规则（纯逻辑，系统读取由调用方注入）。
///
/// - `owners`：监听 socket inode → 属主 pid 列表；
/// - `cgroup_of`：pid → cgroup v2 路径（读不到或不是 v2 返回 `None`）。
pub fn classify(
    entries: &[ListenEntry],
    ports: &[u16],
    owners: &BTreeMap<u64, Vec<u32>>,
    cgroup_of: impl Fn(u32) -> Option<String>,
    my_uid: u32,
    my_pid: u32,
) -> Vec<PortIdent> {
    let mut out = Vec::new();
    for &port in ports {
        let es: Vec<&ListenEntry> = entries.iter().filter(|e| e.port == port).collect();
        if es.is_empty() {
            out.push(PortIdent {
                port,
                rules: Vec::new(),
                state: PortState::NotListening,
            });
            continue;
        }
        let mut rules = BTreeSet::new();
        let mut failed: Option<String> = None;
        for e in &es {
            if e.uid != my_uid {
                rules.insert(ExemptRule::Skuid(e.uid));
                continue;
            }
            match owners.get(&e.inode) {
                Some(pids) if !pids.is_empty() => {
                    for &pid in pids {
                        if pid == my_pid {
                            failed = Some("该端口的监听方是 proxyone 自身".into());
                            continue;
                        }
                        // 兼容原始的 `0::/a/b` 行与已归一化的 `/a/b`
                        let raw = cgroup_of(pid);
                        let parts = raw
                            .as_deref()
                            .map(|p| cgroup_v2_path(p).unwrap_or(p))
                            .and_then(cgroup_rule_parts)
                            .map(|(l, r)| (l, r.to_owned()));
                        match parts {
                            Some((level, path)) => {
                                rules.insert(ExemptRule::Cgroup { level, path });
                            }
                            None => failed = Some("属主进程不在可识别的 cgroup v2 中".into()),
                        }
                    }
                }
                _ => failed = Some("监听 socket 的属主进程未找到（可能无权限读取 /proc）".into()),
            }
        }
        out.push(PortIdent {
            port,
            rules: rules.into_iter().collect(),
            state: match failed {
                Some(e) => PortState::Failed(e),
                None => PortState::Exempted,
            },
        });
    }
    out
}

/// 上游豁免的安装与周期刷新（Linux：nftables 进程打标）。没有回环上游时是
/// 空壳（不碰 nft）。
#[cfg(target_os = "linux")]
pub struct ExemptWatcherLinux {
    fwmark: u32,
    /// 需要豁免的回环上游：`(配置里的地址, 端口)`。
    loopback: Vec<(String, u16)>,
    logger: LogSink,
    inner: Mutex<Inner>,
    active: AtomicBool,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Inner {
    /// 上次装好规则时看到的监听 socket；不变就不重扫 `/proc`。
    applied: Option<Vec<ListenEntry>>,
    last_log: String,
}

#[cfg(target_os = "linux")]
impl ExemptWatcherLinux {
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        cfg: &TunConfig,
        _spec: &crate::platform::tun_routes_spec::TunRouteSpec,
        upstreams: &[UpstreamConfig],
        logger: LogSink,
    ) -> io::Result<Self> {
        let loopback: Vec<(String, u16)> = upstreams
            .iter()
            .filter_map(|u| loopback_upstream_port(&u.addr).map(|p| (u.addr.clone(), p)))
            .collect();
        let w = Self {
            fwmark: cfg.fwmark,
            loopback,
            logger,
            inner: Mutex::new(Inner::default()),
            active: AtomicBool::new(true),
        };
        if w.loopback.is_empty() {
            return Ok(w);
        }
        if !imp::nft_available() {
            // 没有豁免手段就不许开 TUN：本机上游的出站会被 TUN 抓回来形成环路
            return Err(io::Error::other(
                "存在本机回环上游，但系统没有可用的 nft 命令，无法建立上游出站豁免",
            ));
        }
        Ok(w)
    }

    /// 首次识别并安装。严格模式：有端口在监听却识别不出来即失败（拒绝启用）。
    pub fn install(&self) -> io::Result<()> {
        self.refresh(true)
    }

    fn refresh(&self, strict: bool) -> io::Result<()> {
        if self.loopback.is_empty() {
            return Ok(());
        }
        let ports: Vec<u16> = self.loopback.iter().map(|(_, p)| *p).collect();
        let listeners = imp::listeners(&ports)?;
        if self
            .inner
            .lock()
            .is_ok_and(|g| g.applied.as_ref() == Some(&listeners))
        {
            return Ok(());
        }
        let inodes: Vec<u64> = listeners.iter().map(|e| e.inode).collect();
        let idents = classify(
            &listeners,
            &ports,
            &imp::socket_owners(&inodes),
            imp::cgroup_of,
            imp::my_uid(),
            std::process::id(),
        );
        let mut rules: Vec<ExemptRule> = idents
            .iter()
            .flat_map(|i| i.rules.iter().cloned())
            .collect();
        rules.sort();
        rules.dedup();
        let errors: Vec<String> = idents
            .iter()
            .filter_map(|i| match &i.state {
                PortState::Failed(e) => Some(format!("端口 {}：{e}", i.port)),
                _ => None,
            })
            .collect();
        let unprotected: Vec<String> = idents
            .iter()
            .filter(|i| i.state != PortState::Exempted)
            .filter_map(|i| {
                self.loopback
                    .iter()
                    .find(|(_, p)| *p == i.port)
                    .map(|(a, _)| a.clone())
            })
            .collect();

        let apply = if rules.is_empty() {
            imp::clear_table()
        } else {
            imp::apply_batch(&build_batch(&rules, self.fwmark), rules.len())
        };
        match apply {
            Ok(()) => {
                set_unprotected(unprotected);
                if let Ok(mut g) = self.inner.lock() {
                    g.applied = Some(listeners);
                }
            }
            Err(e) => {
                // 旧规则可能已失效（上游刚重启）：装不上新的，就不许引擎向任何回环上游转发
                set_unprotected(self.loopback.iter().map(|(a, _)| a.clone()).collect());
                return Err(e);
            }
        }

        let text = self.describe(&idents);
        let changed = self.inner.lock().map_or(true, |mut g| {
            if g.last_log == text {
                false
            } else {
                g.last_log = text.clone();
                true
            }
        });
        if changed {
            (self.logger)(&format!("[TUN 豁免] {text}"));
        }
        if strict && !errors.is_empty() {
            return Err(io::Error::other(format!(
                "无法识别本机回环上游的出站豁免：{}",
                errors.join("；")
            )));
        }
        Ok(())
    }

    fn describe(&self, idents: &[PortIdent]) -> String {
        let parts: Vec<String> = idents
            .iter()
            .map(|i| {
                let addr = self
                    .loopback
                    .iter()
                    .find(|(_, p)| *p == i.port)
                    .map_or(i.port.to_string(), |(a, _)| a.clone());
                match &i.state {
                    PortState::Exempted => {
                        let rs: Vec<String> = i.rules.iter().map(ToString::to_string).collect();
                        format!("{addr} → {}", rs.join("、"))
                    }
                    PortState::NotListening => {
                        format!("{addr} 未在监听（暂不转发，监听后自动豁免）")
                    }
                    PortState::Failed(_) => format!("{addr} 无法识别（暂不转发）"),
                }
            })
            .collect();
        format!("本机回环上游出站豁免：{}", parts.join("；"))
    }

    /// 周期刷新：上游重启 → 监听 socket 变化 → 重新识别并整批替换规则。
    pub async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        if self.loopback.is_empty() {
            return;
        }
        let mut last_err = String::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(REFRESH) => {}
            }
            if !self.active.load(Ordering::SeqCst) {
                break;
            }
            let w = self.clone();
            let err = match tokio::task::spawn_blocking(move || w.refresh(false)).await {
                Ok(Ok(())) => {
                    last_err.clear();
                    continue;
                }
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            if err != last_err {
                (self.logger)(&format!("[TUN 豁免] 刷新失败：{err}"));
                last_err = err;
            }
        }
    }

    /// TUN 关闭时删除豁免表并清空登记表。
    pub async fn teardown(&self) {
        self.active.store(false, Ordering::SeqCst);
        clear_unprotected();
        if self.loopback.is_empty() {
            return;
        }
        if let Ok(Err(e)) = tokio::task::spawn_blocking(imp::clear_table).await {
            (self.logger)(&format!("[TUN 豁免] 清理 nft 表失败：{e}"));
        }
    }
}

#[cfg(target_os = "linux")]
pub type ExemptWatcher = ExemptWatcherLinux;

// ---------------- Windows：bypass 路由豁免 ----------------

/// Windows 上游豁免：**嗅探**上游进程的节点连接，对其远端 IP（与系统 DNS）
/// 装 `/32 via 原网关` bypass 路由。
///
/// 环路形态：TUN 抓走本机其他进程（回环上游，如 clash/fmclient）的出站 →
/// 送回引擎 → 引擎再转发给该上游 → 环。proxyone 自身的出站已由 egress 绑定
/// 物理口，环只存在于上游进程的流量。Windows 没有按进程打标手段，改从
/// `GetExtendedTcpTable` 嗅探「上游监听端口属主进程的已建立出站远端 IP」=
/// 节点服务器，周期刷新覆盖换节点/换 IP；识别不到（UDP 类节点、未连上）的
/// 上游进 `UNPROTECTED` 禁转发，`tun_watch` 看门狗兜底。
#[cfg(target_os = "windows")]
pub struct ExemptWatcherWindows {
    /// 需要豁免的回环上游：`(配置里的地址, 端口)`。
    loopback: Vec<(String, u16)>,
    /// 路由规格（dev + 原网关）。
    spec: crate::platform::tun_routes_spec::TunRouteSpec,
    logger: LogSink,
    inner: Mutex<WinInner>,
    active: AtomicBool,
}

#[cfg(target_os = "windows")]
#[derive(Default)]
struct WinInner {
    /// 上次装好 bypass 的完整目的集（上游服务器 + 系统 DNS）。
    applied: Option<Vec<Ipv4Addr>>,
}

#[cfg(target_os = "windows")]
impl ExemptWatcherWindows {
    pub fn new(
        _cfg: &TunConfig,
        spec: &crate::platform::tun_routes_spec::TunRouteSpec,
        upstreams: &[UpstreamConfig],
        logger: LogSink,
    ) -> io::Result<Self> {
        let loopback: Vec<(String, u16)> = upstreams
            .iter()
            .filter_map(|u| loopback_upstream_port(&u.addr).map(|p| (u.addr.clone(), p)))
            .collect();
        // Windows 没有按进程打标手段，豁免改走「嗅探」：上游监听端口的属主
        // 进程 → 其已建立出站连接的远端 IP（= 节点服务器）→ 装 /32 bypass
        // 路由。识别不到（未运行 / UDP 类节点）的上游进入 UNPROTECTED 禁转发。
        let w = Self {
            loopback,
            spec: spec.clone(),
            logger,
            inner: Mutex::new(WinInner::default()),
            active: AtomicBool::new(true),
        };
        Ok(w)
    }

    /// 首次识别并安装。解析失败的回环上游进入 `UNPROTECTED` 登记表（禁转发），
    /// 不阻塞启用（上游重启/换 IP 由周期刷新与看门狗兜底）。
    pub async fn install(&self) -> io::Result<()> {
        self.refresh(true).await
    }

    async fn refresh(&self, strict: bool) -> io::Result<()> {
        use crate::engine::egress;
        use crate::platform::tun_peers;

        // 静态 bypass 可能被外部 VPN 客户端在默认路由变化后改写；即使没有
        // 回环上游也必须在每个刷新周期重新主张自有静态路由。
        let static_repaired =
            crate::platform::tun_routes::reassert_static_bypass(&self.spec).await?;
        if static_repaired > 0 {
            (self.logger)(&format!(
                "[TUN 豁免] 已重新主张 {static_repaired} 条被外部改写的静态 bypass 路由"
            ));
        }

        if self.loopback.is_empty() {
            set_unprotected(Vec::new());
            return Ok(());
        }
        let ports: Vec<u16> = self.loopback.iter().map(|(_, p)| *p).collect();
        let listeners = tun_peers::listener_pids(&ports)?;
        let mut upstream_ips: Vec<Ipv4Addr> = Vec::new();
        let mut unprotected: Vec<String> = Vec::new();
        for (addr, port) in &self.loopback {
            let Some(pids) = listeners.get(port) else {
                // 端口无监听：上游未运行，暂不转发（起来后自动豁免）
                unprotected.push(addr.clone());
                continue;
            };
            let mut peers: Vec<Ipv4Addr> = Vec::new();
            for pid in pids {
                peers.extend(tun_peers::pid_established_peers(*pid)?);
            }
            peers.sort();
            peers.dedup();
            if peers.is_empty() {
                // 在监听但没有可识别的节点连接（UDP 类节点 / 尚未连上）：
                // 无法豁免 → 禁转发，防环路（看门狗兜底）
                unprotected.push(addr.clone());
            } else {
                upstream_ips.extend(peers);
            }
        }
        upstream_ips.sort();
        upstream_ips.dedup();

        // 系统 DNS 也旁路：第三方进程自己的解析不能拿到 fake-IP
        let mut targets = upstream_ips.clone();
        targets.extend(egress::system_dns_v4()?);
        targets.sort();
        targets.dedup();

        // 锁内只做判定与交换，路由安装（含 await）在锁外
        let (needs_install, stale) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match &g.applied {
                Some(prev) if *prev == targets => (false, Vec::new()),
                Some(prev) => {
                    // 节点切换：上次有、这次没有的目标必须撤下，否则残留路由累积
                    let stale: Vec<Ipv4Addr> = prev
                        .iter()
                        .copied()
                        .filter(|ip| !targets.contains(ip))
                        .collect();
                    g.applied = Some(targets.clone());
                    (true, stale)
                }
                None => {
                    g.applied = Some(targets.clone());
                    (true, Vec::new())
                }
            }
        };
        let changed = needs_install;
        if needs_install {
            if !stale.is_empty()
                && let Err(e) = crate::platform::tun_routes::remove_bypass(&stale, &self.spec).await
            {
                (self.logger)(&format!("[TUN 豁免] 撤下旧节点 bypass 失败（忽略）：{e}"));
            }
            crate::platform::tun_routes::install_bypass(&targets, &self.spec).await?;
        }
        if changed {
            set_unprotected(unprotected.clone());
            if unprotected.is_empty() {
                (self.logger)(&format!(
                    "[TUN 豁免] bypass 路由就绪：{} 个上游节点连接 + 系统 DNS（嗅探上游进程出站，/32 via 原网关）",
                    upstream_ips.len()
                ));
            } else {
                (self.logger)(&format!(
                    "[TUN 豁免] 已豁免 {} 个上游节点；以下上游节点连接未能识别（暂禁转发，防环路）：{}",
                    upstream_ips.len(),
                    unprotected.join("、")
                ));
            }
        }
        if strict && !unprotected.is_empty() {
            // 首次安装：识别失败不回滚（已识别目标的路由已装好），交由周期刷新兜底
            (self.logger)(&format!(
                "[TUN 豁免] 启用期告警：以下上游暂无法豁免（已禁转发）：{}",
                unprotected.join("、")
            ));
        }
        Ok(())
    }

    /// 周期刷新：重新嗅探上游进程的节点连接，集合变化才重装 bypass（旧节点撤下）。
    /// E3/E4 实测：流量中节点 96% 采样可见、断开 <1ms 消失、新连 ~120ms 跟上，
    /// 2s 周期内必然采到变化。
    pub async fn run(self: Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) {
        if self.loopback.is_empty() && self.spec.bypass_hosts.is_empty() {
            return;
        }
        let mut last_err = String::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(REFRESH) => {}
            }
            if !self.active.load(Ordering::SeqCst) {
                break;
            }
            let w = self.clone();
            let err = match tokio::task::spawn(async move { w.refresh(false).await }).await {
                Ok(Ok(())) => {
                    last_err.clear();
                    continue;
                }
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            if err != last_err {
                (self.logger)(&format!("[TUN 豁免] 刷新失败：{err}"));
                last_err = err;
            }
        }
    }

    /// TUN 关闭时移除 bypass 路由并清空登记表。
    pub async fn teardown(&self) {
        self.active.store(false, Ordering::SeqCst);
        clear_unprotected();
        if self.loopback.is_empty() {
            return;
        }
        let targets = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .applied
            .clone();
        if let Some(ips) = targets
            && let Err(e) = crate::platform::tun_routes::remove_bypass(&ips, &self.spec).await
        {
            (self.logger)(&format!("[TUN 豁免] 清理 bypass 路由失败：{e}"));
        }
    }
}

#[cfg(target_os = "windows")]
pub type ExemptWatcher = ExemptWatcherWindows;

/// TUN 启用前清理上次崩溃留下的豁免表（TUN 已不在，规则只会白白打标）。
///
/// Windows 的豁免是经原网关的 /32 路由：TUN 侧 `/1` 拆分路由随适配器消失，
/// 但 bypass 路由不会。正常关闭由进程内归属账本撤销；进程被强制终止后归属
/// 信息丢失，残留路由会作为已有直连主机路由保留（不阻断联网），不在此清理。
pub fn clear_stale_table() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        imp::clear_table()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(crate) mod imp {
    //! 非 Linux：TUN 不可用，这里只保证跨平台代码能编译。
    use std::collections::BTreeMap;

    use super::ListenEntry;

    fn unsupported() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::Unsupported, "TUN 仅支持 Linux")
    }

    pub fn nft_available() -> bool {
        false
    }
    pub fn listeners(_ports: &[u16]) -> std::io::Result<Vec<ListenEntry>> {
        Err(unsupported())
    }
    pub fn socket_owners(_inodes: &[u64]) -> BTreeMap<u64, Vec<u32>> {
        BTreeMap::new()
    }
    pub fn cgroup_of(_pid: u32) -> Option<String> {
        None
    }
    pub fn my_uid() -> u32 {
        0
    }
    pub fn apply_batch(_text: &str, _expected_rules: usize) -> std::io::Result<()> {
        Err(unsupported())
    }
    pub fn clear_table() -> std::io::Result<()> {
        Err(unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROC: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:22B8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 29186 1 x 100 0 0 10 0\n\
   1: 0100007F:1ED2 0100007F:22B8 01 00000000:00000000 00:00000000 00000000     0        0 20460 1 x 20 4 30 10 -1\n";

    const PROC6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   2: 00000000000000000000000000000000:1ED2 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 20460 1 x 100 0 0 10 0\n";

    fn e(port: u16, uid: u32, inode: u64) -> ListenEntry {
        ListenEntry {
            local: "127.0.0.1".parse().unwrap(),
            port,
            uid,
            inode,
        }
    }

    #[test]
    fn parse_keeps_only_listeners() {
        assert_eq!(parse_proc_net_tcp(PROC), vec![e(8888, 1000, 29186)]);
    }

    #[test]
    fn parse_handles_wildcard_v6() {
        let v = parse_proc_net_tcp(PROC6);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].port, 7890);
        assert_eq!((v[0].uid, v[0].inode), (0, 20460));
        assert_eq!(v[0].local, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        assert!(is_local_bind(&v[0].local));
        assert!(
            parse_proc_addr("00000000000000000000000001000000:0035")
                .unwrap()
                .0
                .is_loopback()
        );
    }

    #[test]
    fn cgroup_paths_become_nft_levels() {
        assert_eq!(
            cgroup_v2_path("12:pids:1\n0::/system.slice/a.service\n"),
            Some("/system.slice/a.service")
        );
        assert_eq!(
            cgroup_rule_parts("/user.slice/user-1000.slice/user@1000.service/app.slice/x.service"),
            Some((
                5,
                "user.slice/user-1000.slice/user@1000.service/app.slice/x.service"
            ))
        );
        // 根 cgroup、v1 行、带引号/空格的路径都不可用于规则
        assert_eq!(cgroup_rule_parts("/"), None);
        assert_eq!(cgroup_v2_path("12:pids:1\n"), None);
        assert!(!is_safe_cgroup_path("a\"b"));
        assert!(!is_safe_cgroup_path("a b;reboot"));
    }

    #[test]
    fn batch_renders_table_chain_and_rules() {
        let rules = vec![
            ExemptRule::Skuid(0),
            ExemptRule::Cgroup {
                level: 2,
                path: "system.slice/a.service".into(),
            },
        ];
        let b = build_batch(&rules, 666);
        assert!(b.starts_with("add table inet proxyone_tun\n"));
        assert!(b.contains("flush chain inet proxyone_tun output\n"));
        assert!(b.contains("meta skuid 0 counter meta mark set 666\n"));
        assert!(b.contains(
            "socket cgroupv2 level 2 \"system.slice/a.service\" counter meta mark set 666\n"
        ));
    }

    #[test]
    fn count_rules_reads_nft_json() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"nftables":[{"metainfo":{"version":"1.1.7"}},{"rule":{"family":"inet","table":"proxyone_tun"}},{"rule":{"family":"inet","table":"proxyone_tun"}}]}"#,
        )
        .unwrap();
        assert_eq!(count_rules(&json), Some(2));
        assert_eq!(count_rules(&serde_json::json!({})), None);
    }

    #[test]
    fn loopback_upstreams_are_detected() {
        assert_eq!(loopback_upstream_port("127.0.0.1:7890"), Some(7890));
        assert_eq!(loopback_upstream_port("localhost:7890"), Some(7890));
        assert_eq!(loopback_upstream_port("[::1]:7890"), Some(7890));
        assert_eq!(loopback_upstream_port("1.2.3.4:7890"), None);
        assert_eq!(loopback_upstream_port("bad"), None);
    }

    #[test]
    fn classify_uses_skuid_for_other_users_and_cgroup_for_own() {
        let entries = vec![
            e(7890, 0, 1),
            e(1080, 1000, 2),
            e(1081, 1000, 3),
            e(9999, 1000, 4),
        ];
        let owners: BTreeMap<u64, Vec<u32>> = [(2, vec![4242]), (3, vec![7])].into_iter().collect();
        let cgroups: BTreeMap<u32, &str> = [
            (4242, "0::/user.slice/app.slice/v2rayn.service"),
            (7, "0::/"),
        ]
        .into_iter()
        .collect();
        let out = classify(
            &entries,
            &[7890, 1080, 1081, 9999, 7777],
            &owners,
            |pid| cgroups.get(&pid).map(|s| s.to_string()),
            1000,
            7,
        );
        let st = |p: u16| out.iter().find(|i| i.port == p).unwrap();
        assert_eq!(st(7890).rules, vec![ExemptRule::Skuid(0)]);
        assert_eq!(
            st(1080).rules,
            vec![ExemptRule::Cgroup {
                level: 3,
                path: "user.slice/app.slice/v2rayn.service".into()
            }]
        );
        // 自己就在这个端口上监听 / 根 cgroup：识别失败
        assert!(matches!(&st(1081).state, PortState::Failed(_)));
        // 同用户但找不到属主：识别失败
        assert!(matches!(&st(9999).state, PortState::Failed(_)));
        assert_eq!(st(7777).state, PortState::NotListening);
    }

    #[test]
    fn unprotected_registry_roundtrip() {
        clear_unprotected();
        assert!(!is_unprotected("127.0.0.1:7890"));
        set_unprotected(vec!["127.0.0.1:7890".into()]);
        assert!(is_unprotected("127.0.0.1:7890"));
        clear_unprotected();
        assert!(!is_unprotected("127.0.0.1:7890"));
    }
}
