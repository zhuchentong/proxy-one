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
//! 5. bypass host 路由经原网关（WireGuard endpoint 等）。
//!
//! 幂等与残留：路由 `add().replace()`；规则先 del（忽略错误）再 add。fwmark
//! 规则/旁路表/bypass 路由**不随设备消失**（进程 kill -9 后残留），每次 apply
//! 的幂等写即隐式清理；`revert` 显式逆序删除，全部忽略错误（设备可能已消失）。
//!
//! [`preflight`] 是安装之前的前置检查（只读）：别的 TUN / VPN 已接管默认流量时
//! 拒绝启用，判据见 [`crate::platform::tun_conflict`]。

use std::net::Ipv4Addr;

use futures::TryStreamExt;
use rtnetlink::LinkUnspec;
use rtnetlink::packet_route::AddressFamily;
use rtnetlink::packet_route::route::{RouteAttribute, RouteMessage};
use rtnetlink::packet_route::rule::{RuleAction, RuleAttribute, RuleMessage};

use crate::config::TunConfig;
use crate::platform::tun_conflict::{self, RuleBrief, Snapshot, Verdict};
use crate::platform::tun_routes_spec::{RULE_PRIO, TunRouteSpec};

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

fn bypass_route_msg(spec: &TunRouteSpec, host: Ipv4Addr, dev_idx: u32) -> RouteMessage {
    rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
        .destination_prefix(host, 32)
        .gateway(spec.gateway)
        .output_interface(dev_idx)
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

/// 设备就绪后的安装段：拆分默认路由 + bypass host 路由。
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

    // bypass host 路由经原网关
    let dev_idx = find_link(&handle, &spec.dev).await?;
    for host in &spec.bypass_hosts {
        ex(handle
            .route()
            .add(bypass_route_msg(spec, *host, dev_idx))
            .replace()
            .execute())
        .await
        .map_err(|e| step_err(&format!("bypass {host}"), e))?;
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
    let (conn, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(conn);

    let dev_idx = find_link(&handle, &spec.dev).await.ok();
    for host in &spec.bypass_hosts {
        if let Some(idx) = dev_idx {
            let _ = handle
                .route()
                .del(bypass_route_msg(spec, *host, idx))
                .execute()
                .await;
        }
    }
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
            prio: 5000,
            onlink_prefix: 23,
            fake_ip_pool: "198.18.0.0/15".parse().unwrap(),
        };
        assert_eq!(gw_net(&spec), Ipv4Addr::new(192, 168, 10, 0));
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
