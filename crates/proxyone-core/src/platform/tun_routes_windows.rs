//! TUN 路由管理（Windows IP Helper 薄胶水）。
//!
//! 与 Linux 的对应关系（没有策略路由/fwmark/多表，全部收敛为前缀路由）：
//! - 拆分默认路由：`0.0.0.0/1 + 128.0.0.0/1` → TUN 适配器（metric 1），前缀比
//!   `0.0.0.0/0` 更具体，必然优先匹配。路由绑定 TUN 适配器的 LUID——wintun 适配
//!   随进程死亡销毁，内核自动移除挂在它身上的路由，fail-open 语义与 Linux 的
//!   「设备绑定路由」一致；
//! - bypass host：`<host>/32` 经原网关（比 /1 更具体，必然旁路 TUN）；fake-IP 池内
//!   的地址永远不装 bypass（装了就是黑洞），残留的按 [`purge_fake_ip_bypass`] 清理；
//! - `pre_apply` 装 bypass（先于数据面，消除上游解析空窗），`post_apply` 装
//!   拆分路由（设备就绪后）；
//! - `preflight` 检查外来 TUN/VPN 是否已接管默认流量（fail-closed）。
//!
//! API 全部走 IpHelper（`GetIpForwardTable2`/`CreateIpForwardEntry2`）：
//! 非**提权进程调用 `Get-NetAdapter` 等 cmdlet 会被拒绝（实测），而 IP Helper
//! 读取无需特权；写入仍要求管理员（由提权的 tun-worker 承载）。

use std::net::Ipv4Addr;
use std::sync::Mutex;

use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceAliasToLuid, ConvertInterfaceLuidToAlias, ConvertInterfaceLuidToIndex,
    CreateIpForwardEntry2, DeleteIpForwardEntry2, FreeMibTable, GetIpForwardTable2,
    InitializeIpForwardEntry, MIB_IPFORWARD_ROW2,
};
use windows_sys::Win32::NetworkManagement::Ndis::{IF_MAX_STRING_SIZE, NET_LUID_LH};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, IN_ADDR_0_0, SOCKADDR_INET};

/// 路由安装后相对物理默认路由的优先度量。
const SPLIT_METRIC: u32 = 1;
/// 无限生命周期（`CreateIpForwardEntry2` 文档语义）。
const INFINITE_LIFETIME: u32 = 0xffff_ffff;
/// 路由来源标记：NETMGMT（= 3，管理程序安装，与 `route add` 一致）。
const PROTOCOL_NETMGMT: i32 = 3;
/// TUN 适配器就绪轮询：`ConvertInterfaceAliasToLuid` 找不到即未创建。
const ADAPTER_WAIT_POLLS: usize = 20;
const ADAPTER_WAIT_MS: u64 = 150;

/// 本轮进程安装的 bypass 路由身份。
///
/// 记录本轮需要守护的 `/32`。`adopted=false` 表示由 ProxyOne 新装、撤销时
/// 删除；`adopted=true` 表示启用前原本就存在的正确路由，只守护、不删除。
/// 记录带原网关和物理接口，切换上游或更换默认网关后仍能准确识别旧路由。
#[derive(Clone, PartialEq, Eq)]
struct OwnedBypass {
    host: Ipv4Addr,
    gateway: Ipv4Addr,
    dev: String,
    adopted: bool,
}

/// 进程内路由归属账本。daemon 只有一个 TUN 会话；不用 `OnceLock`，静态空 Vec
/// 可直接 const 初始化。加锁覆盖查表与安装，避免并发刷新重复认领路由。
static OWNED_BYPASS: Mutex<Vec<OwnedBypass>> = Mutex::new(Vec::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostRouteStatus {
    Missing,
    Reuse,
    Conflict,
}

/// 纯判定：同目标 `/32` 已有路由是可直接复用，还是与本程序的绕行规格冲突。
fn classify_host_routes(routes: impl IntoIterator<Item = (u8, bool)>) -> HostRouteStatus {
    let mut equivalent = false;
    for (prefix_len, is_equivalent) in routes {
        if prefix_len != 32 {
            continue;
        }
        if !is_equivalent {
            return HostRouteStatus::Conflict;
        }
        equivalent = true;
    }
    if equivalent {
        HostRouteStatus::Reuse
    } else {
        HostRouteStatus::Missing
    }
}

/// IPv4 地址 → SOCKADDR_INET（union 只能单字段初始化，其余 zeroed）。
fn sock4(ip: Ipv4Addr) -> SOCKADDR_INET {
    let mut s: SOCKADDR_INET = unsafe { std::mem::zeroed() };
    let o = ip.octets();
    // union 字段写入是安全操作（只有读取需要 unsafe）
    s.si_family = AF_INET;
    s.Ipv4.sin_addr.S_un.S_un_b = IN_ADDR_0_0 {
        s_b1: o[0],
        s_b2: o[1],
        s_b3: o[2],
        s_b4: o[3],
    };
    s
}

fn sock4_zero() -> SOCKADDR_INET {
    sock4(Ipv4Addr::UNSPECIFIED)
}

/// SOCKADDR_INET 里的 IPv4 地址（非 IPv4 家族返回 None；读 union 字段在 unsafe 里）。
fn sock4_ip(s: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    unsafe {
        if s.si_family != AF_INET {
            return None;
        }
        let b = &s.Ipv4.sin_addr.S_un.S_un_b;
        Some(Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4))
    }
}

fn row_nexthop_zero(row: &MIB_IPFORWARD_ROW2) -> bool {
    unsafe { row.NextHop.si_family == AF_INET && row.NextHop.Ipv4.sin_addr.S_un.S_addr == 0 }
}

fn row_dest(row: &MIB_IPFORWARD_ROW2) -> Option<(Ipv4Addr, u8)> {
    unsafe {
        if row.DestinationPrefix.Prefix.si_family != AF_INET {
            return None;
        }
        let b = &row.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_un_b;
        Some((
            Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4),
            row.DestinationPrefix.PrefixLength,
        ))
    }
}

/// dump 一张前转表。失败返回 Err（冲突检查按 fail-closed 处理）。
fn dump_table(family: u16) -> std::io::Result<Vec<MIB_IPFORWARD_ROW2>> {
    unsafe {
        let mut table = std::ptr::null_mut();
        let rc = GetIpForwardTable2(family, &mut table);
        if rc != 0 || table.is_null() {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let n = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), n).to_vec();
        FreeMibTable(table as *mut _);
        Ok(rows)
    }
}

/// LUID → 适配器别名（FriendlyName）。
fn luid_alias(luid: &NET_LUID_LH) -> Option<String> {
    let mut buf = [0u16; IF_MAX_STRING_SIZE as usize + 1];
    let rc = unsafe { ConvertInterfaceLuidToAlias(luid, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// 适配器别名 → (LUID, ifIndex)。适配器不存在时返回 Err。
fn iface_by_alias(alias: &str) -> std::io::Result<(NET_LUID_LH, u32)> {
    let wide: Vec<u16> = alias.encode_utf16().chain(std::iter::once(0)).collect();
    let mut luid: NET_LUID_LH = unsafe { std::mem::zeroed() };
    let rc = unsafe { ConvertInterfaceAliasToLuid(wide.as_ptr(), &mut luid) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc as i32));
    }
    let mut index = 0u32;
    let rc = unsafe { ConvertInterfaceLuidToIndex(&luid, &mut index) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc as i32));
    }
    Ok((luid, index))
}

/// 物理出口接口 index（引擎出站绑定用；未找到返回 Err）。
pub fn dev_ifindex(dev: &str) -> std::io::Result<u32> {
    let (_, idx) = iface_by_alias(dev)?;
    Ok(idx)
}

/// 按当前路由表判断某个主机能否复用已有 bypass，或需要新增。
fn row_is_equivalent_bypass(
    row: &MIB_IPFORWARD_ROW2,
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> bool {
    luid_alias(&row.InterfaceLuid).as_deref() == Some(spec.dev.as_str())
        && sock4_ip(&row.NextHop) == Some(spec.gateway)
}

fn host_route_status(
    rows: &[MIB_IPFORWARD_ROW2],
    host: Ipv4Addr,
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> HostRouteStatus {
    let observed = rows.iter().filter_map(|r| {
        let (dst, plen) = row_dest(r)?;
        if dst != host {
            return None;
        }
        Some((plen, row_is_equivalent_bypass(r, spec)))
    });
    classify_host_routes(observed)
}

/// 动态豁免收敛时是否应删除账本中的该条自有路由。
///
/// 静态 `bypass_cidrs` 仍要求的目标即使出现在旧动态集合里也不能撤掉；它会
/// 留到 `revert` 按整个 TUN 会话统一清理。其余条件同时核对原网关与接口，
/// 防止同一 IP 被外部改写成别的路由后遭误删。
fn should_remove_owned_bypass(
    entry: &OwnedBypass,
    host: Ipv4Addr,
    next_hop: Ipv4Addr,
    alias: &str,
    dynamic_stale: &[Ipv4Addr],
    static_hosts: &[Ipv4Addr],
) -> bool {
    !entry.adopted
        && dynamic_stale.contains(&host)
        && !static_hosts.contains(&host)
        && entry.host == host
        && entry.gateway == next_hop
        && entry.dev == alias
}

/// 确保一批 bypass 主机路由存在。
///
/// 已有正确路由直接复用；静态启用路径可将其标记为 adopted 以纳入运行期守护，
/// 但撤销时不会删除。同目标存在其他路由时拒绝覆盖；原本不存在的路由由
/// ProxyOne 安装并记入账本。
///
/// 运行期静态守护以 `strict_conflict = false` 调用：若冲突目标原本不是本轮
/// 安装的（例如用户自有路由），不覆盖也不报错；若账本明确拥有该目标，则说明
/// 自有 bypass 被外部程序改写，删除冲突行并重新安装，返回修复数量。
fn ensure_bypass_hosts(
    ips: &[Ipv4Addr],
    spec: &super::tun_routes_spec::TunRouteSpec,
    strict_conflict: bool,
    adopt_reused: bool,
) -> std::io::Result<usize> {
    let (dev_luid, _) = iface_by_alias(&spec.dev)?;
    let mut owned = OWNED_BYPASS.lock().unwrap_or_else(|e| e.into_inner());
    let rows = dump_table(AF_INET)?;
    let mut changed = 0usize;
    for &ip in ips {
        // fake-IP 池内的地址只能经 TUN 交给 virtual DNS / 数据面。给它装 `/32 via
        // 原网关`，该地址（可能已分配给某个域名，或是 TUN 自身的 DNS）的连接全部
        // 落进黑洞。这是装 bypass 的唯一入口，在这里兜底。
        if spec.is_fake_ip(&ip) {
            continue;
        }
        let guarded_entry = OwnedBypass {
            host: ip,
            gateway: spec.gateway,
            dev: spec.dev.clone(),
            adopted: false,
        };
        let is_guarded = owned
            .iter()
            .any(|e| e.host == ip && e.gateway == spec.gateway && e.dev == spec.dev);
        match host_route_status(&rows, ip, spec) {
            HostRouteStatus::Reuse => {
                if adopt_reused && !is_guarded {
                    owned.push(OwnedBypass {
                        adopted: true,
                        ..guarded_entry
                    });
                }
                continue;
            }
            HostRouteStatus::Conflict if !is_guarded && strict_conflict => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "bypass {ip} 已有经其他接口或下一跳的 /32 路由，拒绝覆盖（请先移除冲突路由）"
                    ),
                ));
            }
            HostRouteStatus::Conflict if !is_guarded => continue,
            HostRouteStatus::Conflict => {
                // 本轮安装过的 /32 被外部路由守护改写（如 VPN 客户端跟随默认
                // 路由重写 endpoint）：只清掉同目标的冲突行，再恢复自有 bypass。
                for r in &rows {
                    if row_dest(r) == Some((ip, 32)) && !row_is_equivalent_bypass(r, spec) {
                        del_row(r);
                    }
                }
            }
            HostRouteStatus::Missing => {}
        }
        add_row(new_row(dev_luid, ip, 32, spec.gateway, SPLIT_METRIC))
            .map_err(|e| std::io::Error::new(e.kind(), format!("bypass {ip}: {e}")))?;
        if !is_guarded {
            owned.push(guarded_entry);
        }
        changed += 1;
    }
    Ok(changed)
}

/// 安装一批 bypass 主机路由（`ip/32 via 原网关`，上游豁免用）。
///
/// 幂等：已有等效路由复用；只有 ProxyOne 新装的路由进入归属账本，后续
/// `remove_bypass` / `revert` 仅撤销这些自有路由。
pub async fn install_bypass(
    ips: &[Ipv4Addr],
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> std::io::Result<()> {
    ensure_bypass_hosts(ips, spec, true, false).map(|_| ())
}

/// 运行期静态 bypass 守护：修复被外部改写的自有路由；对原本不属于本轮安装
/// 的冲突保持克制。返回本轮修复/补装的数量，供调用方限频记录日志。
pub async fn reassert_static_bypass(
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> std::io::Result<usize> {
    ensure_bypass_hosts(&spec.bypass_hosts, spec, false, false)
}

/// 纯判定：这条路由行是否为 fake-IP 池内地址的残留 bypass。
///
/// 指纹与本程序装的 bypass 完全一致：`/32`、落在 fake-IP 池内、经网关（下一跳
/// 非零）而非 on-link、NETMGMT、metric 与拆分路由同级，且不在 TUN 适配器上。
/// 进程异常退出后归属账本丢失，之后的会话只会复用、不会撤销这类路由；而池内
/// 地址绕过 TUN 永远是黑洞（含 TUN 自身的 DNS 地址），启用与关闭时都按此清理。
fn is_orphan_fake_ip_route(
    dest: Option<(Ipv4Addr, u8)>,
    next_hop_zero: bool,
    protocol: i32,
    metric: u32,
    on_tun: bool,
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> bool {
    match dest {
        Some((ip, 32)) => {
            spec.is_fake_ip(&ip)
                && !next_hop_zero
                && protocol == PROTOCOL_NETMGMT
                && metric == SPLIT_METRIC
                && !on_tun
        }
        _ => false,
    }
}

/// 清理 fake-IP 池内地址的残留 bypass 路由（TUN 启用与关闭时各调用一次）。
///
/// 尽力而为：枚举失败或单条删除失败都不影响调用方。返回确认删除的条数。
pub fn purge_fake_ip_bypass(spec: &super::tun_routes_spec::TunRouteSpec) -> usize {
    let Ok(rows) = dump_table(AF_INET) else {
        return 0;
    };
    let mut purged = 0usize;
    for r in &rows {
        let on_tun = luid_alias(&r.InterfaceLuid).as_deref() == Some(spec.tun_name.as_str());
        if !is_orphan_fake_ip_route(
            row_dest(r),
            row_nexthop_zero(r),
            r.Protocol,
            r.Metric,
            on_tun,
            spec,
        ) {
            continue;
        }
        if try_del_row(r) {
            purged += 1;
        }
    }
    // 账本里不该有池内条目（装路由入口已拒绝）；有则一并丢弃，免得后续按账本重试
    OWNED_BYPASS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|e| !spec.is_fake_ip(&e.host));
    purged
}

/// 移除一批由 ProxyOne 安装的 bypass 主机路由（teardown 用；忽略单条失败）。
pub async fn remove_bypass(
    ips: &[Ipv4Addr],
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> std::io::Result<()> {
    let mut remove = Vec::new();
    let mut kept = Vec::new();
    {
        let mut owned = OWNED_BYPASS.lock().unwrap_or_else(|e| e.into_inner());
        for e in owned.drain(..) {
            if should_remove_owned_bypass(&e, e.host, e.gateway, &e.dev, ips, &spec.bypass_hosts) {
                remove.push(e);
            } else {
                kept.push(e);
            }
        }
    }
    // 直接按账本构造同键路由删除，不依赖刚安装的路由已出现在 dump 中。
    kept.extend(delete_owned_bypasses(&remove).await);
    let mut owned = OWNED_BYPASS.lock().unwrap_or_else(|e| e.into_inner());
    for e in kept {
        if !owned.contains(&e) {
            owned.push(e);
        }
    }
    Ok(())
}

/// 按账本记录的接口、目标、下一跳和 metric 删除自有 bypass。
///
/// `CreateIpForwardEntry2` 返回后路由表枚举存在可见性延迟：紧接着失败回滚时
/// `GetIpForwardTable2` 可能还看不到刚安装的路由。若只按 dump 清理并提前清空
/// 账本，该路由会永久残留。因此这里直接构造创建时的同一行删除；只有明确成功
/// 才从账本移除，其余结果保留给后续 revert 重试。
fn delete_owned_bypass(entry: &OwnedBypass) -> bool {
    let Ok((dev_luid, _)) = iface_by_alias(&entry.dev) else {
        // 物理接口已不存在，其上的路由也已随接口消失。
        return true;
    };
    let row = new_row(dev_luid, entry.host, 32, entry.gateway, SPLIT_METRIC);
    let rc = unsafe { DeleteIpForwardEntry2(&row) };
    // 只有 ERROR_SUCCESS 才确认删除。路由刚创建时可能短暂不可见，
    // ERROR_NOT_FOUND 不能当作已删除，否则同样会清掉账本并留下残留。
    rc == 0
}

/// 按账本删除自有 bypass；刚创建的路由可能存在短暂枚举/删除可见性延迟，
/// 因此短暂重试。返回仍未能确认删除的条目，供调用方保留在账本中稍后重试。
async fn delete_owned_bypasses(entries: &[OwnedBypass]) -> Vec<OwnedBypass> {
    let mut pending = entries.to_vec();
    for attempt in 0..10 {
        pending.retain(|e| !delete_owned_bypass(e));
        if pending.is_empty() {
            break;
        }
        if attempt + 1 < 10 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    pending
}

/// 出现于前转表的、属于 dev 接口的路由行。
fn iface_rows<'a>(rows: &'a [MIB_IPFORWARD_ROW2], dev: &str) -> Vec<&'a MIB_IPFORWARD_ROW2> {
    rows.iter()
        .filter(|r| luid_alias(&r.InterfaceLuid).as_deref() == Some(dev))
        .collect()
}

/// IPv4 默认路由探测 → (网关, 出口接口, on-link 前缀长度)。
///
/// 选 NextHop 非零、metric 最小的 `0.0.0.0/0` 行；on-link 前缀取同接口
/// Gateway=0 网段行（找不到回退 24）——语义与 Linux 的 `/proc/net/route` 解析一致。
pub fn detect_default() -> Option<(Ipv4Addr, String, u8)> {
    let rows = dump_table(AF_INET).ok()?;
    let mut best: Option<(&MIB_IPFORWARD_ROW2, Ipv4Addr, String)> = None;
    for r in &rows {
        if row_dest(r) != Some((Ipv4Addr::UNSPECIFIED, 0)) || row_nexthop_zero(r) {
            continue;
        }
        let gw = sock4_ip(&r.NextHop)?;
        let Some(alias) = luid_alias(&r.InterfaceLuid) else {
            continue;
        };
        match &best {
            Some((cur, _, _)) if cur.Metric <= r.Metric => {}
            _ => best = Some((r, gw, alias)),
        }
    }
    let (_row, gw, dev) = best?;
    let mut onlink = 24u8;
    for r in iface_rows(&rows, &dev) {
        if let Some((dst, plen)) = row_dest(r)
            && plen > 0
            && plen < 32
            && dst != gw
            && row_nexthop_zero(r)
        {
            onlink = plen;
            break;
        }
    }
    Some((gw, dev, onlink))
}

/// 构造一条待安装的路由行。
fn new_row(
    luid: NET_LUID_LH,
    dst: Ipv4Addr,
    plen: u8,
    nexthop: Ipv4Addr,
    metric: u32,
) -> MIB_IPFORWARD_ROW2 {
    let mut row: MIB_IPFORWARD_ROW2 = unsafe { std::mem::zeroed() };
    unsafe { InitializeIpForwardEntry(&mut row) };
    row.InterfaceLuid = luid;
    row.DestinationPrefix.Prefix = sock4(dst);
    row.DestinationPrefix.PrefixLength = plen;
    row.NextHop = if nexthop == Ipv4Addr::UNSPECIFIED {
        sock4_zero()
    } else {
        sock4(nexthop)
    };
    row.SitePrefixLength = 0;
    row.ValidLifetime = INFINITE_LIFETIME;
    row.PreferredLifetime = INFINITE_LIFETIME;
    row.Metric = metric;
    row.Protocol = PROTOCOL_NETMGMT;
    row
}

/// 幂等安装：先删同键路由（忽略错误）再装。
fn add_row(row: MIB_IPFORWARD_ROW2) -> std::io::Result<()> {
    unsafe {
        let _ = DeleteIpForwardEntry2(&row);
        let rc = CreateIpForwardEntry2(&row);
        // 5010 = ERROR_OBJECT_ALREADY_EXISTS（并发安装视为成功）
        if rc == 0 || rc == 5010 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(rc as i32))
        }
    }
}

fn del_row(row: &MIB_IPFORWARD_ROW2) {
    let _ = try_del_row(row);
}

/// 删除一条路由，返回是否明确成功。
fn try_del_row(row: &MIB_IPFORWARD_ROW2) -> bool {
    unsafe { DeleteIpForwardEntry2(row) == 0 }
}

/// 安装分两段：[`pre_apply`]（bypass host 路由，不依赖 TUN 设备）与
/// [`post_apply`]（拆分默认路由，需要设备就绪）。
///
/// pre 先于数据面执行：bypass 路由比拆分路由更具体，数据面一起、旁路立即生效，
/// 与 Linux 版「fwmark 规则/旁路表先行」的空窗消除语义对应。
pub async fn pre_apply(spec: &super::tun_routes_spec::TunRouteSpec) -> std::io::Result<()> {
    ensure_bypass_hosts(&spec.bypass_hosts, spec, true, true).map(|_| ())
}

/// 设备就绪后的安装段：拆分默认路由（绑定 TUN 适配器 LUID）。
///
/// wintun 适配器「别名可枚举」不等于「IP 栈已就绪」：实测刚创建的适配器上
/// `CreateIpForwardEntry2` 会瞬时返回 `ERROR_NOT_FOUND(1168)`（重跑即好）。
/// 故对这类瞬时错误做有限重试，避免 TUN 启用偶发失败。
pub async fn post_apply(spec: &super::tun_routes_spec::TunRouteSpec) -> std::io::Result<()> {
    const TRANSIENT_TRIES: usize = 25;
    const TRANSIENT_MS: u64 = 200;
    let mut tun = None;
    for _ in 0..ADAPTER_WAIT_POLLS {
        if let Ok(pair) = iface_by_alias(&spec.tun_name) {
            tun = Some(pair);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(ADAPTER_WAIT_MS)).await;
    }
    let (tun_luid, _) = tun.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "TUN 适配器 {} 未就绪（数据面未启动或创建失败）",
                spec.tun_name
            ),
        )
    })?;
    for dst in [Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(128, 0, 0, 0)] {
        let mut last: Option<std::io::Error> = None;
        let mut done = false;
        for _ in 0..TRANSIENT_TRIES {
            match add_row(new_row(
                tun_luid,
                dst,
                1,
                Ipv4Addr::UNSPECIFIED,
                SPLIT_METRIC,
            )) {
                Ok(()) => {
                    done = true;
                    break;
                }
                // ERROR_NOT_FOUND(1168) / ERROR_NOT_SUPPORTED(50)：适配器刚创建、栈未就绪
                Err(e) if matches!(e.raw_os_error(), Some(1168) | Some(50)) => {
                    last = Some(e);
                    tokio::time::sleep(std::time::Duration::from_millis(TRANSIENT_MS)).await;
                }
                Err(e) => {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!("split route {dst}/1: {e}"),
                    ));
                }
            }
        }
        if !done {
            let e = last.unwrap_or_else(|| std::io::Error::other("split route 重试耗尽"));
            return Err(std::io::Error::new(
                e.kind(),
                format!("split route {dst}/1: {e}"),
            ));
        }
    }
    Ok(())
}

/// 逆序卸载：移除 TUN 适配器上的 `/1` 拆分路由，并撤销 ProxyOne 自己安装的
/// `/32` bypass。启用前原本就存在、仅被 adopted 纳入守护的路由不删除（即使
/// 运行期曾被守护修复，也保留其物理绕行语义）；适配器可能已随进程死亡销毁，
/// 单条删除失败全部忽略。
pub async fn revert(spec: &super::tun_routes_spec::TunRouteSpec) -> std::io::Result<()> {
    let owned_now = std::mem::take(&mut *OWNED_BYPASS.lock().unwrap_or_else(|e| e.into_inner()));
    let (to_delete, adopted): (Vec<_>, Vec<_>) = owned_now.into_iter().partition(|e| !e.adopted);
    let still_owned = delete_owned_bypasses(&to_delete).await;
    let mut owned = OWNED_BYPASS.lock().unwrap_or_else(|e| e.into_inner());
    for e in still_owned {
        if !owned.contains(&e) {
            owned.push(e);
        }
    }
    drop(adopted);
    drop(owned);

    let rows = dump_table(AF_INET)?;
    for r in &rows {
        let Some((_, plen)) = row_dest(r) else {
            continue;
        };
        let alias = luid_alias(&r.InterfaceLuid).unwrap_or_default();
        // 拆分路由：挂在 TUN 适配器上的 /1
        if plen == 1 && alias == spec.tun_name {
            del_row(r);
        }
    }
    Ok(())
}

/// TUN 启用前置检查（只读）：外来 TUN/VPN 已接管默认流量时拒绝启用。
///
/// Windows 上没有策略路由，冲突判据收敛为两条（fail-closed）：
/// 1. 已存在 `0/1` 或 `128.0.0.0/1` 拆分路由且不在本程序适配器上；
/// 2. 默认路由（`0.0.0.0/0` 且 NextHop 非零）的出口是 tun 型适配器
///    （描述词匹配；LUID → GUID → 注册表 DriverDesc 精确映射）。
pub async fn preflight(
    cfg: &crate::config::TunConfig,
) -> std::io::Result<super::tun_conflict::Verdict> {
    let mut verdict = super::tun_conflict::Verdict::default();
    let rows = dump_table(AF_INET)?;

    for r in &rows {
        let Some((dst, plen)) = row_dest(r) else {
            continue;
        };
        if plen == 1 && (dst == Ipv4Addr::UNSPECIFIED || dst == Ipv4Addr::new(128, 0, 0, 0)) {
            let alias = luid_alias(&r.InterfaceLuid).unwrap_or_default();
            if alias != cfg.tun_name {
                verdict.conflicts.push(format!(
                    "已存在拆分路由 {dst}/1（适配器 {alias}，其他 TUN/VPN 可能正在接管默认流量）"
                ));
            }
        }
    }

    // 默认路由出口是否为 tun 型适配器；同轮记录共存项
    for r in &rows {
        if row_dest(r) != Some((Ipv4Addr::UNSPECIFIED, 0)) {
            continue;
        }
        let Some(alias) = luid_alias(&r.InterfaceLuid) else {
            continue;
        };
        if alias == cfg.tun_name {
            continue;
        }
        let Some(desc) = iface_desc(&r.InterfaceLuid) else {
            continue;
        };
        if !is_tun_desc(&desc) {
            continue;
        }
        if row_nexthop_zero(r) {
            verdict
                .conflicts
                .push(format!("默认路由正由 tun 型适配器 {alias}（{desc}）接管"));
        } else {
            verdict
                .coexisting
                .push(format!("{alias}（{desc}）未接管默认流量，可共存"));
        }
    }
    Ok(verdict)
}

/// 默认路由出口适配器的描述（DriverDesc），经 GUID 精确映射。
///
/// 注册表适配器类 GUID 下每项带 `NetCfgInstanceId`（形如 `{GUID}`）与
/// `DriverDesc`；LUID → GUID 用 `ConvertInterfaceLuidToGuid`，因此别名与描述
/// 无需猜测关联（Wintun 的 FriendlyName 与 DriverDesc 完全不同词）。
fn iface_desc(luid: &NET_LUID_LH) -> Option<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::ConvertInterfaceLuidToGuid;
    use windows_sys::core::GUID;
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;

    let mut guid: GUID = unsafe { std::mem::zeroed() };
    let rc = unsafe { ConvertInterfaceLuidToGuid(luid, &mut guid) };
    if rc != 0 {
        return None;
    }
    let guid_s = format!(
        "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7]
    );

    const CLASS: &str =
        r"SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}";
    let hk = RegKey::predef(HKEY_LOCAL_MACHINE);
    let root = hk.open_subkey(CLASS).ok()?;
    for key in root.enum_keys().flatten() {
        let Ok(sub) = root.open_subkey(&key) else {
            continue;
        };
        let Ok(id) = sub.get_value::<String, _>("NetCfgInstanceId") else {
            continue;
        };
        if id.eq_ignore_ascii_case(&guid_s)
            && let Ok(desc) = sub.get_value::<String, _>("DriverDesc")
        {
            return Some(desc);
        }
    }
    None
}

/// 描述是否为已知 TUN 驱动。
fn is_tun_desc(desc: &str) -> bool {
    const KEYWORDS: [&str; 10] = [
        "wintun",
        "tap-",
        "tap windows",
        "wireguard",
        "openvpn",
        "tailscale",
        "cloudflare",
        "sing-box",
        "singbox",
        "userspace tunnel",
    ];
    let lower = desc.to_ascii_lowercase();
    KEYWORDS.iter().any(|k| lower.contains(k))
}

/// 本机是否存在全局 IPv6 默认路由（IPv6 泄漏告警用）。
pub fn ipv6_has_default_route() -> bool {
    dump_table(AF_INET6)
        .map(|rows| {
            rows.iter().any(|r| {
                unsafe {
                    r.DestinationPrefix.Prefix.si_family == AF_INET6
                        && r.DestinationPrefix.PrefixLength == 0
                        && r.InterfaceLuid.Value != 1 // 排除 loopback (ifIndex 1)
                }
            })
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sock4_roundtrip() {
        let s = sock4(Ipv4Addr::new(192, 168, 1, 59));
        assert_eq!(sock4_ip(&s), Some(Ipv4Addr::new(192, 168, 1, 59)));
        assert_eq!(sock4_ip(&sock4_zero()), Some(Ipv4Addr::UNSPECIFIED));
        // IPv6 家族读不出 IPv4
        let mut v6: SOCKADDR_INET = unsafe { std::mem::zeroed() };
        v6.si_family = AF_INET6;
        assert_eq!(sock4_ip(&v6), None);
    }

    #[test]
    fn new_row_fields() {
        let luid: NET_LUID_LH = unsafe { std::mem::zeroed() };
        let row = new_row(
            luid,
            Ipv4Addr::new(128, 0, 0, 0),
            1,
            Ipv4Addr::UNSPECIFIED,
            1,
        );
        assert_eq!(row.DestinationPrefix.PrefixLength, 1);
        assert_eq!(row.Metric, SPLIT_METRIC);
        assert_eq!(row.Protocol, PROTOCOL_NETMGMT);
        assert_eq!(row.ValidLifetime, INFINITE_LIFETIME);
        assert!(row_nexthop_zero(&row));
    }

    #[test]
    fn bypass_host_classification_never_overwrites_conflicts() {
        assert_eq!(classify_host_routes([]), HostRouteStatus::Missing);
        assert_eq!(
            classify_host_routes([(32, true)]),
            HostRouteStatus::Reuse,
            "已存在经原网关、原接口的正确 /32 时应复用，不能重新认领所有权"
        );
        assert_eq!(
            classify_host_routes([(32, false)]),
            HostRouteStatus::Conflict,
            "同目标但接口或下一跳不同，必须拒绝覆盖"
        );
        assert_eq!(
            classify_host_routes([(32, true), (32, false)]),
            HostRouteStatus::Conflict,
            "同时存在等效与冲突路由时也不能假定实际选路一定安全"
        );
        assert_eq!(
            classify_host_routes([(24, false), (16, false)]),
            HostRouteStatus::Missing,
            "更短前缀不与该 /32 冲突"
        );
    }

    #[test]
    fn orphan_fake_ip_route_matches_only_our_fingerprint() {
        use crate::platform::tun_routes_spec::TunRouteSpec;

        let spec = TunRouteSpec {
            tun_name: "proxyone".into(),
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            dev: "以太网".into(),
            fwmark: 0,
            table: 0,
            bypass_hosts: vec![],
            bypass_prefixes: vec![],
            auto_bypass_direct: false,
            prio: 0,
            onlink_prefix: 24,
            fake_ip_pool: "198.18.0.0/15".parse().unwrap(),
        };
        let fake = Some((Ipv4Addr::new(198, 18, 0, 1), 32));
        // 真机残留：198.18.0.1/32 via 192.168.1.1，NETMGMT，metric 1
        assert!(is_orphan_fake_ip_route(
            fake,
            false,
            PROTOCOL_NETMGMT,
            SPLIT_METRIC,
            false,
            &spec
        ));
        // 池外地址 / 非 /32 / on-link / 其他来源或度量 / TUN 适配器自带的行 / 非IPv4 都不算
        for (dest, zero, protocol, metric, on_tun) in [
            (
                Some((Ipv4Addr::new(172, 64, 229, 88), 32)),
                false,
                PROTOCOL_NETMGMT,
                SPLIT_METRIC,
                false,
            ),
            (
                Some((Ipv4Addr::new(198, 18, 0, 0), 30)),
                false,
                PROTOCOL_NETMGMT,
                SPLIT_METRIC,
                false,
            ),
            (fake, true, PROTOCOL_NETMGMT, SPLIT_METRIC, false),
            (fake, false, 2, SPLIT_METRIC, false),
            (fake, false, PROTOCOL_NETMGMT, 25, false),
            (fake, false, PROTOCOL_NETMGMT, SPLIT_METRIC, true),
            (None, false, PROTOCOL_NETMGMT, SPLIT_METRIC, false),
        ] {
            assert!(
                !is_orphan_fake_ip_route(dest, zero, protocol, metric, on_tun, &spec),
                "不应清理：{dest:?} next_hop_zero={zero} protocol={protocol} metric={metric} on_tun={on_tun}"
            );
        }
    }

    #[test]
    fn dynamic_bypass_cleanup_keeps_static_targets_and_foreign_routes() {
        let entry = OwnedBypass {
            host: Ipv4Addr::new(39, 107, 90, 188),
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            dev: "以太网".into(),
            adopted: false,
        };
        let stale = [entry.host];

        assert!(
            !should_remove_owned_bypass(
                &entry,
                entry.host,
                entry.gateway,
                &entry.dev,
                &stale,
                &stale
            ),
            "仍是静态 bypass_cidrs 目标时，动态豁免收敛不能撤掉路由"
        );
        assert!(
            should_remove_owned_bypass(&entry, entry.host, entry.gateway, &entry.dev, &stale, &[]),
            "只属于旧动态集合的自有路由可以撤下"
        );
        assert!(
            !should_remove_owned_bypass(
                &entry,
                entry.host,
                Ipv4Addr::new(192, 168, 1, 254),
                &entry.dev,
                &stale,
                &[],
            ),
            "下一跳已被外部改写时不能按旧账本删除"
        );
        assert!(
            !should_remove_owned_bypass(&entry, entry.host, entry.gateway, "WLAN", &stale, &[]),
            "接口已被外部改写时不能按旧账本删除"
        );
        let adopted = OwnedBypass {
            adopted: true,
            ..entry
        };
        assert!(
            !should_remove_owned_bypass(
                &adopted,
                adopted.host,
                adopted.gateway,
                &adopted.dev,
                &stale,
                &[]
            ),
            "原本已存在的 adopted 路由只守护、不在撤销时删除"
        );
    }

    #[test]
    fn tun_desc_keywords() {
        assert!(is_tun_desc("Wintun Userspace Tunnel"));
        assert!(is_tun_desc("TAP-Windows Adapter V9"));
        assert!(is_tun_desc("WireGuard Tunnel"));
        assert!(!is_tun_desc("Intel(R) Ethernet Connection"));
        assert!(!is_tun_desc("Realtek PCIe GbE Family Controller"));
    }

    /// 读取本机真实路由状态并打印。手工验证用：
    /// `cargo test -p proxyone-core real_route_state_win -- --ignored --nocapture`
    #[test]
    #[ignore = "读取本机真实路由状态"]
    fn real_route_state_win() {
        let rows = dump_table(AF_INET).expect("dump");
        println!("共 {} 条 IPv4 路由", rows.len());
        for r in &rows {
            if let Some((dst, plen)) = row_dest(r) {
                println!(
                    "{dst}/{plen} via {:?} if={:?} metric={} proto={}",
                    sock4_ip(&r.NextHop),
                    luid_alias(&r.InterfaceLuid),
                    r.Metric,
                    r.Protocol
                );
            }
        }
        println!("默认路由探测：{:?}", detect_default());
        println!("IPv6 默认路由存在：{}", ipv6_has_default_route());
        // 真机 preflight 判定（本机 wgtun3 在线，预期 conflicts 为空 / 有共存项）
        let cfg = crate::config::TunConfig::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let verdict = rt.block_on(preflight(&cfg));
        println!("preflight 判定：{verdict:#?}");
        // LUID→GUID→注册表描述的精确映射（实测 wgtun3 ↔ Wintun Userspace Tunnel）
        let rows = dump_table(AF_INET).expect("dump");
        for r in &rows {
            if row_dest(r) == Some((Ipv4Addr::UNSPECIFIED, 0)) && !row_nexthop_zero(r) {
                let alias = luid_alias(&r.InterfaceLuid);
                println!(
                    "默认路由出口 {alias:?} 的驱动描述：{:?}（tun 型？{}）",
                    iface_desc(&r.InterfaceLuid),
                    iface_desc(&r.InterfaceLuid)
                        .as_deref()
                        .map(is_tun_desc)
                        .unwrap_or(false)
                );
            }
        }
    }
}
