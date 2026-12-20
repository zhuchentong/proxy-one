//! TUN 路由管理（Linux rtnetlink 薄胶水）。
//!
//! `apply` 安装项（顺序）：
//! 1. TUN 设备 up；
//! 2. 拆分默认路由 `0.0.0.0/1 + 128.0.0.0/1` → dev TUN（main 表）——绑定设备，
//!    设备删除即失效，这是 fail-open 的内核保证（kill -9 实证）；
//! 3. fwmark 规则：**显式 `RuleAction::ToTable`**。rtnetlink 默认 `Unspec` 会被
//!    内核解释为 `none`（查表结果废弃）导致打标流量全部路由失败——tun-spike
//!    两次断线事故的根因，此处绝不省略；
//! 4. 旁路表 default via 原网关（克隆原默认路由）；
//! 5. bypass host 路由经原网关（WireGuard endpoint 等）。
//!
//! 幂等与残留：路由 `add().replace()`；规则先 del（忽略错误）再 add。fwmark
//! 规则/旁路表/bypass 路由**不随设备消失**（进程 kill -9 后残留），每次 apply
//! 的幂等写即隐式清理；`revert` 显式逆序删除，全部忽略错误（设备可能已消失）。

use std::net::Ipv4Addr;

use futures::TryStreamExt;
use rtnetlink::packet_route::rule::{RuleAction, RuleAttribute, RuleMessage};
use rtnetlink::packet_route::route::RouteMessage;
use rtnetlink::packet_route::AddressFamily;
use rtnetlink::LinkUnspec;

use crate::platform::tun_routes_spec::TunRouteSpec;

/// rtnetlink::Error → io::Error（本模块统一 io 语义）。
async fn ex(
    f: impl std::future::Future<Output = std::result::Result<(), rtnetlink::Error>>,
) -> std::io::Result<()> {
    f.await.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
}

async fn find_link(handle: &rtnetlink::Handle, name: &str) -> std::io::Result<u32> {
    let mut links = handle.link().get().match_name(name.to_string()).execute();
    match links.try_next().await {
        Ok(Some(l)) => Ok(l.header.index),
        Ok(None) => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("链路 {name} 不存在"),
        )),
        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())),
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
    let mask = if spec.onlink_prefix == 0 { 0 } else { u32::MAX << (32 - spec.onlink_prefix) };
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
    ex(handle
        .route()
        .add(gwdef)
        .execute())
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
            format!("TUN 设备 {} 未就绪（数据面未启动或创建失败）", spec.tun_name),
        )
    })?;
    ex(handle
        .link()
        .set(LinkUnspec::new_with_index(tun_idx).up().build())
        .execute())
    .await
    .map_err(|e| step_err("link up", e))?;

    // 拆分默认路由（设备绑定；replace 幂等）——此后全机流量才进入 TUN
    for dst in [(std::net::Ipv4Addr::UNSPECIFIED, 1u8), (Ipv4Addr::new(128, 0, 0, 0), 1u8)] {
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

/// 兼容入口：pre + post 顺序安装。
pub async fn apply(spec: &TunRouteSpec) -> std::io::Result<()> {
    pre_apply(spec).await?;
    post_apply(spec).await
}

fn step_err(step: &str, e: std::io::Error) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{step}: {e}"))
}

/// 逆序卸载。全部忽略错误：设备可能已被 kill -9 销毁。
pub async fn revert(spec: &TunRouteSpec) -> std::io::Result<()> {
    let (conn, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(conn);

    let dev_idx = find_link(&handle, &spec.dev).await.ok();
    for host in &spec.bypass_hosts {
        if let Some(idx) = dev_idx {
            let _ = handle.route().del(bypass_route_msg(spec, *host, idx)).execute().await;
        }
    }
    if let Some(idx) = dev_idx {
        let _ = handle.route().del(default_dev_route_msg(spec, idx)).execute().await;
        let _ = handle.route().del(rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
            .gateway(spec.gateway)
            .output_interface(idx)
            .table_id(spec.table)
            .build()).execute().await;
        let _ = handle.route().del(rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
            .destination_prefix(gw_net(spec), spec.onlink_prefix)
            .output_interface(idx)
            .table_id(spec.table)
            .build()).execute().await;
    }
    let _ = handle.rule().del(rule_msg(spec)).execute().await;
    if let Ok(tun_idx) = find_link(&handle, &spec.tun_name).await {
        for dst in [(std::net::Ipv4Addr::UNSPECIFIED, 1u8), (Ipv4Addr::new(128, 0, 0, 0), 1u8)] {
            let _ = handle.route().del(route_msg(spec, dst.0, dst.1, tun_idx)).execute().await;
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
        };
        assert_eq!(gw_net(&spec), Ipv4Addr::new(192, 168, 10, 0));
    }
}
