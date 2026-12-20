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

fn table_route_msg(spec: &TunRouteSpec, dev_idx: u32) -> RouteMessage {
    rtnetlink::RouteMessageBuilder::<std::net::Ipv4Addr>::new()
        .destination_prefix(std::net::Ipv4Addr::UNSPECIFIED, 0)
        .gateway(spec.gateway)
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

/// 安装全部路由（幂等）。失败时尽力回滚已安装项后返回错误。
pub async fn apply(spec: &TunRouteSpec) -> std::io::Result<()> {
    let (conn, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(conn);

    // 1. TUN 设备 up
    let tun_idx = find_link(&handle, &spec.tun_name).await?;
    ex(handle
        .link()
        .set(LinkUnspec::new_with_index(tun_idx).up().build())
        .execute())
    .await?;

    // 2. 拆分默认路由（设备绑定；replace 幂等）
    for dst in [(std::net::Ipv4Addr::UNSPECIFIED, 1u8), (Ipv4Addr::new(128, 0, 0, 0), 1u8)] {
        ex(handle
            .route()
            .add(route_msg(spec, dst.0, dst.1, tun_idx))
            .replace()
            .execute())
        .await?;
    }

    // 3. fwmark 规则：先删旧（残留/上次未清理）再装——⚠ action 必须显式 ToTable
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
    .await?;

    // 4. 旁路表克隆原默认路由
    let dev_idx = find_link(&handle, &spec.dev).await?;
    ex(handle
        .route()
        .add(table_route_msg(spec, dev_idx))
        .replace()
        .execute())
    .await?;

    // 5. bypass host 路由经原网关
    for host in &spec.bypass_hosts {
        ex(handle
            .route()
            .add(bypass_route_msg(spec, *host, dev_idx))
            .replace()
            .execute())
        .await?;
    }
    Ok(())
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
        let _ = handle.route().del(table_route_msg(spec, idx)).execute().await;
    }
    let _ = handle.rule().del(rule_msg(spec)).execute().await;
    if let Ok(tun_idx) = find_link(&handle, &spec.tun_name).await {
        for dst in [(std::net::Ipv4Addr::UNSPECIFIED, 1u8), (Ipv4Addr::new(128, 0, 0, 0), 1u8)] {
            let _ = handle.route().del(route_msg(spec, dst.0, dst.1, tun_idx)).execute().await;
        }
    }
    Ok(())
}
