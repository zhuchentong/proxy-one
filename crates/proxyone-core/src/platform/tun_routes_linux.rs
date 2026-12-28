//! TUN 路由管理（Linux rtnetlink 薄胶水）。
//!
//! `apply` 安装项（顺序）：
//! 1. TUN 设备 up；
//! 2. 拆分默认路由 `0.0.0.0/1 + 128.0.0.0/1` → dev TUN（main 表）——绑定设备，
//!    设备删除即失效，这是 fail-open 的内核保证（kill -9 实证）；
//! 3. fwmark 规则：**显式 `RuleAction::ToTable`**。rtnetlink 默认 `Unspec` 会被
//!    内核解释为 `none`（查表结果废弃）导致打标流量全部路由失败——spike
//!    两次断线事故的根因，此处绝不省略；
//! 4. 旁路表 default via 原网关（克隆原默认路由）；
//! 旁路：显式 bypass（main 快照 + 最长前缀匹配，命中则复制到旁路表；未命中则
//! main+旁路表各装 via 原网关）与自动同步（main 表中非物理出口的单播子网路由
//! 复制到旁路表），由 [`sync_bypass_initial`] / [`sync_bypass_once`] 与
//! [`BYPASS_LEDGER`] 账本维护；[`revert`] 只删除本程序自有项。
//!
//! 幂等与残留：路由 `add().replace()`；规则先 del（忽略错误）再 add。fwmark
//! 规则/旁路表基础项**不随设备消失**（进程 kill -9 后残留），每次 apply
//! 的幂等写即隐式清理；`revert` 显式逆序删除，全部忽略错误（设备可能已消失）。
//!
//! [`preflight`] 是安装之前的前置检查（只读）：别的 TUN / VPN 已接管默认流量时
//! 拒绝启用，判据见 [`crate::platform::tun_conflict`]。

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use futures::TryStreamExt;
use rtnetlink::LinkUnspec;
use rtnetlink::packet_route::AddressFamily;
use rtnetlink::packet_route::route::{
    RouteAddress, RouteAttribute, RouteMessage, RouteProtocol, RouteScope, RouteType,
};
use rtnetlink::packet_route::rule::{RuleAction, RuleAttribute, RuleMessage};

use crate::config::TunConfig;
use crate::platform::tun_conflict::{self, RuleBrief, Snapshot, Verdict};
use crate::platform::tun_routes_spec::{RULE_PRIO, TunRouteSpec, cidrs_overlap};

/// rtnetlink::Error → io::Error（本模块统一 io 语义）。
async fn ex(
    f: impl std::future::Future<Output = std::result::Result<(), rtnetlink::Error>>,
) -> std::io::Result<()> {
    f.await.map_err(ex_err)
}

fn ex_err(e: rtnetlink::Error) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

async fn find_link(handle: &rtnetlink::Handle, name: &str) -> std::io::Result<u32> {
    let mut links = handle.link().get().match_name(name.to_string()).execute();
    match links.try_next().await {
        Ok(Some(l)) => Ok(l.header.index),
        Ok(None) => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("链路 {name} 不存在"),
        )),
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}

fn route_msg(_spec: &TunRouteSpec, dst: Ipv4Addr, plen: u8, oif: u32) -> RouteMessage {
    rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
        .destination_prefix(dst, plen)
        .output_interface(oif)
        .build()
}

/// gw 所在 on-link 网络地址（如 192.168.10.0）。
fn gw_net(spec: &TunRouteSpec) -> std::net::Ipv4Addr {
    let o = u32::from(spec.gateway);
    let mask = if spec.onlink_prefix == 0 {
        0
    } else {
        u32::MAX << (32 - spec.onlink_prefix)
    };
    Ipv4Addr::from(o & mask)
}

/// table 内 default 出接口路由（无 via）。
fn default_dev_route_msg(spec: &TunRouteSpec, dev_idx: u32) -> RouteMessage {
    rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
        .output_interface(dev_idx)
        .table_id(spec.table)
        .build()
}

fn rule_msg(spec: &TunRouteSpec) -> RuleMessage {
    let mut m = RuleMessage::default();
    m.header.family = AddressFamily::Inet;
    m.header.action = RuleAction::ToTable;
    m.attributes.push(RuleAttribute::FwMark(spec.fwmark));
    m.attributes.push(RuleAttribute::Priority(spec.prio));
    m.attributes.push(RuleAttribute::Table(spec.table));
    m
}

fn mask_ip(ip: Ipv4Addr, plen: u8) -> Ipv4Addr {
    if plen == 0 {
        return Ipv4Addr::UNSPECIFIED;
    }
    if plen >= 32 {
        return ip;
    }
    let mask = u32::MAX << (32 - plen);
    Ipv4Addr::from(u32::from(ip) & mask)
}

/// 旁路/复制到策略表使用的 IPv4 路由条目（保留 dump 返回的转发属性）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteEntry {
    dst: Ipv4Addr,
    plen: u8,
    gateway: Option<Ipv4Addr>,
    oif: Option<u32>,
    scope: RouteScope,
    metric: u32,
    prefsrc: Option<Ipv4Addr>,
    kind: RouteType,
    multipath: bool,
}

impl RouteEntry {
    fn key(&self) -> (Ipv4Addr, u8) {
        (self.dst, self.plen)
    }

    fn fmt_brief(&self) -> String {
        format!("{}/{}", self.dst, self.plen)
    }

    fn from_message(m: &RouteMessage) -> Self {
        let mut e = RouteEntry {
            dst: Ipv4Addr::UNSPECIFIED,
            plen: m.header.destination_prefix_length,
            gateway: None,
            oif: None,
            scope: m.header.scope,
            metric: 0,
            prefsrc: None,
            kind: m.header.kind,
            multipath: false,
        };
        for a in &m.attributes {
            match a {
                RouteAttribute::Destination(RouteAddress::Inet(ip)) => e.dst = *ip,
                RouteAttribute::Gateway(RouteAddress::Inet(ip)) => e.gateway = Some(*ip),
                RouteAttribute::PrefSource(RouteAddress::Inet(ip)) => e.prefsrc = Some(*ip),
                RouteAttribute::Oif(idx) => e.oif = Some(*idx),
                RouteAttribute::Priority(metric) => e.metric = *metric,
                RouteAttribute::MultiPath(_) => e.multipath = true,
                _ => {}
            }
        }
        e.dst = mask_ip(e.dst, e.plen);
        e
    }
}

/// 路由条目 → 指定表的 netlink 写报文（保留 scope/metric/prefsrc/gateway/oif）。
fn entry_msg(e: &RouteEntry, table: u32) -> RouteMessage {
    let mut msg = RouteMessage::default();
    msg.header.address_family = AddressFamily::Inet;
    msg.header.destination_prefix_length = e.plen;
    msg.header.protocol = RouteProtocol::Static;
    msg.header.scope = e.scope;
    msg.header.kind = e.kind;
    if table <= u32::from(u8::MAX) {
        msg.header.table = table as u8;
    } else {
        msg.header.table = 254;
        msg.attributes.push(RouteAttribute::Table(table));
    }
    if e.plen > 0 || e.dst != Ipv4Addr::UNSPECIFIED {
        msg.attributes
            .push(RouteAttribute::Destination(RouteAddress::Inet(e.dst)));
    }
    if let Some(gw) = e.gateway {
        msg.attributes
            .push(RouteAttribute::Gateway(RouteAddress::Inet(gw)));
    }
    if let Some(oif) = e.oif {
        msg.attributes.push(RouteAttribute::Oif(oif));
    }
    if e.metric != 0 {
        msg.attributes.push(RouteAttribute::Priority(e.metric));
    }
    if let Some(src) = e.prefsrc {
        msg.attributes
            .push(RouteAttribute::PrefSource(RouteAddress::Inet(src)));
    }
    msg
}

/// 旁路表基础项（default via 原网关 / on-link 网段），不归 bypass 账本所有。
fn is_base_route(e: &RouteEntry, spec: &TunRouteSpec, dev_idx: u32) -> bool {
    if e.kind != RouteType::Unicast || e.multipath || e.oif != Some(dev_idx) || e.metric != 0 {
        return false;
    }
    if e.plen == 0 && e.gateway == Some(spec.gateway) {
        return true;
    }
    e.plen == spec.onlink_prefix
        && e.dst == gw_net(spec)
        && e.gateway.is_none()
        && e.prefsrc.is_none()
}

fn route_covers(route: &RouteEntry, target: Ipv4Addr) -> bool {
    route.plen <= 32 && (route.plen == 0 || mask_ip(target, route.plen) == route.dst)
}

/// main 表中覆盖 target 的最具体路由（最长前缀优先，其次最小 metric，再次
/// 非单播/多路径优先以便识别冲突）。
fn best_match(routes: &[RouteEntry], target: Ipv4Addr) -> Option<&RouteEntry> {
    let mut best: Option<&RouteEntry> = None;
    for r in routes {
        if !route_covers(r, target) {
            continue;
        }
        let rank = |e: &RouteEntry| {
            (
                e.plen,
                std::cmp::Reverse(e.metric),
                e.kind != RouteType::Unicast || e.multipath,
            )
        };
        if best.map(|b| rank(r) > rank(b)).unwrap_or(true) {
            best = Some(r);
        }
    }
    best
}

fn push_unique_key(list: &mut Vec<RouteEntry>, entry: RouteEntry) -> bool {
    if list.iter().any(|e| e.key() == entry.key()) {
        false
    } else {
        list.push(entry);
        true
    }
}

/// 旧语义：显式旁路未命中 main 子网路由时，在 main 与旁路表各装
/// `prefix via 原网关 dev 物理出口`。
fn legacy_bypass_entry(prefix: cidr::Ipv4Cidr, spec: &TunRouteSpec, dev_idx: u32) -> RouteEntry {
    RouteEntry {
        dst: prefix.first_address(),
        plen: prefix.network_length(),
        gateway: Some(spec.gateway),
        oif: Some(dev_idx),
        scope: RouteScope::Universe,
        metric: 0,
        prefsrc: None,
        kind: RouteType::Unicast,
        multipath: false,
    }
}

fn is_orphan_fingerprint(
    e: &RouteEntry,
    main_routes: &[RouteEntry],
    spec: &TunRouteSpec,
    dev_idx: u32,
) -> bool {
    if main_routes.iter().any(|m| m == e) {
        return true;
    }
    spec.bypass_prefixes.iter().any(|p| {
        p.first_address() == e.dst
            && p.network_length() == e.plen
            && e.gateway == Some(spec.gateway)
            && e.oif == Some(dev_idx)
            && e.kind == RouteType::Unicast
            && !e.multipath
    })
}

#[derive(Debug, Default)]
struct BypassPlan {
    /// 需要由本程序在 main 表拥有的旧语义路由。
    main: Vec<RouteEntry>,
    /// 需要写入旁路表的路由（显式复制/旧语义 + 自动同步）。
    table: Vec<RouteEntry>,
    warnings: Vec<String>,
    /// 显式旁路中因命中非单播/不可用路由而拒绝的前缀：自动同步不与它们相交。
    conflict_prefixes: Vec<cidr::Ipv4Cidr>,
}

/// 纯逻辑规划：显式 bypass 按 main 快照做 LPM；`auto_bypass_direct` 时把 main
/// 表中非物理出口/TUN 的单播子网路由复制到旁路表。
fn plan_bypass(
    main: &[RouteEntry],
    spec: &TunRouteSpec,
    dev_idx: u32,
    tun_idx: Option<u32>,
) -> BypassPlan {
    let mut plan = BypassPlan::default();
    // 本程序旧语义装在 main 的路由不是上游源路由：LPM 必须忽略它们，
    // 否则 wg 接口短暂 down 后留下的 /32 via 物理网关会永久遮蔽恢复后的 wg 网段路由。
    let legacy_forms: Vec<RouteEntry> = spec
        .bypass_prefixes
        .iter()
        .map(|p| legacy_bypass_entry(*p, spec, dev_idx))
        .collect();
    let main_for_lpm: Vec<RouteEntry> = main
        .iter()
        .filter(|r| !legacy_forms.contains(r))
        .cloned()
        .collect();
    for prefix in &spec.bypass_prefixes {
        let plen = prefix.network_length();
        let target = prefix.first_address();
        if plen == 0 || plen > 32 {
            plan.warnings
                .push(format!("显式旁路 {prefix} 前缀长度不受支持，已跳过"));
            continue;
        }
        if cidrs_overlap(*prefix, spec.fake_ip_pool) {
            plan.warnings.push(format!(
                "显式旁路 {prefix} 与 fake-IP 池 {} 相交，已跳过",
                spec.fake_ip_pool
            ));
            continue;
        }
        match best_match(&main_for_lpm, target) {
            Some(m) if m.kind != RouteType::Unicast || m.multipath => {
                plan.warnings.push(format!(
                    "显式旁路 {prefix} 命中的 main 路由 {} 为非单播/多路径路由（{:?}），拒绝覆盖并跳过",
                    m.fmt_brief(),
                    m.kind
                ));
                plan.conflict_prefixes.push(*prefix);
            }
            Some(m) if m.plen > 1 => {
                let Ok(mcidr) = cidr::Ipv4Cidr::new(m.dst, m.plen) else {
                    plan.warnings.push(format!(
                        "显式旁路 {prefix} 命中的 main 路由 {} 前缀非法，已跳过",
                        m.fmt_brief()
                    ));
                    plan.conflict_prefixes.push(*prefix);
                    continue;
                };
                if cidrs_overlap(mcidr, spec.fake_ip_pool) {
                    plan.warnings.push(format!(
                        "显式旁路 {prefix} 命中的 main 路由 {} 与 fake-IP 池 {} 相交，拒绝走物理旁路并跳过",
                        m.fmt_brief(),
                        spec.fake_ip_pool
                    ));
                    plan.conflict_prefixes.push(*prefix);
                    continue;
                }
                if m.oif.is_none() || m.oif == tun_idx {
                    plan.warnings.push(format!(
                        "显式旁路 {prefix} 命中的 main 路由 {} 出口不可用（指向 TUN 或无出口），拒绝复制并跳过",
                        m.fmt_brief()
                    ));
                    plan.conflict_prefixes.push(*prefix);
                    continue;
                }
                if is_base_route(m, spec, dev_idx) {
                    continue;
                }
                push_unique_key(&mut plan.table, m.clone());
            }
            _ => {
                let legacy = legacy_bypass_entry(*prefix, spec, dev_idx);
                if is_base_route(&legacy, spec, dev_idx) {
                    continue;
                }
                push_unique_key(&mut plan.main, legacy.clone());
                push_unique_key(&mut plan.table, legacy);
            }
        }
    }

    if spec.auto_bypass_direct {
        let mut best: BTreeMap<(Ipv4Addr, u8), &RouteEntry> = BTreeMap::new();
        for r in main {
            if r.kind != RouteType::Unicast
                || r.multipath
                || r.plen <= 1
                || r.plen > 32
                || is_base_route(r, spec, dev_idx)
            {
                continue;
            }
            let Some(oif) = r.oif else {
                continue;
            };
            if oif == dev_idx || Some(oif) == tun_idx {
                continue;
            }
            let Ok(cidr) = cidr::Ipv4Cidr::new(r.dst, r.plen) else {
                continue;
            };
            if cidrs_overlap(cidr, spec.fake_ip_pool) {
                continue;
            }
            if plan
                .conflict_prefixes
                .iter()
                .any(|c| cidrs_overlap(*c, cidr))
            {
                continue;
            }
            match best.get(&r.key()) {
                Some(prev) if prev.metric <= r.metric => {}
                _ => {
                    best.insert(r.key(), r);
                }
            }
        }
        for (_, r) in best {
            if plan.table.iter().any(|t| t.key() == r.key()) {
                continue;
            }
            plan.table.push(r.clone());
        }
    }
    plan
}

/// 由本程序安装并需在关闭时清理的路由账本（按表区分）。
#[derive(Debug, Default, Clone)]
struct BypassLedger {
    main: Vec<RouteEntry>,
    table: Vec<RouteEntry>,
}

static BYPASS_LEDGER: Mutex<BypassLedger> = Mutex::new(BypassLedger {
    main: Vec::new(),
    table: Vec::new(),
});
static BYPASS_GENERATION: AtomicU64 = AtomicU64::new(0);
static BYPASS_ENABLED: AtomicBool = AtomicBool::new(false);

fn ledger_lock() -> std::sync::MutexGuard<'static, BypassLedger> {
    BYPASS_LEDGER.lock().unwrap_or_else(|e| e.into_inner())
}

/// 串行化旁路同步与卸载（同一时刻只允许一个 netlink 变更序列）。
fn bypass_op_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn begin_bypass_session() -> u64 {
    let generation = BYPASS_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    BYPASS_ENABLED.store(true, Ordering::SeqCst);
    generation
}

fn end_bypass_session() {
    BYPASS_ENABLED.store(false, Ordering::SeqCst);
    BYPASS_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// 当前旁路会话代号；watcher 启动时记录，代号变化后旧 tick 不再写入。
pub fn bypass_generation() -> u64 {
    BYPASS_GENERATION.load(Ordering::SeqCst)
}

/// 一次旁路同步的结果与告警，供日志输出。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub added: usize,
    pub removed: usize,
    pub warnings: Vec<String>,
}

impl SyncReport {
    pub fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.warnings.is_empty()
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.added > 0 {
            parts.push(format!("新增 {} 条路由", self.added));
        }
        if self.removed > 0 {
            parts.push(format!("移除 {} 条路由", self.removed));
        }
        parts.extend(self.warnings.iter().cloned());
        if parts.is_empty() {
            String::new()
        } else {
            format!("[TUN 旁路] {}", parts.join("；"))
        }
    }
}

async fn dump_routes(handle: &rtnetlink::Handle, table: u32) -> std::io::Result<Vec<RouteEntry>> {
    let msgs = collect(handle.route().get(table_msg(table)).execute()).await?;
    Ok(msgs.iter().map(RouteEntry::from_message).collect())
}

async fn sync_locked(spec: &TunRouteSpec) -> SyncReport {
    let (conn, handle, _) = match rtnetlink::new_connection_with_strict_check() {
        Ok(v) => v,
        Err(e) => {
            return SyncReport {
                warnings: vec![format!("创建 netlink 连接失败：{e}")],
                ..Default::default()
            };
        }
    };
    tokio::spawn(conn);
    let dev_idx = match find_link(&handle, &spec.dev).await {
        Ok(idx) => idx,
        Err(e) => {
            return SyncReport {
                warnings: vec![format!("查找物理出口 {} 失败：{e}", spec.dev)],
                ..Default::default()
            };
        }
    };
    let tun_idx = find_link(&handle, &spec.tun_name).await.ok();
    let main_routes = match dump_routes(&handle, 254).await {
        Ok(r) => r,
        Err(e) => {
            return SyncReport {
                warnings: vec![format!("读取 main 路由表失败：{e}")],
                ..Default::default()
            };
        }
    };
    let table_routes = match dump_routes(&handle, spec.table).await {
        Ok(r) => r,
        Err(e) => {
            return SyncReport {
                warnings: vec![format!("读取旁路表 {} 失败：{e}", spec.table)],
                ..Default::default()
            };
        }
    };

    let plan = plan_bypass(&main_routes, spec, dev_idx, tun_idx);
    let mut report = SyncReport {
        added: 0,
        removed: 0,
        warnings: plan.warnings.clone(),
    };
    let ledger = ledger_lock().clone();

    // ---- main：只维护旧语义显式路由，绝不覆盖非等价现有路由 ----
    let mut final_main: Vec<RouteEntry> = Vec::new();
    for old in &ledger.main {
        if !plan.main.iter().any(|e| e == old)
            && handle
                .route()
                .del(entry_msg(old, 254))
                .execute()
                .await
                .is_ok()
        {
            report.removed += 1;
        }
    }
    // 旧版本遗留/上一会话残留的旧语义 main 路由：当前 LPM 已不需要时清理
    let legacy_forms: Vec<RouteEntry> = spec
        .bypass_prefixes
        .iter()
        .map(|p| legacy_bypass_entry(*p, spec, dev_idx))
        .collect();
    for r in &main_routes {
        if legacy_forms.contains(r)
            && !plan.main.iter().any(|e| e == r)
            && !final_main.contains(r)
            && handle
                .route()
                .del(entry_msg(r, 254))
                .execute()
                .await
                .is_ok()
        {
            report.removed += 1;
        }
    }
    for entry in &plan.main {
        if main_routes.iter().any(|r| r == entry) {
            if !final_main.contains(entry) {
                final_main.push(entry.clone());
            }
        } else if ledger.main.iter().any(|o| o == entry) {
            match handle
                .route()
                .add(entry_msg(entry, 254))
                .replace()
                .execute()
                .await
            {
                Ok(()) => {
                    final_main.push(entry.clone());
                    report.added += 1;
                }
                Err(e) => report
                    .warnings
                    .push(format!("恢复 main 路由 {} 失败：{e}", entry.fmt_brief())),
            }
        } else {
            match handle.route().add(entry_msg(entry, 254)).execute().await {
                Ok(()) => {
                    final_main.push(entry.clone());
                    report.added += 1;
                }
                Err(e) => report.warnings.push(format!(
                    "安装 main 路由 {} 失败（不覆盖现有路由）：{e}",
                    entry.fmt_brief()
                )),
            }
        }
    }

    // ---- 旁路表：清理账本失效项与自有指纹残留，再幂等写入规划项 ----
    let mut to_remove: Vec<RouteEntry> = Vec::new();
    for old in &ledger.table {
        if !plan.table.iter().any(|p| p == old) && !to_remove.contains(old) {
            to_remove.push(old.clone());
        }
    }
    for e in &table_routes {
        if is_base_route(e, spec, dev_idx)
            || plan.table.iter().any(|p| p == e)
            || ledger.table.iter().any(|o| o == e)
            || to_remove.contains(e)
        {
            continue;
        }
        if is_orphan_fingerprint(e, &main_routes, spec, dev_idx) {
            to_remove.push(e.clone());
        } else {
            report.warnings.push(format!(
                "旁路表 {} 存在非本程序安装的路由 {}，保持不动",
                spec.table,
                e.fmt_brief()
            ));
        }
    }
    for old in &to_remove {
        let existed = table_routes.iter().any(|r| r == old);
        let deleted = handle
            .route()
            .del(entry_msg(old, spec.table))
            .execute()
            .await
            .is_ok();
        if existed {
            if deleted {
                report.removed += 1;
            }
        } else if ledger.table.iter().any(|o| o == old) {
            // 账本项已在外部消失（如源接口 down 时内核连带清理），仍计一次移除
            report.removed += 1;
        }
    }
    let remaining: Vec<&RouteEntry> = table_routes
        .iter()
        .filter(|r| !to_remove.contains(r))
        .collect();
    let mut final_table: Vec<RouteEntry> = Vec::new();
    for entry in &plan.table {
        if is_base_route(entry, spec, dev_idx) {
            continue;
        }
        match remaining.iter().find(|r| r.key() == entry.key()).copied() {
            Some(existing) if existing == entry => {
                if !final_table.contains(entry) {
                    final_table.push(entry.clone());
                }
            }
            Some(existing) => {
                let replace_ok = ledger.table.contains(existing)
                    || is_orphan_fingerprint(existing, &main_routes, spec, dev_idx);
                if !replace_ok {
                    report.warnings.push(format!(
                        "旁路表 {} 中 {} 已存在其它路由（网关/出口不同），拒绝覆盖并跳过",
                        spec.table,
                        entry.fmt_brief()
                    ));
                    continue;
                }
                match handle
                    .route()
                    .add(entry_msg(entry, spec.table))
                    .replace()
                    .execute()
                    .await
                {
                    Ok(()) => {
                        final_table.push(entry.clone());
                        report.added += 1;
                    }
                    Err(e) => report.warnings.push(format!(
                        "更新旁路表 {} 路由 {} 失败：{e}",
                        spec.table,
                        entry.fmt_brief()
                    )),
                }
            }
            None => {
                let owned_missing = ledger.table.iter().any(|o| o == entry);
                let res = if owned_missing {
                    handle
                        .route()
                        .add(entry_msg(entry, spec.table))
                        .replace()
                        .execute()
                        .await
                } else {
                    handle
                        .route()
                        .add(entry_msg(entry, spec.table))
                        .execute()
                        .await
                };
                match res {
                    Ok(()) => {
                        final_table.push(entry.clone());
                        report.added += 1;
                    }
                    Err(e) => report.warnings.push(format!(
                        "安装旁路表 {} 路由 {} 失败（不覆盖现有路由）：{e}",
                        spec.table,
                        entry.fmt_brief()
                    )),
                }
            }
        }
    }

    {
        let mut l = ledger_lock();
        l.main = final_main;
        l.table = final_table;
    }
    report
}

/// 启用 TUN 后的首次旁路同步：开启新会话（旧 watcher 自动失效）并立即写入。
pub async fn sync_bypass_initial(spec: &TunRouteSpec) -> SyncReport {
    let _ = begin_bypass_session();
    let _guard = bypass_op_lock().lock().await;
    sync_locked(spec).await
}

/// 周期性旁路同步；会话已结束或代号变化时不做任何写入。
pub async fn sync_bypass_once(spec: &TunRouteSpec, generation: u64) -> SyncReport {
    let _guard = bypass_op_lock().lock().await;
    if !BYPASS_ENABLED.load(Ordering::SeqCst)
        || BYPASS_GENERATION.load(Ordering::SeqCst) != generation
    {
        return SyncReport::default();
    }
    sync_locked(spec).await
}

/// 安装分两段：[`pre_apply`]（fwmark 规则 + 旁路表，不依赖 TUN 设备）与
/// [`post_apply`]（拆分路由 + bypass，需要设备就绪）。
///
/// pre 段先于数据面设备存在时执行：此时 main 表尚无拆分路由，`via 网关`
/// 的内核校验走原默认路由必然通过；且豁免规则先于流量存在——数据面一起、
/// 本地打标流量（如本地上游代理）立即被豁免，不会形成循环空窗。
pub async fn pre_apply(spec: &TunRouteSpec) -> std::io::Result<()> {
    let (conn, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(conn);

    // fwmark 规则：先删旧（残留/上次未清理）再装——⚠ action 必须显式 ToTable
    let _ = handle.rule().del(rule_msg(spec)).execute().await;
    ex(handle
        .rule()
        .add()
        .v4()
        .fw_mark(spec.fwmark)
        .priority(spec.prio)
        .table_id(spec.table)
        .action(RuleAction::ToTable)
        .execute())
    .await
    .map_err(|e| step_err("fwmark rule", e))?;

    // 旁路表 default 必须带 via 网关：无 via 的 `default dev X` 是 on-link
    // 语义（对目标 IP 直接 ARP），互联网目标全部丢包（验收实证，ECONNRESET）。
    // 先清理两种历史形态（via gw / dev），再 add(EXCL|CREATE)——与 iproute2
    // `ip route add default via G dev D table T` 的 netlink 字节一致（strace 实证）。
    let dev_idx = find_link(&handle, &spec.dev).await?;
    // 历史 dev 形态清理
    let devdef = default_dev_route_msg(spec, dev_idx);
    let _ = handle.route().del(devdef.clone()).execute().await;
    // via gw 形态（del 需带 gateway 属性才能匹配）
    let gwdef = rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
        .gateway(spec.gateway)
        .output_interface(dev_idx)
        .table_id(spec.table)
        .build();
    let _ = handle.route().del(gwdef.clone()).execute().await;
    ex(handle.route().add(gwdef).execute())
        .await
        .map_err(|e| step_err("table default", e))?;
    // on-link 网段辅助（局域网直连）
    let onlink = rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
        .destination_prefix(gw_net(spec), spec.onlink_prefix)
        .output_interface(dev_idx)
        .table_id(spec.table)
        .build();
    let _ = handle.route().del(onlink.clone()).execute().await;
    ex(handle.route().add(onlink).execute())
        .await
        .map_err(|e| step_err("table on-link", e))?;
    Ok(())
}

/// 设备就绪后的安装段：拆分默认路由（旁路路由由 [`sync_bypass_initial`] /
/// [`sync_bypass_once`] 依据 main 快照与账本单独写入）。
pub async fn post_apply(spec: &TunRouteSpec) -> std::io::Result<()> {
    let (conn, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(conn);

    // TUN 设备 up（数据面已创建，轮询等待就绪）
    let mut tun_idx = None;
    for _ in 0..20 {
        if let Ok(idx) = find_link(&handle, &spec.tun_name).await {
            tun_idx = Some(idx);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    let tun_idx = tun_idx.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "TUN 设备 {} 未就绪（数据面未启动或创建失败）",
                spec.tun_name
            ),
        )
    })?;
    ex(handle
        .link()
        .set(LinkUnspec::new_with_index(tun_idx).up().build())
        .execute())
    .await
    .map_err(|e| step_err("link up", e))?;

    // 拆分默认路由（设备绑定；replace 幂等）——此后全机流量才进入 TUN
    for dst in [
        (std::net::Ipv4Addr::UNSPECIFIED, 1u8),
        (Ipv4Addr::new(128, 0, 0, 0), 1u8),
    ] {
        ex(handle
            .route()
            .add(route_msg(spec, dst.0, dst.1, tun_idx))
            .replace()
            .execute())
        .await
        .map_err(|e| step_err(&format!("split route {}/{}", dst.0, dst.1), e))?;
    }
    Ok(())
}

fn step_err(step: &str, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{step}: {e}"))
}

/// TUN 启用前置检查（只读，无需权限）：别的 TUN / VPN 已接管默认流量时拒绝启用。
///
/// 任一项读不到即返回 Err（fail-closed：无法确认安全就不启用），调用方据此跳过 TUN。
pub async fn preflight(cfg: &TunConfig) -> std::io::Result<Verdict> {
    let own = identity(cfg);
    let snap = inspect(&own).await?;
    Ok(tun_conflict::evaluate(&snap, &own))
}

fn identity(cfg: &TunConfig) -> tun_conflict::OwnIdentity {
    tun_conflict::OwnIdentity {
        tun_name: cfg.tun_name.clone(),
        rule_prio: RULE_PRIO,
        fwmark: cfg.fwmark,
        table: cfg.route_table,
    }
}

/// 采集判定所需的全部输入：main 表路由、tun 型网卡、策略路由规则，以及外来规则
/// 指向的专属表。
async fn inspect(own: &tun_conflict::OwnIdentity) -> std::io::Result<Snapshot> {
    let route_text = std::fs::read_to_string("/proc/net/route")
        .map_err(|e| step_err("读取 /proc/net/route", e))?;
    let mut snap = Snapshot {
        main_routes: tun_conflict::parse_proc_routes(&route_text),
        tun_like: list_tun_like().map_err(|e| step_err("读取 /sys/class/net", e))?,
        ..Default::default()
    };

    // 必须用严格模式连接：普通连接下内核会忽略 dump 请求里的表过滤，返回全部表
    let (conn, handle, _) = rtnetlink::new_connection_with_strict_check()?;
    tokio::spawn(conn);
    snap.rules = dump_rules(&handle)
        .await
        .map_err(|e| step_err("读取策略路由规则", e))?;
    for table in tun_conflict::tables_to_dump(&snap, own) {
        let plens = dump_table(&handle, table)
            .await
            .map_err(|e| step_err(&format!("读取路由表 {table}"), e))?;
        snap.tables.insert(table, plens);
    }
    Ok(snap)
}

/// tun 型网卡名：`/sys/class/net/<if>/type` 为十进制 `ARPHRD_NONE` 者。
fn list_tun_like() -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/sys/class/net")? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // 个别接口不暴露 type（非本检查关心的形态），跳过
        if let Ok(t) = std::fs::read_to_string(entry.path().join("type"))
            && tun_conflict::is_tun_type(&t)
        {
            out.push(name);
        }
    }
    Ok(out)
}

async fn dump_rules(handle: &rtnetlink::Handle) -> std::io::Result<Vec<RuleBrief>> {
    Ok(dump_rules_raw(handle)
        .await?
        .iter()
        .map(rule_brief)
        .collect())
}

/// netlink 规则报文 → 判定用的摘要。
fn rule_brief(m: &RuleMessage) -> RuleBrief {
    let mut prio = None;
    let mut table = None;
    let mut fwmark = None;
    for a in &m.attributes {
        match a {
            RuleAttribute::Priority(v) => prio = Some(*v),
            RuleAttribute::Table(v) => table = Some(*v),
            RuleAttribute::FwMark(v) => fwmark = Some(*v),
            _ => {}
        }
    }
    RuleBrief {
        // 优先级 0 的 local 规则内核不带 Priority 属性
        prio: prio.unwrap_or(0),
        // 表号以 Table 属性为准：头部字段只有 8 位，表号 > 255 时是截断值
        table: table.unwrap_or(u32::from(m.header.table)),
        fwmark,
        to_table: m.header.action == RuleAction::ToTable,
        // 优先级、表号、suppress_prefixlen、protocol、fwmark 掩码是修饰项而非
        // 选择器：内核默认规则就带 suppress_prefixlen(-1) 与 protocol kernel。
        // 地址选择器同时体现在头部的 src/dst 前缀长度上，一并检查
        selector_free: m.header.src_len == 0
            && m.header.dst_len == 0
            && m.header.tos == 0
            && m.attributes.iter().all(is_non_selecting),
    }
}

/// 该规则属性是否与「匹配哪些流量」无关：优先级、表号、suppress_prefixlen、
/// protocol、fwmark 掩码是修饰项而非选择器（内核默认规则就带 suppress_prefixlen(-1)
/// 与 protocol kernel）。其余——含 `#[non_exhaustive]` 带来的未知属性——一律按选择器
/// 处理。
fn is_non_selecting(a: &RuleAttribute) -> bool {
    matches!(
        a,
        RuleAttribute::Priority(_)
            | RuleAttribute::Table(_)
            | RuleAttribute::SuppressPrefixLen(_)
            | RuleAttribute::Protocol(_)
            | RuleAttribute::FwMask(_)
    )
}

async fn dump_rules_raw(handle: &rtnetlink::Handle) -> std::io::Result<Vec<RuleMessage>> {
    collect(handle.rule().get(rtnetlink::IpVersion::V4).execute()).await
}

/// 「列出某张表」的请求报文（无目的地址 = dump），形态与 iproute2 逐字段一致
/// （strace `ip route show table N` 实测）：头部全零 + 仅一个 `RTA_TABLE` 属性。
///
/// 不能用 [`rtnetlink::RouteMessageBuilder`]：其默认头部带 `protocol = static`、
/// `scope = universe`、`table = main`，严格模式下内核会按这些字段逐条过滤，结果恒为空。
fn table_msg(table: u32) -> RouteMessage {
    let mut msg = RouteMessage::default();
    msg.header.address_family = AddressFamily::Inet;
    msg.attributes.push(RouteAttribute::Table(table));
    msg
}

/// 某张路由表（非 main）的全部 IPv4 路由前缀长度，等价于 `ip route show table <table>`。
async fn dump_table(handle: &rtnetlink::Handle, table: u32) -> std::io::Result<Vec<u8>> {
    let msgs = collect(handle.route().get(table_msg(table)).execute()).await?;
    Ok(msgs
        .into_iter()
        .map(|m| m.header.destination_prefix_length)
        .collect())
}

/// 读尽一个 netlink dump 流。
async fn collect<T>(
    stream: impl futures::Stream<Item = Result<T, rtnetlink::Error>>,
) -> std::io::Result<Vec<T>> {
    let mut stream = std::pin::pin!(stream);
    let mut out = Vec::new();
    while let Some(item) = stream.try_next().await.map_err(ex_err)? {
        out.push(item);
    }
    Ok(out)
}

/// 逆序卸载。全部忽略错误：设备可能已被 kill -9 销毁。
pub async fn revert(spec: &TunRouteSpec) -> std::io::Result<()> {
    // 先结束旁路会话（令旧 watcher 的 tick 全部失效），再持锁删除自有项与基础项
    end_bypass_session();
    let _guard = bypass_op_lock().lock().await;
    let (conn, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(conn);

    let ledger = {
        let mut l = ledger_lock();
        std::mem::take(&mut *l)
    };
    for entry in &ledger.main {
        let _ = handle.route().del(entry_msg(entry, 254)).execute().await;
    }
    for entry in &ledger.table {
        let _ = handle
            .route()
            .del(entry_msg(entry, spec.table))
            .execute()
            .await;
    }

    let dev_idx = find_link(&handle, &spec.dev).await.ok();
    if let Some(idx) = dev_idx {
        let _ = handle
            .route()
            .del(default_dev_route_msg(spec, idx))
            .execute()
            .await;
        let _ = handle
            .route()
            .del(
                rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
                    .gateway(spec.gateway)
                    .output_interface(idx)
                    .table_id(spec.table)
                    .build(),
            )
            .execute()
            .await;
        let _ = handle
            .route()
            .del(
                rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
                    .destination_prefix(gw_net(spec), spec.onlink_prefix)
                    .output_interface(idx)
                    .table_id(spec.table)
                    .build(),
            )
            .execute()
            .await;
    }
    let _ = handle.rule().del(rule_msg(spec)).execute().await;
    if let Ok(tun_idx) = find_link(&handle, &spec.tun_name).await {
        for dst in [
            (std::net::Ipv4Addr::UNSPECIFIED, 1u8),
            (Ipv4Addr::new(128, 0, 0, 0), 1u8),
        ] {
            let _ = handle
                .route()
                .del(route_msg(spec, dst.0, dst.1, tun_idx))
                .execute()
                .await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::tun_routes_spec::TunRouteSpec;

    #[test]
    fn gw_net_masks_by_prefix() {
        let spec = TunRouteSpec {
            tun_name: "proxyone".into(),
            gateway: Ipv4Addr::new(192, 168, 10, 1),
            dev: "enp3s0".into(),
            fwmark: 666,
            table: 100,
            bypass_hosts: vec![],
            bypass_prefixes: vec![],
            auto_bypass_direct: false,
            prio: 5000,
            onlink_prefix: 23,
            fake_ip_pool: "198.18.0.0/15".parse().unwrap(),
        };
        assert_eq!(gw_net(&spec), Ipv4Addr::new(192, 168, 10, 0));
    }

    fn test_spec(prefixes: &[&str], auto: bool) -> TunRouteSpec {
        TunRouteSpec {
            tun_name: "proxyone".into(),
            gateway: Ipv4Addr::new(192, 168, 10, 1),
            dev: "enp3s0".into(),
            fwmark: 666,
            table: 100,
            bypass_hosts: vec![],
            bypass_prefixes: prefixes.iter().map(|s| s.parse().unwrap()).collect(),
            auto_bypass_direct: auto,
            prio: 5000,
            onlink_prefix: 23,
            fake_ip_pool: "198.18.0.0/15".parse().unwrap(),
        }
    }

    const DEV_IDX: u32 = 2;
    const TUN_IDX: u32 = 7;

    fn main_entry(
        dst: &str,
        plen: u8,
        gateway: Option<&str>,
        oif: u32,
        metric: u32,
        kind: RouteType,
    ) -> RouteEntry {
        RouteEntry {
            dst: mask_ip(dst.parse().unwrap(), plen),
            plen,
            gateway: gateway.map(|g| g.parse().unwrap()),
            oif: Some(oif),
            scope: RouteScope::Universe,
            metric,
            prefsrc: None,
            kind,
            multipath: false,
        }
    }

    fn base_main_routes() -> Vec<RouteEntry> {
        vec![
            main_entry(
                "0.0.0.0",
                0,
                Some("192.168.10.1"),
                DEV_IDX,
                100,
                RouteType::Unicast,
            ),
            main_entry("192.168.10.0", 23, None, DEV_IDX, 100, RouteType::Unicast),
            main_entry("0.0.0.0", 1, None, TUN_IDX, 0, RouteType::Unicast),
            main_entry("128.0.0.0", 1, None, TUN_IDX, 0, RouteType::Unicast),
        ]
    }

    #[test]
    fn explicit_bypass_copies_matching_wireguard_route_without_touching_main() {
        let spec = test_spec(&["10.66.0.1/32"], true);
        let mut main = base_main_routes();
        let wg = main_entry("10.66.0.0", 24, None, 9, 0, RouteType::Unicast);
        main.push(wg.clone());
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert!(
            plan.main.is_empty(),
            "不得在 main 装旧语义 /32 覆盖 wg 路由"
        );
        assert_eq!(plan.table, vec![wg], "应把命中的 /24 原样复制进旁路表");
        assert!(plan.warnings.is_empty());
    }

    #[test]
    fn explicit_bypass_ignores_own_legacy_main_route_in_lpm() {
        // 动态回退期间本程序在 main 装了 /32 旧语义；wg /24 恢复后不能被自己的 /32 遮蔽
        let spec = test_spec(&["10.66.0.1/32"], true);
        let mut main = base_main_routes();
        main.push(main_entry("10.66.0.0", 24, None, 9, 0, RouteType::Unicast));
        main.push(legacy_bypass_entry(spec.bypass_prefixes[0], &spec, DEV_IDX));
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert!(plan.main.is_empty(), "恢复后应清理旧语义 main 路由");
        assert_eq!(plan.table.len(), 1);
        assert_eq!(plan.table[0].fmt_brief(), "10.66.0.0/24");
    }

    #[test]
    fn explicit_bypass_falls_back_to_legacy_when_no_subnet_match() {
        let spec = test_spec(&["39.107.90.188/32"], true);
        let main = base_main_routes();
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert_eq!(plan.main.len(), 1);
        assert_eq!(plan.table.len(), 1);
        assert_eq!(plan.main[0], plan.table[0]);
        let e = &plan.main[0];
        assert_eq!(e.fmt_brief(), "39.107.90.188/32");
        assert_eq!(e.gateway, Some(Ipv4Addr::new(192, 168, 10, 1)));
        assert_eq!(e.oif, Some(DEV_IDX));
        // auto 不应把 main 默认路由 / 拆分路由 / 物理网段复制进旁路表
        assert_eq!(plan.table.len(), 1);
    }

    #[test]
    fn explicit_bypass_claims_legacy_main_route_and_refuses_blackhole() {
        // 旧版本残留：main 中 exact /32 via 物理网关 → 账本接管，不改写
        let spec = test_spec(&["39.107.90.188/32"], false);
        let mut main = base_main_routes();
        let legacy = legacy_bypass_entry(spec.bypass_prefixes[0], &spec, DEV_IDX);
        main.push(legacy.clone());
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert_eq!(plan.main, vec![legacy.clone()]);
        assert_eq!(plan.table, vec![legacy]);

        // 命中最具体 blackhole 路由：拒绝覆盖并记告警；auto 也不得绕过冲突前缀
        let spec = test_spec(&["10.0.0.0/8"], true);
        let mut main = base_main_routes();
        main.push(main_entry("10.0.0.0", 8, None, 0, 0, RouteType::BlackHole));
        main.push(main_entry("10.1.0.0", 16, None, 9, 0, RouteType::Unicast));
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert!(plan.main.is_empty());
        assert!(plan.table.is_empty(), "auto 不得在冲突前缀内复制路由");
        assert!(plan.warnings.iter().any(|w| w.contains("拒绝覆盖")));
    }

    #[test]
    fn explicit_bypass_rejects_fake_ip_intersection_and_tun_egress() {
        let spec = test_spec(&["198.16.0.0/12", "10.66.0.1/32"], false);
        let mut main = base_main_routes();
        // 10.66.0.0/24 的出口是 TUN：复制会形成环路，必须拒绝
        main.push(main_entry(
            "10.66.0.0",
            24,
            None,
            TUN_IDX,
            0,
            RouteType::Unicast,
        ));
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert!(plan.main.is_empty());
        assert!(plan.table.is_empty());
        assert!(plan.warnings.iter().any(|w| w.contains("fake-IP 池")));
        assert!(plan.warnings.iter().any(|w| w.contains("指向 TUN")));
        assert_eq!(plan.conflict_prefixes.len(), 1);
    }

    #[test]
    fn auto_bypass_filters_and_prefers_lowest_metric() {
        let spec = test_spec(&[], true);
        let mut main = base_main_routes();
        let wg = main_entry("10.66.0.0", 24, None, 9, 0, RouteType::Unicast);
        main.push(wg.clone());
        // 同一前缀更高 metric 的重复路由不应覆盖更低 metric 的
        main.push(main_entry(
            "10.66.0.0",
            24,
            Some("192.168.10.254"),
            9,
            50,
            RouteType::Unicast,
        ));
        // 物理出口、TUN 出口、/1、/0、fake-IP、非单播一律不复制
        main.push(main_entry(
            "172.16.0.0",
            16,
            None,
            DEV_IDX,
            0,
            RouteType::Unicast,
        ));
        main.push(main_entry(
            "10.99.0.0",
            16,
            None,
            TUN_IDX,
            0,
            RouteType::Unicast,
        ));
        main.push(main_entry("198.18.0.0", 15, None, 9, 0, RouteType::Unicast));
        main.push(main_entry(
            "10.88.0.0",
            16,
            None,
            9,
            0,
            RouteType::BlackHole,
        ));
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        assert!(plan.main.is_empty());
        assert_eq!(plan.table, vec![wg]);

        // 关闭自动同步：auto 路由不再复制
        let off = test_spec(&[], false);
        let plan = plan_bypass(&main, &off, DEV_IDX, Some(TUN_IDX));
        assert!(plan.table.is_empty());
    }

    #[test]
    fn auto_bypass_respects_explicit_conflicts_and_explicit_precedence() {
        let spec = test_spec(&["10.0.0.0/8", "10.66.0.1/32"], true);
        let mut main = base_main_routes();
        main.push(main_entry("10.0.0.0", 8, None, 0, 0, RouteType::Prohibit));
        main.push(main_entry("10.66.0.0", 24, None, 9, 0, RouteType::Unicast));
        let plan = plan_bypass(&main, &spec, DEV_IDX, Some(TUN_IDX));
        // 显式 /32 命中 /24 → 复制一次；auto 对同前缀去重；冲突 /8 内的 auto 路由被排除
        assert_eq!(plan.table.len(), 1);
        assert_eq!(plan.table[0].fmt_brief(), "10.66.0.0/24");
        assert!(plan.warnings.iter().any(|w| w.contains("拒绝覆盖")));
    }

    fn ip(args: &[&str]) -> String {
        let out = std::process::Command::new("ip")
            .args(args)
            .output()
            .expect("执行 ip 命令");
        assert!(
            out.status.success(),
            "ip {args:?} 失败: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// 真实内核端到端验证（在独立 netns 中运行，需 root）：
    /// `sudo unshare -Urn sh -c 'ip link set lo up && cargo test -p proxyone-core netns_bypass_end_to_end -- --ignored --nocapture'`
    /// 注意 unshare -r 映射的 root 已足够（无需 sudo 时用 `unshare -Urn`）。
    #[test]
    #[ignore = "需要独立 netns 与 root：unshare -Urn 中显式运行"]
    fn netns_bypass_end_to_end() {
        use crate::platform::tun_routes::{
            pre_apply, revert, sync_bypass_initial, sync_bypass_once,
        };
        use crate::platform::tun_routes_spec::TunRouteSpec;

        // dummy0 = 物理出口，wgtest = 模拟 WireGuard 接口（main 表自带直连 /24）
        ip(&["link", "add", "dummy0", "type", "dummy"]);
        ip(&["addr", "add", "192.168.50.2/24", "dev", "dummy0"]);
        ip(&["link", "set", "dummy0", "up"]);
        ip(&[
            "route",
            "add",
            "default",
            "via",
            "192.168.50.1",
            "dev",
            "dummy0",
        ]);
        ip(&["link", "add", "wgtest", "type", "dummy"]);
        ip(&["addr", "add", "10.66.0.2/24", "dev", "wgtest"]);
        ip(&["link", "set", "wgtest", "up"]);

        let spec = TunRouteSpec {
            tun_name: "proxyone-missing".into(),
            gateway: Ipv4Addr::new(192, 168, 50, 1),
            dev: "dummy0".into(),
            fwmark: 666,
            table: 100,
            bypass_hosts: vec![],
            bypass_prefixes: vec![
                "10.66.0.1/32".parse().unwrap(),
                "39.107.90.188/32".parse().unwrap(),
            ],
            auto_bypass_direct: true,
            prio: 5000,
            onlink_prefix: 24,
            fake_ip_pool: "198.18.0.0/15".parse().unwrap(),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            pre_apply(&spec).await.expect("pre_apply");
            let report = sync_bypass_initial(&spec).await;
            println!("首次同步: {report:?}");
            assert!(report.warnings.is_empty(), "首次同步不应有告警: {report:?}");
            // 1) 显式 /32 命中 main 的 wg /24 → 只复制进旁路表；未命中的 /32 走旧语义 main+表
            let table = ip(&["route", "show", "table", "100"]);
            assert!(table.contains("10.66.0.0/24 dev wgtest"), "{table}");
            assert!(table.contains("39.107.90.188"), "{table}");
            let main = ip(&["route", "show", "table", "main"]);
            assert!(main.contains("10.66.0.0/24 dev wgtest"), "{main}");
            assert!(main.contains("39.107.90.188 via 192.168.50.1"), "{main}");
            assert!(
                !main.contains("10.66.0.1"),
                "显式 /32 不得覆盖 main 的 wg /24: {main}"
            );

            // 2) 外来路由不动 + 告警；旧代号 tick 不生效
            ip(&[
                "route",
                "add",
                "10.99.0.0/24",
                "dev",
                "wgtest",
                "table",
                "100",
            ]);
            let generation = crate::platform::tun_routes::bypass_generation();
            let stale = sync_bypass_once(&spec, generation.wrapping_sub(1)).await;
            assert!(stale.is_empty(), "旧代号不应写入: {stale:?}");
            let report = sync_bypass_once(&spec, generation).await;
            println!("外来路由同步: {report:?}");
            assert!(report.added == 0 && report.removed == 0, "{report:?}");
            assert!(
                report.warnings.iter().any(|w| w.contains("保持不动")),
                "{report:?}"
            );
            assert!(ip(&["route", "show", "table", "100"]).contains("10.99.0.0/24"));

            // 3) wg 接口 down（main 源路由消失）→ 复制项被清理；显式 /32 退回旧语义
            ip(&["link", "set", "wgtest", "down"]);
            let report = sync_bypass_once(&spec, generation).await;
            println!("wg down 同步: {report:?}");
            assert!(
                report.removed >= 1,
                "ws down 应移除旧 /24 复制项: {report:?}"
            );
            assert!(
                report.added >= 2,
                "应回退到 main+表各一条旧语义: {report:?}"
            );
            let table = ip(&["route", "show", "table", "100"]);
            assert!(!table.contains("10.66.0.0/24 dev wgtest"), "{table}");
            assert!(table.contains("10.66.0.1 via 192.168.50.1"), "{table}");
            let main = ip(&["route", "show", "table", "main"]);
            assert!(main.contains("10.66.0.1 via 192.168.50.1"), "{main}");
            // 4) wg up → LPM 不再被自己的 /32 旧语义遮蔽，重新复制 /24 并清理旧语义
            ip(&["link", "set", "wgtest", "up"]);
            let report = sync_bypass_once(&spec, generation).await;
            println!("wg up 同步: {report:?}");
            assert!(report.added >= 1, "{report:?}");
            assert!(report.removed >= 2, "应清理旧语义 main+表项: {report:?}");
            let table = ip(&["route", "show", "table", "100"]);
            assert!(table.contains("10.66.0.0/24 dev wgtest"), "{table}");
            assert!(!table.contains("10.66.0.1 via 192.168.50.1"), "{table}");
            let main = ip(&["route", "show", "table", "main"]);
            assert!(main.contains("10.66.0.0/24 dev wgtest"), "{main}");
            assert!(!main.contains("10.66.0.1 via 192.168.50.1"), "{main}");

            // 5) revert：只删账本项与基础项；main 原 wg 路由保留；外来路由保留；rule 清除
            // wg down 时内核已连带清掉 table 100 的外来路由，这里重新放入以验证 revert 不误删
            ip(&[
                "route",
                "add",
                "10.99.0.0/24",
                "dev",
                "wgtest",
                "table",
                "100",
            ]);
            revert(&spec).await.expect("revert");
            let table = ip(&["route", "show", "table", "100"]);
            println!("revert 后 table 100: {table}");
            assert!(!table.contains("10.66.0.0/24 dev wgtest"), "{table}");
            assert!(!table.contains("39.107.90.188"), "{table}");
            assert!(!table.contains("default via 192.168.50.1"), "{table}");
            assert!(table.contains("10.99.0.0/24"), "外来路由应保留: {table}");
            let main = ip(&["route", "show", "table", "main"]);
            assert!(!main.contains("39.107.90.188"), "{main}");
            assert!(main.contains("10.66.0.0/24 dev wgtest"), "{main}");
            let rules = ip(&["rule", "show"]);
            assert!(!rules.contains("fwmark 0x29a"), "{rules}");
        });
    }

    #[test]
    fn route_entry_roundtrips_netlink_message() {
        let e = RouteEntry {
            dst: Ipv4Addr::new(10, 66, 0, 0),
            plen: 24,
            gateway: None,
            oif: Some(9),
            scope: RouteScope::Link,
            metric: 0,
            prefsrc: Some(Ipv4Addr::new(10, 66, 0, 2)),
            kind: RouteType::Unicast,
            multipath: false,
        };
        let msg = entry_msg(&e, 100);
        assert_eq!(msg.header.table, 100);
        assert_eq!(RouteEntry::from_message(&msg), e);
        // 表号 > 255 通过 RTA_TABLE 承载
        let msg = entry_msg(&e, 2022);
        assert_eq!(msg.header.table, 254);
        assert!(
            msg.attributes
                .iter()
                .any(|a| matches!(a, RouteAttribute::Table(2022)))
        );
    }

    use rtnetlink::packet_route::route::RouteProtocol;

    fn rule_msg(action: RuleAction, attrs: Vec<RuleAttribute>) -> RuleMessage {
        let mut m = RuleMessage::default();
        m.header.action = action;
        m.attributes = attrs;
        m
    }

    fn own() -> tun_conflict::OwnIdentity {
        tun_conflict::OwnIdentity {
            tun_name: "proxyone".into(),
            rule_prio: 5000,
            fwmark: 666,
            table: 100,
        }
    }

    /// 属性形态取自本机内核 6.12 的实际 dump 输出。
    #[test]
    fn rule_brief_recognises_kernel_default_rules() {
        let local = rule_msg(
            RuleAction::ToTable,
            vec![
                RuleAttribute::Table(255),
                RuleAttribute::SuppressPrefixLen(u32::MAX),
                RuleAttribute::Protocol(RouteProtocol::Kernel),
            ],
        );
        let main = rule_msg(
            RuleAction::ToTable,
            vec![
                RuleAttribute::Table(254),
                RuleAttribute::SuppressPrefixLen(u32::MAX),
                RuleAttribute::Protocol(RouteProtocol::Kernel),
                RuleAttribute::Priority(32766),
            ],
        );
        let local = rule_brief(&local);
        let main = rule_brief(&main);
        // local 规则（优先级 0）内核不带 Priority 属性
        assert_eq!(local.prio, 0);
        assert_eq!((local.table, main.table), (255, 254));
        assert_eq!(main.prio, 32766);
        assert!(local.selector_free && main.selector_free);
        assert!(own().is_exempt(&local) && own().is_exempt(&main));
    }

    #[test]
    fn rule_brief_reads_table_from_attribute_not_header() {
        // 表号 2022 > 255：头部字段是截断值，必须以 Table 属性为准
        let mut m = rule_msg(
            RuleAction::ToTable,
            vec![
                RuleAttribute::Table(2022),
                RuleAttribute::SuppressPrefixLen(u32::MAX),
                RuleAttribute::Protocol(RouteProtocol::Unspec),
                RuleAttribute::Priority(9000),
            ],
        );
        m.header.table = 252;
        assert_eq!(rule_brief(&m).table, 2022);
    }

    #[test]
    fn rule_brief_tells_selectors_and_actions_apart() {
        // 源地址选择器：属性 + 头部 src_len
        let mut sel = rule_msg(
            RuleAction::ToTable,
            vec![
                RuleAttribute::Table(2022),
                RuleAttribute::Priority(9000),
                RuleAttribute::Source("203.0.113.7".parse().unwrap()),
            ],
        );
        sel.header.src_len = 32;
        assert!(!rule_brief(&sel).selector_free);

        // 只有头部长度也算选择器
        let mut dst_only = rule_msg(RuleAction::ToTable, vec![RuleAttribute::Table(100)]);
        assert!(rule_brief(&dst_only).selector_free);
        dst_only.header.dst_len = 24;
        assert!(!rule_brief(&dst_only).selector_free);

        // goto 不是 lookup，不引向任何表
        let goto = rule_msg(RuleAction::Goto, vec![RuleAttribute::Priority(9010)]);
        assert!(!rule_brief(&goto).to_table);

        // 本程序自己的 fwmark 规则：按完整身份豁免（不要求无选择器）
        let mine = rule_msg(
            RuleAction::ToTable,
            vec![
                RuleAttribute::Priority(5000),
                RuleAttribute::FwMark(666),
                RuleAttribute::Table(100),
            ],
        );
        let brief = rule_brief(&mine);
        assert_eq!(brief.fwmark, Some(666));
        assert!(own().is_exempt(&brief));
    }

    /// 读取本机真实路由状态并打印判定输入与结论。手工验证用（结论随系统状态
    /// 变化，不断言）：`cargo test -p proxyone-core real_route_state -- --ignored --nocapture`。
    #[test]
    #[ignore = "读取本机真实路由状态"]
    fn real_route_state() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let cfg = TunConfig::default();
        let own = identity(&cfg);
        let (snap, raw) = rt.block_on(async {
            let (conn, handle, _) = rtnetlink::new_connection().expect("netlink");
            tokio::spawn(conn);
            let raw = dump_rules_raw(&handle).await.expect("dump rules");
            (inspect(&own).await.expect("inspect"), raw)
        });
        let verdict = tun_conflict::evaluate(&snap, &own);
        for m in &raw {
            println!(
                "原始规则：action={:?} table={} {:?}",
                m.header.action, m.header.table, m.attributes
            );
        }
        println!("输入：{snap:#?}\n判定：{verdict:#?}");
        for table in tun_conflict::tables_to_dump(&snap, &own) {
            println!(
                "inspect 读到表 {table} 的前缀：{:?}",
                snap.tables.get(&table)
            );
        }
    }
}
