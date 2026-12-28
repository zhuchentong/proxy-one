//! 可替换的转发规则表与连接登记表：规则热更新的基础。
//!
//! - [`RuleTable`]：规则与版本号放在同一把锁里，读端一次加锁就能拿到一致的
//!   「规则 + 版本」快照；
//! - [`Verdict`] / [`verdict_of_with_split`]：不建连接的选路结论。连接登记与
//!   「这个域名会走哪条线路」的查询共用这一份判定，顺序与引擎实际选路一致；
//! - [`ConnRegistry`]：登记进行中的连接及其选路结论。规则变化时只取消结论变了的
//!   连接，其余连接不受影响。
//!
//! 竞态上不会漏判：登记连接时在登记表锁内读取当前规则版本，版本已变就立刻重判；
//! 换表发生在登记之前 → 登记时重判，发生在登记之后 → 被换表后的扫描覆盖。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::config::{Config, RouteAction, RouteRule};
use crate::split::SplitMatcher;

#[cfg(test)]
use super::router::effective_rule;
use super::router::{RuleSet, effective_rule_set};

/// 转发规则表：可整体替换，每次替换版本号加一。
///
/// 规则内容与编译索引放在同一个 `RuleSet` 中，快照返回后两者始终一致。
pub struct RuleTable {
    inner: RwLock<(Arc<RuleSet>, u64)>,
}

impl RuleTable {
    /// 建表；初始版本号为 1。
    pub fn new(rules: Vec<RouteRule>) -> Self {
        RuleTable {
            inner: RwLock::new((Arc::new(RuleSet::new(rules)), 1)),
        }
    }

    /// 当前的规则与版本号（两者一定一致）。
    pub fn snapshot(&self) -> (Arc<Vec<RouteRule>>, u64) {
        let guard = self.inner.read().unwrap();
        (guard.0.rules_arc().clone(), guard.1)
    }

    /// 当前规则、已编译索引与版本号；热路径使用这一入口避免重复构建索引。
    pub fn snapshot_set(&self) -> (Arc<RuleSet>, u64) {
        self.inner.read().unwrap().clone()
    }

    /// 换入新规则并递增版本号，返回被换下的旧表。
    /// 新旧内容相同则什么都不做（版本号不变），返回 `None`。
    pub fn replace(&self, rules: Vec<RouteRule>) -> Option<(Arc<Vec<RouteRule>>, u64)> {
        // 先在锁外构建候选规则集；若内容没变则避免无谓的索引编译。
        if self.inner.read().unwrap().0.rules() == rules.as_slice() {
            return None;
        }
        let candidate = Arc::new(RuleSet::new(rules));
        let mut guard = self.inner.write().unwrap();
        if guard.0.rules() == candidate.rules() {
            return None;
        }
        let old = (guard.0.rules_arc().clone(), guard.1);
        guard.1 += 1;
        guard.0 = candidate;
        Some(old)
    }
}

/// 一条连接（或一次查询）的选路结论：只包含决定「走哪条线路」的部分。
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// 命中规则：按规则的动作走；`upstream` 是代理规则指定的上游（空 = 优先级链）。
    /// 不含下标：同一条规则换了位置，线路没变，连接不必断开。
    Rule {
        action: RouteAction,
        upstream: String,
    },
    /// 没有命中规则且没有配置上游。
    Direct,
    /// 没有命中规则：走上游优先级链。
    Chain,
}

/// 按 `rules` 判定 `host:port` 的选路结论，不建连接。
/// 顺序与引擎实际选路一致：动作未知的规则视同未命中。
#[cfg(test)]
pub fn verdict_of(rules: &[RouteRule], cfg: &Config, host: &str, port: u16) -> Verdict {
    verdict_of_with_split(rules, cfg, None, host, port)
}

/// 按当前自动分流快照判定选路结论：自动代理映射为 `Chain`，自动直连映射为 `Direct`。
#[cfg(test)]
pub fn verdict_of_with_split(
    rules: &[RouteRule],
    cfg: &Config,
    split: Option<&SplitMatcher>,
    host: &str,
    port: u16,
) -> Verdict {
    let matched = effective_rule(rules, host, port).map(|(_, rule)| rule);
    verdict_with_rule(matched, cfg, split, host)
}

/// 使用已编译索引版本的 [`verdict_of_with_split`]，供连接登记与规则重扫使用。
pub(crate) fn verdict_of_set_with_split(
    rules: &RuleSet,
    cfg: &Config,
    split: Option<&SplitMatcher>,
    host: &str,
    port: u16,
) -> Verdict {
    let matched = effective_rule_set(rules, host, port).map(|(_, rule)| rule);
    verdict_with_rule(matched, cfg, split, host)
}

fn verdict_with_rule(
    rule: Option<&RouteRule>,
    cfg: &Config,
    split: Option<&SplitMatcher>,
    host: &str,
) -> Verdict {
    if let Some(rule) = rule {
        return Verdict::Rule {
            action: rule.action,
            upstream: rule.upstream.clone(),
        };
    }
    if cfg.upstreams.is_empty() {
        return Verdict::Direct;
    }
    if cfg.split_routing.enabled
        && let Some(split) = split
        && let Some(decision) = split.decide(host)
    {
        return match decision.action {
            RouteAction::Direct => Verdict::Direct,
            RouteAction::Proxy => Verdict::Chain,
            RouteAction::Cf | RouteAction::Unknown => Verdict::Chain,
        };
    }
    Verdict::Chain
}

/// 进行中的连接登记表：按连接 id 分片，降低注册/注销/规则扫描的锁竞争。
const CONN_SHARDS: usize = 16;

pub struct ConnRegistry {
    shards: [Mutex<HashMap<u64, ConnEntry>>; CONN_SHARDS],
    next_id: AtomicU64,
}

struct ConnEntry {
    host: String,
    port: u16,
    verdict: Verdict,
    /// 登记时（或最近一次扫描后）对应的规则版本。
    version: u64,
    /// 置位即取消这条连接。
    cancel: watch::Sender<bool>,
}

impl ConnRegistry {
    pub fn new() -> Self {
        ConnRegistry {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
        }
    }

    fn shard_of(id: u64) -> usize {
        (id as usize) & (CONN_SHARDS - 1)
    }

    /// 登记一条连接。`recorded_version` 是选路时看到的规则版本；登记时规则已经
    /// 换过的话就按当前规则重判，结论不同则这条连接一登记就被取消。
    #[cfg(test)]
    pub fn register(
        self: &Arc<Self>,
        rules: &RuleTable,
        cfg: &Config,
        host: &str,
        port: u16,
        verdict: Verdict,
        recorded_version: u64,
    ) -> ConnGuard {
        self.register_with_split(rules, cfg, None, host, port, verdict, recorded_version)
    }

    /// 与 `register` 相同，但重判时使用给定的自动分流快照。
    #[allow(clippy::too_many_arguments)]
    pub fn register_with_split(
        self: &Arc<Self>,
        rules: &RuleTable,
        cfg: &Config,
        split: Option<&SplitMatcher>,
        host: &str,
        port: u16,
        verdict: Verdict,
        recorded_version: u64,
    ) -> ConnGuard {
        let (cancel, rx) = watch::channel(false);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let shard = Self::shard_of(id);
        // 锁内读当前规则：这之后发生的换表都会被换表后的扫描看到。
        let mut entries = self.shards[shard].lock().unwrap();
        let (current, version) = rules.snapshot_set();
        let verdict = if recorded_version == version {
            verdict
        } else {
            let now = verdict_of_set_with_split(&current, cfg, split, host, port);
            if now != verdict {
                let _ = cancel.send(true);
            }
            now
        };
        entries.insert(
            id,
            ConnEntry {
                host: host.to_string(),
                port,
                verdict,
                version,
                cancel,
            },
        );
        ConnGuard {
            registry: Arc::clone(self),
            shard,
            id,
            rx,
        }
    }

    /// 规则变化后重新判定已登记的连接：版本已是当前的跳过；结论变了的取消，
    /// 没变的把记录更新到当前版本。返回取消的连接数。
    #[cfg(test)]
    pub fn rescan(&self, rules: &RuleTable, cfg: &Config) -> usize {
        self.rescan_with_split(rules, cfg, None)
    }

    /// 规则变化后重新判定；自动分流判定使用给定的最新快照。
    pub fn rescan_with_split(
        &self,
        rules: &RuleTable,
        cfg: &Config,
        split: Option<&SplitMatcher>,
    ) -> usize {
        let (current, version) = rules.snapshot_set();
        let mut cancelled = 0;
        for shard in &self.shards {
            let mut entries = shard.lock().unwrap();
            for entry in entries.values_mut() {
                // 版本单调：并发 rescan 时不允许用较旧版本覆盖较新记录。
                if entry.version >= version {
                    continue;
                }
                let now = verdict_of_set_with_split(&current, cfg, split, &entry.host, entry.port);
                entry.version = version;
                if now != entry.verdict {
                    entry.verdict = now;
                    let _ = entry.cancel.send(true);
                    cancelled += 1;
                }
            }
        }
        cancelled
    }

    #[cfg(test)]
    fn total_len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().unwrap().len())
            .sum()
    }
}

impl Default for ConnRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 一条已登记连接的凭证：丢弃时撤销登记；规则变化后可通过它得知连接被取消。
pub struct ConnGuard {
    registry: Arc<ConnRegistry>,
    shard: usize,
    id: u64,
    rx: watch::Receiver<bool>,
}

impl ConnGuard {
    /// 这条连接是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// 等待这条连接被取消；已经取消的立即返回。
    /// 用 `watch` 保存取消标志，取消先于等待发生也不会丢。
    pub async fn cancelled(&mut self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            if self.rx.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.registry.shards[self.shard]
            .lock()
            .unwrap()
            .remove(&self.id);
    }
}

/// 在两端之间双向转发，直到任一端关闭，或这条连接因规则变化被取消。
/// 返回（客户端 → 上游字节数，上游 → 客户端字节数）；被取消时返回 `Ok((0, 0))`。
pub async fn relay<A, B>(
    guard: &mut ConnGuard,
    client: &mut A,
    up: &mut B,
) -> std::io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    tokio::select! {
        res = tokio::io::copy_bidirectional(client, up) => res,
        _ = guard.cancelled() => Ok((0, 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RouteAction, UpstreamConfig, UpstreamKind};
    use crate::engine::{EngineHandle, Phase};
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn rule_to(port: u16, action: RouteAction) -> RouteRule {
        RouteRule {
            host: "127.0.0.1".into(),
            port: Some(port),
            action,
            ..RouteRule::default()
        }
    }

    fn rule_for(host: &str, port: u16, action: RouteAction) -> RouteRule {
        RouteRule {
            host: host.into(),
            port: Some(port),
            action,
            ..RouteRule::default()
        }
    }

    #[test]
    fn table_bumps_version_only_when_rules_actually_change() {
        let table = RuleTable::new(vec![rule_for("a.test", 1, RouteAction::Direct)]);
        assert_eq!(table.snapshot().1, 1);
        assert!(
            table
                .replace(vec![rule_for("a.test", 1, RouteAction::Direct)])
                .is_none()
        );
        assert_eq!(table.snapshot().1, 1);
        let old = table.replace(vec![rule_for("a.test", 1, RouteAction::Proxy)]);
        assert!(old.is_some());
        let (rules, version) = table.snapshot();
        assert_eq!(version, 2);
        assert_eq!(rules[0].action, RouteAction::Proxy);
    }

    #[test]
    fn verdict_follows_the_engine_routing_order() {
        let mut cfg = Config::default();
        cfg.routes.clear();
        let rules = vec![
            rule_for("a.test", 1, RouteAction::Direct),
            rule_for("b.test", 1, RouteAction::Proxy),
            rule_for("u.test", 1, RouteAction::Unknown),
            rule_for("off.test", 1, RouteAction::Direct),
        ];
        let off = vec![
            rules[0].clone(),
            rules[1].clone(),
            rules[2].clone(),
            RouteRule {
                enabled: false,
                ..rules[3].clone()
            },
        ];

        // 与「这个域名走哪条线路」的查询结论逐一对应
        for (table, host) in [
            (&rules, "a.test"),
            (&rules, "b.test"),
            (&rules, "u.test"),
            (&rules, "other.test"),
            (&off, "off.test"),
            (&off, "sub.off.test"),
        ] {
            let plan = super::super::router::plan_route_with(table, &cfg, host, 1);
            let verdict = verdict_of(table, &cfg, host, 1);
            match (&plan, &verdict) {
                (
                    super::super::router::RoutePlan::Rule { action, .. },
                    Verdict::Rule { action: a, .. },
                ) => assert_eq!(action, a, "{host}"),
                (super::super::router::RoutePlan::DirectWithoutRule, Verdict::Direct) => {}
                (super::super::router::RoutePlan::Chain, Verdict::Chain) => {}
                (
                    super::super::router::RoutePlan::Split { action, .. },
                    Verdict::Direct | Verdict::Chain,
                ) => {
                    let expected = if *action == RouteAction::Direct {
                        Verdict::Direct
                    } else {
                        Verdict::Chain
                    };
                    assert_eq!(verdict, expected, "{host}");
                }
                other => panic!("{host}: {other:?}"),
            }
        }

        // 没有命中规则：零上游 → 直连，否则上游链
        assert_eq!(verdict_of(&rules, &cfg, "other.test", 1), Verdict::Chain);
        cfg.upstreams.clear();
        assert_eq!(verdict_of(&rules, &cfg, "other.test", 1), Verdict::Direct);

        // 结论只看决定线路的字段：规则换个位置、改测试路径，结论不变
        let before = verdict_of(&rules, &cfg, "b.test", 1);
        let moved = vec![rules[1].clone(), rules[0].clone()];
        assert_eq!(verdict_of(&moved, &cfg, "b.test", 1), before);
        let mut edited = rules[1].clone();
        edited.test_path = "/index.html".into();
        assert_eq!(
            verdict_of(&[edited], &cfg, "b.test", 1),
            Verdict::Rule {
                action: RouteAction::Proxy,
                upstream: String::new()
            }
        );
        // 指定了另一条上游才算线路变化
        let mut other = rules[1].clone();
        other.upstream = "x".into();
        assert_ne!(verdict_of(&[other], &cfg, "b.test", 1), before);
    }

    /// 测试用上下文：规则匹配之外的判定（上游）与 `cfg` 一致。
    fn chain_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.routes.clear();
        cfg
    }

    #[tokio::test]
    async fn registering_after_a_rule_change_re_judges_right_away() {
        let rules = Arc::new(RuleTable::new(vec![rule_for(
            "a.test",
            1,
            RouteAction::Direct,
        )]));
        let cfg = chain_cfg();
        let registry = Arc::new(ConnRegistry::new());

        // 选路时看到的是版本 1；登记之前规则已经换成了代理
        let (snapshot, version) = rules.snapshot();
        let stale = verdict_of(&snapshot, &cfg, "a.test", 1);
        assert!(
            rules
                .replace(vec![rule_for("a.test", 1, RouteAction::Proxy)])
                .is_some()
        );

        let mut changed = registry.register(&rules, &cfg, "a.test", 1, stale, version);
        assert!(changed.is_cancelled());
        // 取消先于等待发生：等待立即返回而不是挂住
        assert!(
            tokio::time::timeout(Duration::from_secs(1), changed.cancelled())
                .await
                .is_ok()
        );

        // 线路没变（例如只是挪了位置）的连接不受影响
        let mut same = registry.register(
            &rules,
            &cfg,
            "a.test",
            1,
            Verdict::Rule {
                action: RouteAction::Proxy,
                upstream: String::new(),
            },
            version,
        );
        assert!(!same.is_cancelled());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), same.cancelled())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rescan_cuts_only_connections_whose_verdict_changed() {
        let rules = Arc::new(RuleTable::new(vec![
            rule_for("a.test", 1, RouteAction::Direct),
            rule_for("b.test", 1, RouteAction::Direct),
        ]));
        let cfg = chain_cfg();
        let registry = Arc::new(ConnRegistry::new());
        let (_, version) = rules.snapshot();
        let direct = Verdict::Rule {
            action: RouteAction::Direct,
            upstream: String::new(),
        };
        let keep = registry.register(&rules, &cfg, "a.test", 1, direct.clone(), version);
        let cut = registry.register(&rules, &cfg, "b.test", 1, direct.clone(), version);
        let no_rule = registry.register(&rules, &cfg, "c.test", 2, Verdict::Chain, version);

        // b 改成代理；a 不变
        rules.replace(vec![
            rule_for("a.test", 1, RouteAction::Direct),
            rule_for("b.test", 1, RouteAction::Proxy),
        ]);
        assert_eq!(registry.rescan(&rules, &cfg), 1);
        assert!(cut.is_cancelled());
        assert!(!keep.is_cancelled());
        assert!(!no_rule.is_cancelled());

        // 已对齐到当前版本的连接不会被重复取消
        assert_eq!(registry.rescan(&rules, &cfg), 0);
        assert_eq!(registry.total_len(), 3);

        // 再次变化：这次轮到 a
        rules.replace(vec![
            rule_for("a.test", 1, RouteAction::Cf),
            rule_for("b.test", 1, RouteAction::Proxy),
        ]);
        assert_eq!(registry.rescan(&rules, &cfg), 1);
        assert!(keep.is_cancelled());
        assert!(!no_rule.is_cancelled());

        // 丢弃凭证即撤销登记
        drop(keep);
        drop(cut);
        drop(no_rule);
        assert_eq!(registry.total_len(), 0);
    }

    /// 测试用配置：不碰磁盘与外网——监听临时端口、健康检查指向关闭的本机端口。
    fn engine_config(upstream: Option<String>) -> Config {
        let mut cfg = Config::default();
        cfg.general.listen = "127.0.0.1:0".into();
        cfg.routes.clear();
        cfg.general.forward_log = false;
        cfg.health.test_url = "http://127.0.0.1:9/".into();
        cfg.health.interval_secs = 3600;
        cfg.health.timeout_secs = 1;
        cfg.cf_pool.enabled = false;
        cfg.update.auto_check = false;
        cfg.upstreams.clear();
        if let Some(addr) = upstream {
            cfg.upstreams.push(UpstreamConfig {
                name: "t".into(),
                addr,
                kind: UpstreamKind::Http,
                priority: 1,
                username: None,
                password: None,
                enabled: true,
            });
        }
        cfg
    }

    async fn serve_echo(listener: TcpListener) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let (mut rd, mut wr) = stream.into_split();
                let _ = tokio::io::copy(&mut rd, &mut wr).await;
            });
        }
    }

    /// 最小 HTTP 上游：只处理 CONNECT——连上目标后回 200 并对拷；统计指向
    /// `target` 的隧道数。
    async fn serve_connect_proxy(listener: TcpListener, target: String, tunnels: Arc<AtomicUsize>) {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let target = target.clone();
            let tunnels = tunnels.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                loop {
                    let Ok(byte) = stream.read_u8().await else {
                        return;
                    };
                    head.push(byte);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                    if head.len() > 16 * 1024 {
                        return;
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let Some(dest) = head
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("CONNECT "))
                    .and_then(|rest| rest.split_whitespace().next())
                else {
                    return;
                };
                let Ok(mut up) = TcpStream::connect(dest).await else {
                    return;
                };
                if stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                if dest == target {
                    tunnels.fetch_add(1, Ordering::SeqCst);
                }
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut up).await;
            });
        }
    }

    /// 等引擎进入运行状态，返回它实际监听的地址。
    async fn wait_listening(engine: &EngineHandle) -> SocketAddr {
        for _ in 0..250 {
            let snap = engine.snapshot();
            if snap.phase == Phase::Running
                && let Ok(addr) = snap.listen.parse::<SocketAddr>()
            {
                return addr;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("引擎没有进入运行状态: {:?}", engine.snapshot().phase);
    }

    /// 经引擎 CONNECT 到 `port`，返回已收到 200 应答的连接。
    async fn connect_via(engine: SocketAddr, port: u16) -> TcpStream {
        let mut stream = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(engine))
            .await
            .expect("监听端口始终可连")
            .expect("监听端口始终可连");
        stream
            .write_all(
                format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("写入 CONNECT 请求");
        let mut head = Vec::new();
        loop {
            let byte = tokio::time::timeout(Duration::from_secs(3), stream.read_u8())
                .await
                .expect("及时收到 CONNECT 应答")
                .expect("读取 CONNECT 应答");
            head.push(byte);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        assert!(
            head.starts_with(b"HTTP/1.1 200"),
            "CONNECT 应答: {}",
            String::from_utf8_lossy(&head)
        );
        stream
    }

    async fn round_trip(stream: &mut TcpStream, tag: &str) {
        let text = format!("{tag}\n");
        tokio::time::timeout(Duration::from_secs(3), async {
            stream.write_all(text.as_bytes()).await.expect("写入");
            let mut echoed = vec![0u8; text.len()];
            stream.read_exact(&mut echoed).await.expect("读回回显");
            assert_eq!(String::from_utf8_lossy(&echoed), text);
        })
        .await
        .expect("回显不应超时");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rule_change_cuts_only_the_connections_whose_route_changed() {
        let echo_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_a = echo_a.local_addr().unwrap().port();
        let port_b = echo_b.local_addr().unwrap().port();
        tokio::spawn(serve_echo(echo_a));
        tokio::spawn(serve_echo(echo_b));

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap().to_string();
        let tunnels = Arc::new(AtomicUsize::new(0));
        let target_b = format!("127.0.0.1:{port_b}");
        tokio::spawn(serve_connect_proxy(proxy, target_b, tunnels.clone()));

        // a 走直连规则，b 走代理规则（经上面的最小上游）
        let mut cfg = engine_config(Some(proxy_addr));
        cfg.routes = vec![
            rule_to(port_a, RouteAction::Direct),
            rule_to(port_b, RouteAction::Proxy),
        ];
        let mut engine = EngineHandle::new(&cfg);
        engine.start(cfg);
        let listen = wait_listening(&engine).await;

        let mut conn_a = connect_via(listen, port_a).await;
        let mut conn_b = connect_via(listen, port_b).await;
        round_trip(&mut conn_a, "a-1").await;
        round_trip(&mut conn_b, "b-1").await;
        assert_eq!(tunnels.load(Ordering::SeqCst), 1);

        // 只把 b 的规则改成直连：不重启引擎
        let rules = vec![
            rule_to(port_a, RouteAction::Direct),
            rule_to(port_b, RouteAction::Direct),
        ];
        let (engine, cut) = tokio::task::spawn_blocking(move || {
            let cut = engine.set_rules(rules);
            (engine, cut)
        })
        .await
        .unwrap();
        assert_eq!(cut, Some(1), "只应断开 b 这一条连接");

        // 受影响的连接被断开
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(3), conn_b.read(&mut buf))
            .await
            .expect("b 连接应及时被断开")
            .expect("b 连接被断开表现为对端关闭");
        assert_eq!(n, 0);

        // 另一条连接的数据不中断
        round_trip(&mut conn_a, "a-2").await;

        // 新连接按新规则走：b 直连，不再经过上游
        let mut conn_b2 = connect_via(listen, port_b).await;
        round_trip(&mut conn_b2, "b-2").await;
        assert_eq!(tunnels.load(Ordering::SeqCst), 1, "新连接不应再经过上游");

        // a 的规则没变：再建一条 a 连接，命中次数在原有基础上累加
        drop(connect_via(listen, port_a).await);

        // 监听没有重启过：规则表与实际选路一致，日志只多一行
        let snap = engine.snapshot();
        assert_eq!(snap.phase, Phase::Running);
        assert_eq!(snap.listen, listen.to_string());
        let updates = snap
            .logs
            .iter()
            .filter(|entry| entry.msg.contains("转发规则已更新"))
            .count();
        assert_eq!(updates, 1);
        // 命中统计：内容没变的规则保留，变了的清零后重新计数
        assert_eq!(snap.rules.len(), 2);
        assert_eq!(
            snap.rules[0].hits, 2,
            "a 规则没变：原有的 1 次保留，新连接累加为 2"
        );
        assert_eq!(snap.rules[1].hits, 1, "b 规则变了，只计新连接");

        // 内容相同的规则再提交一次：不算更新，也不记日志
        let again = tokio::task::spawn_blocking(move || {
            let cut = engine.set_rules(vec![
                rule_to(port_a, RouteAction::Direct),
                rule_to(port_b, RouteAction::Direct),
            ]);
            (engine, cut)
        })
        .await
        .unwrap();
        let (mut engine, cut) = again;
        assert_eq!(cut, Some(0));
        round_trip(&mut conn_a, "a-3").await;
        round_trip(&mut conn_b2, "b-3").await;
        let updates = engine
            .snapshot()
            .logs
            .iter()
            .filter(|entry| entry.msg.contains("转发规则已更新"))
            .count();
        assert_eq!(updates, 1);

        engine.stop();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn apply_config_hot_updates_rules_but_restarts_for_anything_else() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = echo.local_addr().unwrap().port();
        tokio::spawn(serve_echo(echo));

        let mut cfg = engine_config(None);
        cfg.routes = vec![rule_to(port, RouteAction::Direct)];
        let mut engine = EngineHandle::new(&cfg);
        engine.start(cfg.clone());
        let listen = wait_listening(&engine).await;
        let mut conn = connect_via(listen, port).await;
        round_trip(&mut conn, "1").await;

        // 只改规则：不重启，路由结果没变的在途连接不断
        let mut next = cfg.clone();
        next.routes.push(rule_to(port + 1, RouteAction::Direct));
        let old = cfg.clone();
        let applied = next.clone();
        let (e, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = engine.apply_config(&old, &next, true);
            (engine, outcome)
        })
        .await
        .unwrap();
        let mut engine = e;
        assert_eq!(outcome, (false, true));
        round_trip(&mut conn, "2").await;
        assert_eq!(engine.snapshot().listen, listen.to_string(), "监听没有重启");

        // 规则以外的字段变了：重启引擎，在途连接随之断开
        let mut next2 = applied.clone();
        next2.general.forward_log = true;
        let running = next2.clone();
        let (e, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = engine.apply_config(&applied, &next2, true);
            (engine, outcome)
        })
        .await
        .unwrap();
        let mut engine = e;
        assert_eq!(outcome, (true, false));
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(3), conn.read(&mut buf))
            .await
            .expect("重启后旧连接应及时被断开")
            .expect("旧连接被断开表现为对端关闭");
        assert_eq!(n, 0);
        wait_listening(&engine).await;

        // 引擎没在运行：不动引擎，等下次启动时自然用新配置
        let stopped = tokio::task::spawn_blocking(move || {
            engine.stop();
            let outcome = engine.apply_config(&running, &cfg, true);
            (engine, outcome)
        })
        .await
        .unwrap();
        let (engine, outcome) = stopped;
        assert_eq!(outcome, (false, false));
        assert!(!engine.is_running());
    }

    /// 只有上游的启停标记变了：拨运行时开关，不重启——监听不变、在途连接不断。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn apply_config_toggles_upstream_switches_without_restart() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = echo.local_addr().unwrap().port();
        tokio::spawn(serve_echo(echo));

        // 带一个上游（探测会失败，但本测试只走直连规则，不经上游）
        let mut cfg = engine_config(Some("127.0.0.1:9".into()));
        cfg.routes = vec![rule_to(port, RouteAction::Direct)];
        let mut engine = EngineHandle::new(&cfg);
        engine.start(cfg.clone());
        let listen = wait_listening(&engine).await;
        let mut conn = connect_via(listen, port).await;
        round_trip(&mut conn, "1").await;

        let mut off = cfg.clone();
        assert!(!off.upstreams.is_empty());
        for u in &mut off.upstreams {
            u.enabled = false;
        }
        let old = cfg.clone();
        let disabled_cfg = off.clone();
        let (e, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = engine.apply_config(&old, &off, true);
            (engine, outcome)
        })
        .await
        .unwrap();
        let mut engine = e;
        assert_eq!(outcome, (false, true));
        assert_eq!(engine.snapshot().listen, listen.to_string(), "监听没有重启");
        round_trip(&mut conn, "2").await;
        let snap = engine.snapshot();
        assert!(
            snap.upstreams.iter().all(|u| u.disabled),
            "快照立刻反映停用状态"
        );
        assert!(
            snap.logs
                .iter()
                .any(|entry| entry.msg.contains("全部上游已停用")),
            "{:?}",
            snap.logs.iter().map(|l| &l.msg).collect::<Vec<_>>()
        );

        // 重新启用：同样不重启
        let (e, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = engine.apply_config(&disabled_cfg, &cfg, true);
            (engine, outcome)
        })
        .await
        .unwrap();
        let mut engine = e;
        assert_eq!(outcome, (false, true));
        assert_eq!(engine.snapshot().listen, listen.to_string());
        assert!(!engine.snapshot().upstreams.iter().any(|u| u.disabled));
        round_trip(&mut conn, "3").await;

        drop(conn);
        engine.stop();
    }
}
