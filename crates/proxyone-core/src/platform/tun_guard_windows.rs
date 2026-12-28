//! 上游进程出站拦截（Windows TUN 防环路的源头治理）。
//!
//! Windows 没有按进程打标的手段（Linux 走 cgroup），上游客户端（clash/fmclient）
//! 自己的出站只要目的地尚未豁免就会被 TUN 捕获；引擎若再把它转回该上游，
//! 上游会再次拨号同一目标，形成「回声」环路——单条连接 1 秒内放大到数百次，
//! 拖垮上游（本机端口 10048）后看门狗关闭 TUN。周期嗅探按目的地逐个补豁免，
//! 永远慢一拍；而且环路不限于节点：上游按自己的规则直连的任何目标都会成环。
//!
//! 这里补上「按进程识别」：一条 TUN 流进入引擎时，发起方套接字已经存在于系统
//! 连接表（`connect()` 即创建，状态多为 `SYN_SENT`），其「远端 = 该流的目的地、
//! 属主 = 进程 PID」。属主正是监听回环上游端口的进程，这条流就是上游进程自己的
//! 出站——与 Linux 的 cgroup 豁免是同一个判定——改为绑定物理网卡直连，并立即给
//! 该目的地补 `/32` bypass 路由，后续连接由内核直接绕过 TUN。
//!
//! 判定只对 IPv4 字面量目标有效：域名形式（fake-IP 还原）在连接表里对不上，
//! 交给重复率告警与看门狗兜底。
//!
//! fake-IP 池内的字面目标是例外：它是过期的 virtual DNS 映射，不是上游进程的
//! 真实出站，永不拦截、永不豁免（引擎在选路之前就拒绝这类连接）。

use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::tun_exempt::ExemptWatcher;
use super::tun_peers::{self, ConnRow};

/// 负例的记忆时长：同一目的地随后的流不再查表（正常应用的并发连接多在同一
/// 瞬间建立）。环路的每一轮都会新建套接字并重新查表，超过这个窗口必然重查。
const NEGATIVE_TTL: Duration = Duration::from_millis(25);
/// 负例记忆表上限，防止端口扫描把表撑大。
const NEGATIVE_MAX: usize = 4096;
/// 重复率告警登记的强制直连时长。
const FORCE_DIRECT_TTL: Duration = Duration::from_secs(600);
/// 连接表快照的复用窗口：同一瞬间涌入的多个新目的地共用一次查询。上游进程的
/// 套接字在本流到达前就已存在，这点陈旧度只会让漏网的环路多跑一两轮。
const SNAPSHOT_TTL: Duration = Duration::from_millis(2);

/// 「目的地为 `(ip, port)` 的流」的发起方判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// 发起方是上游进程。
    Upstream,
    /// 有进程连向该目的地，但都不在给定的上游 PID 集合里。
    Foreign,
    /// 当前没有套接字连向该目的地。
    Unknown,
}

/// 纯逻辑：连接表里「远端 = `(ip, port)`」的套接字，其属主是否为上游进程。
fn classify(rows: &[ConnRow], ip: Ipv4Addr, port: u16, pids: &BTreeSet<u32>) -> Verdict {
    let mut any = false;
    for r in rows {
        if r.remote != ip || r.remote_port != port {
            continue;
        }
        if pids.contains(&r.pid) {
            return Verdict::Upstream;
        }
        any = true;
    }
    if any {
        Verdict::Foreign
    } else {
        Verdict::Unknown
    }
}

/// 负例短期记忆：`目的地 → 判定时刻`。
#[derive(Default)]
struct NegMem {
    entries: HashMap<(Ipv4Addr, u16), Instant>,
}

impl NegMem {
    fn is_fresh(&self, key: (Ipv4Addr, u16), now: Instant) -> bool {
        self.entries
            .get(&key)
            .is_some_and(|at| now.duration_since(*at) < NEGATIVE_TTL)
    }

    fn remember(&mut self, key: (Ipv4Addr, u16), now: Instant) {
        if self.entries.len() >= NEGATIVE_MAX {
            self.entries
                .retain(|_, at| now.duration_since(*at) < NEGATIVE_TTL);
            if self.entries.len() >= NEGATIVE_MAX {
                self.entries.clear();
            }
        }
        self.entries.insert(key, now);
    }
}

/// 重复率告警登记的强制直连目标：`host:port` → 失效时刻。
#[derive(Default)]
struct ForceDirect {
    entries: HashMap<String, Instant>,
}

impl ForceDirect {
    fn is_forced(&self, key: &str, now: Instant) -> bool {
        self.entries.get(key).is_some_and(|until| now < *until)
    }

    /// 登记；返回是否为新增（调用方据此只记录一次日志）。
    fn remember(&mut self, key: &str, now: Instant) -> bool {
        if self.is_forced(key, now) {
            return false;
        }
        self.entries.retain(|_, until| now < *until);
        self.entries.insert(key.to_owned(), now + FORCE_DIRECT_TTL);
        true
    }
}

struct Guard {
    /// 回环上游监听端口（配置里的全部本机上游）。
    ports: Vec<u16>,
    watcher: Arc<ExemptWatcher>,
    /// 上游监听进程 PID：周期刷新同步；「有进程连向该目的地但不在集合里」时
    /// 按需重查（上游刚重启换了 PID）。
    pids: BTreeSet<u32>,
    /// 本会话已判定为上游出站的目的地；命中后不再查表。
    exempt: BTreeSet<Ipv4Addr>,
    negative: NegMem,
    forced: ForceDirect,
}

/// TUN 会话期间为 `Some`：路由生效前登记、撤路由前注销。
static GUARD: Mutex<Option<Guard>> = Mutex::new(None);

fn with_guard<T>(f: impl FnOnce(&mut Guard) -> T) -> Option<T> {
    GUARD.lock().ok().and_then(|mut g| g.as_mut().map(f))
}

/// [`with_guard`] 的「不关心返回值」版本。
fn touch_guard(f: impl FnOnce(&mut Guard)) {
    let _ = with_guard(f);
}

/// TUN 路由生效之前登记本会话的上游与豁免器。
pub(super) fn arm(ports: Vec<u16>, watcher: Arc<ExemptWatcher>) {
    if ports.is_empty() {
        return;
    }
    if let Ok(mut g) = GUARD.lock() {
        *g = Some(Guard {
            ports,
            watcher,
            pids: BTreeSet::new(),
            exempt: BTreeSet::new(),
            negative: NegMem::default(),
            forced: ForceDirect::default(),
        });
    }
}

/// TUN 关闭、撤路由之前注销。
pub(super) fn disarm() {
    if let Ok(mut g) = GUARD.lock() {
        *g = None;
    }
}

/// 周期刷新同步最新的上游监听进程集合。
pub(super) fn set_upstream_pids(pids: BTreeSet<u32>) {
    touch_guard(|g| g.pids = pids);
}

/// 该流是否源自上游进程。命中时已顺手安排即时豁免。
fn is_upstream_egress(ip: Ipv4Addr, port: u16) -> bool {
    // 回环目的地不经 TUN；上游进程在回环上只有被代理端连入的已接受套接字，
    // 其远端是 `127.0.0.1:<临时端口>`，不应被当成出站
    if ip.is_loopback() {
        return false;
    }
    let now = Instant::now();
    let ports = {
        let Ok(mut guard) = GUARD.lock() else {
            return false;
        };
        let Some(g) = guard.as_mut() else {
            return false;
        };
        // fake-IP 池内的目的地不是任何进程的真实出站：它是应用缓存的 virtual DNS
        // 映射（已过期）被转给了上游，上游进程才去连它。旁路一个 fake-IP 等于把
        // 它对应的域名送进黑洞，所以不拦截、不豁免，也不让既有记忆命中。
        if g.watcher.is_fake_ip(&ip) {
            return false;
        }
        if g.exempt.contains(&ip) {
            return true;
        }
        if g.negative.is_fresh((ip, port), now) {
            return false;
        }
        g.ports.clone()
    };
    // 查表不持锁；未命中就即时取一次，保证环路的第一跳能对上发起方套接字
    let Some((rows, fresh)) = fetch_rows() else {
        return false;
    };
    let mut pids = with_guard(|g| g.pids.clone()).unwrap_or_default();
    let mut verdict = classify(&rows, ip, port, &pids);
    if verdict == Verdict::Foreign {
        // 有进程连向该目的地但不在已知集合：可能只是别的应用恰好访问同一目标，
        // 也可能是上游刚重启换了 PID——重查一次监听表即可区分。
        if let Ok(listeners) = tun_peers::listener_pids(&ports) {
            pids = listeners.values().flatten().copied().collect();
            set_upstream_pids(pids.clone());
            verdict = classify(&rows, ip, port, &pids);
        }
    }
    if verdict == Verdict::Upstream {
        remember_exempt(ip);
        true
    } else {
        // 复用的快照可能看不到刚建的套接字：这种情况不留负例记忆，下一条流重判
        if fresh {
            touch_guard(|g| g.negative.remember((ip, port), Instant::now()));
        }
        false
    }
}

/// 连接表快照：`(取表时刻, 行)`。
static SNAPSHOT: Mutex<Option<(Instant, Arc<Vec<ConnRow>>)>> = Mutex::new(None);

/// 取连接表，返回 `(行, 是否为本次新取)`。
///
/// 实测 800 行的表一次约 1.3ms；一个页面瞬间打开几十个新 IP 时共用一次查询。
fn fetch_rows() -> Option<(Arc<Vec<ConnRow>>, bool)> {
    let now = Instant::now();
    if let Ok(g) = SNAPSHOT.lock()
        && let Some((at, rows)) = g.as_ref()
        && now.saturating_duration_since(*at) <= SNAPSHOT_TTL
    {
        return Some((rows.clone(), false));
    }
    let rows = Arc::new(tun_peers::connection_rows().ok()?);
    if let Ok(mut g) = SNAPSHOT.lock() {
        *g = Some((Instant::now(), rows.clone()));
    }
    Some((rows, true))
}

fn remember_exempt(ip: Ipv4Addr) {
    let Some(watcher) = with_guard(|g| {
        g.exempt.insert(ip);
        g.watcher.clone()
    }) else {
        return;
    };
    // 路由安装不阻塞本条流：它本次已按直连处理
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move { watcher.exempt_now(ip).await });
    }
}

/// 这条经 TUN 进来的流是否必须绕开上游（由引擎绑定物理网卡直连拨出）。
///
/// 仅 `host` 为 IPv4 字面量时可判定。
pub fn intercept(host: &str, port: u16) -> bool {
    let Ok(ip) = host.parse::<Ipv4Addr>() else {
        return false;
    };
    let forced = with_guard(|g| {
        let key = format!("{host}:{port}");
        g.forced.is_forced(&key, Instant::now())
    });
    if forced == Some(true) {
        return true;
    }
    is_upstream_egress(ip, port)
}

/// 重复率告警：同一目标 1 秒内被反复请求。
///
/// 只有确认重复请求确实源自上游进程，才把该目标降级为直连——多线程下载等正常
/// 业务同样会对同一 `host:port` 高频并发，仅凭重复率降级会让被墙站点走直连而
/// 失败。域名目标无法核对发起方，不自动降级。
pub fn on_repeat(host: &str, port: u16, limit: u32) {
    let Ok(ip) = host.parse::<Ipv4Addr>() else {
        return;
    };
    let key = format!("{host}:{port}");
    let now = Instant::now();
    if with_guard(|g| g.forced.is_forced(&key, now)) != Some(false) {
        return;
    }
    if !is_upstream_egress(ip, port) {
        return;
    }
    let fresh = with_guard(|g| g.forced.remember(&key, Instant::now()));
    if fresh == Some(true) {
        touch_guard(|g| {
            g.watcher.log(&format!(
                "[TUN 豁免] 环路特征：{key} 1 秒内重复 {limit} 次以上且源自上游进程 → 该目标改为直连并豁免"
            ))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(remote: [u8; 4], port: u16, pid: u32) -> ConnRow {
        ConnRow {
            local: Ipv4Addr::new(10, 0, 0, 33),
            local_port: 40000,
            remote: Ipv4Addr::from(remote),
            remote_port: port,
            pid,
        }
    }

    fn pids(list: &[u32]) -> BTreeSet<u32> {
        list.iter().copied().collect()
    }

    const NODE: [u8; 4] = [54, 150, 132, 246];
    const UPSTREAM: u32 = 30160;

    #[test]
    fn upstream_owner_among_candidates_wins_even_with_other_apps_on_same_target() {
        let ip = Ipv4Addr::from(NODE);
        let rows = [
            row(NODE, 14501, 4242),
            row(NODE, 14501, UPSTREAM),
            row([10, 0, 0, 33], 53, UPSTREAM),
        ];
        assert_eq!(
            classify(&rows, ip, 14501, &pids(&[UPSTREAM])),
            Verdict::Upstream
        );
    }

    #[test]
    fn other_apps_or_no_socket_is_not_upstream() {
        let ip = Ipv4Addr::from(NODE);
        // 真机回归：浏览器与上游同时访问同一 ip:443 时不能误判为「上游出站」
        let rows = [row(NODE, 443, 4242), row(NODE, 443, 7777)];
        assert_eq!(
            classify(&rows, ip, 443, &pids(&[UPSTREAM])),
            Verdict::Foreign
        );
        // 端口不同 / 没有任何套接字
        assert_eq!(
            classify(&rows, ip, 14501, &pids(&[UPSTREAM])),
            Verdict::Unknown
        );
        assert_eq!(classify(&[], ip, 443, &pids(&[UPSTREAM])), Verdict::Unknown);
        // 上游进程的套接字连向别的目标
        assert_eq!(
            classify(&[row(NODE, 14501, UPSTREAM)], ip, 443, &pids(&[UPSTREAM])),
            Verdict::Unknown
        );
    }

    #[test]
    fn negative_memo_expires() {
        let mut mem = NegMem::default();
        let key = (Ipv4Addr::from(NODE), 443);
        let now = Instant::now();
        assert!(!mem.is_fresh(key, now));
        mem.remember(key, now);
        assert!(mem.is_fresh(key, now + Duration::from_millis(10)));
        assert!(!mem.is_fresh(key, now + NEGATIVE_TTL + Duration::from_millis(1)));
    }

    #[test]
    fn negative_memo_is_capped() {
        let mut mem = NegMem::default();
        let now = Instant::now();
        let ip = Ipv4Addr::new(1, 2, 3, 4);
        for port in 0..NEGATIVE_MAX as u16 {
            mem.remember((ip, port), now);
        }
        assert_eq!(mem.entries.len(), NEGATIVE_MAX);
        // 超限且都未过期：整表让位，不留无界增长的入口
        mem.remember((ip, NEGATIVE_MAX as u16), now);
        assert_eq!(mem.entries.len(), 1);
    }

    #[test]
    fn force_direct_expires_and_reports_first_registration_only() {
        let mut forced = ForceDirect::default();
        let now = Instant::now();
        assert!(!forced.is_forced("a:443", now));
        assert!(forced.remember("a:443", now));
        assert!(!forced.remember("a:443", now));
        assert!(forced.is_forced("a:443", now + FORCE_DIRECT_TTL - Duration::from_millis(1)));
        assert!(!forced.is_forced("a:443", now + FORCE_DIRECT_TTL));
    }

    /// 用本机真实的上游进程核对整条识别链（监听表 → 连接表 → 判定）。只读：
    /// 单元测试没有运行时句柄，命中的目的地不会触发补路由。
    /// `cargo test -p proxyone-core live_upstream_flows_are_recognised -- --ignored --nocapture`
    #[test]
    #[ignore = "读取本机真实 TCP 表"]
    fn live_upstream_flows_are_recognised() {
        use crate::config::{TunConfig, UpstreamConfig};
        use crate::platform::tun_routes_spec::TunRouteSpec;

        let ports: Vec<u16> = vec![7890, 8890];
        let upstreams: Vec<UpstreamConfig> = ports
            .iter()
            .map(|p| {
                toml::from_str(&format!(
                    "name = \"t{p}\"\naddr = \"127.0.0.1:{p}\"\npriority = 0\n"
                ))
                .expect("upstream config")
            })
            .collect();
        let spec = TunRouteSpec {
            tun_name: "t".into(),
            gateway: Ipv4Addr::UNSPECIFIED,
            dev: "t".into(),
            fwmark: 0,
            table: 0,
            bypass_hosts: Vec::new(),
            bypass_prefixes: Vec::new(),
            auto_bypass_direct: false,
            prio: 0,
            onlink_prefix: 0,
            fake_ip_pool: "198.18.0.0/15".parse().unwrap(),
        };
        let watcher = Arc::new(
            ExemptWatcher::new(
                &TunConfig::default(),
                &spec,
                &upstreams,
                Arc::new(|_: &str| {}),
            )
            .expect("watcher"),
        );
        arm(ports.clone(), watcher);

        let listeners = tun_peers::listener_pids(&ports).expect("listener table");
        let pids: BTreeSet<u32> = listeners.values().flatten().copied().collect();
        println!("监听 {ports:?} 的进程：{listeners:?}");
        set_upstream_pids(pids.clone());

        let rows = tun_peers::connection_rows().expect("connections table");
        let egress: BTreeSet<(Ipv4Addr, u16)> = rows
            .iter()
            .filter(|r| pids.contains(&r.pid) && !r.remote.is_loopback())
            // fake-IP 池内的目的地不是任何进程的真实出站，不算上游出站
            .filter(|r| !spec.is_fake_ip(&r.remote))
            .map(|r| (r.remote, r.remote_port))
            .collect();
        let targets: BTreeSet<(Ipv4Addr, u16)> = rows
            .iter()
            .filter(|r| !r.remote.is_loopback())
            .map(|r| (r.remote, r.remote_port))
            .collect();
        let t0 = Instant::now();
        let mut mismatch = Vec::new();
        for (ip, port) in &targets {
            // 命中后按 IP 记忆，且目标按 (IP, 端口) 升序核对：本 IP 上不大于当前端口
            // 处已有上游进程的套接字时，这里同样判为上游出站
            let got = is_upstream_egress(*ip, *port);
            let expected = egress.iter().any(|(eip, eport)| eip == ip && eport <= port);
            if got != expected {
                mismatch.push((ip, port, got));
            }
        }
        let elapsed = t0.elapsed();
        disarm();
        println!(
            "连接表 {} 行；监听进程 {} 个；上游出站目的地 {} 个（非私网 {} 个）；核对 {} 个目的地用时 {elapsed:?}",
            rows.len(),
            pids.len(),
            egress.len(),
            egress.iter().filter(|(ip, _)| !ip.is_private()).count(),
            targets.len(),
        );
        for (ip, port) in &egress {
            println!("  上游出站 → {ip}:{port}");
        }
        assert!(mismatch.is_empty(), "判定与连接表不符：{mismatch:?}");
    }
}
