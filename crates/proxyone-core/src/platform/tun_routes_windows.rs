//! TUN 路由管理（Windows IP Helper 薄胶水）。
//!
//! 与 Linux 的对应关系（没有策略路由/fwmark/多表，全部收敛为前缀路由）：
//! - 拆分默认路由：`0.0.0.0/1 + 128.0.0.0/1` → TUN 适配器（metric 1），前缀比
//!   `0.0.0.0/0` 更具体，必然优先匹配。路由绑定 TUN 适配器的 LUID——wintun 适配
//!   随进程死亡销毁，内核自动移除挂在它身上的路由，fail-open 语义与 Linux 的
//!   「设备绑定路由」一致；
//! - bypass host：`<host>/32` 经原网关（比 /1 更具体，必然旁路 TUN）；
//! - `pre_apply` 装 bypass（先于数据面，消除上游解析空窗），`post_apply` 装
//!   拆分路由（设备就绪后）；
//! - `preflight` 检查外来 TUN/VPN 是否已接管默认流量（fail-closed）。
//!
//! API 全部走 IpHelper（`GetIpForwardTable2`/`CreateIpForwardEntry2`）：
//! 非**提权进程调用 `Get-NetAdapter` 等 cmdlet 会被拒绝（实测），而 IP Helper
//! 读取无需特权；写入仍要求管理员（由提权的 tun-worker 承载）。

use std::net::Ipv4Addr;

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

/// 安装一批 bypass 主机路由（`ip/32 via 原网关`，上游豁免用）。
///
/// 幂等：与 `pre_apply` 共用同一 `add_row` 路径；`revert` 按「/32 + 下一跳
/// == 原网关 + dev 接口」模式回收，无需单独清理表。
pub async fn install_bypass(
    ips: &[Ipv4Addr],
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> std::io::Result<()> {
    let (dev_luid, _) = iface_by_alias(&spec.dev)?;
    for ip in ips {
        add_row(new_row(dev_luid, *ip, 32, spec.gateway, SPLIT_METRIC))
            .map_err(|e| std::io::Error::new(e.kind(), format!("bypass {ip}: {e}")))?;
    }
    Ok(())
}

/// 移除一批 bypass 主机路由（teardown 用；忽略单条失败）。
pub async fn remove_bypass(
    ips: &[Ipv4Addr],
    spec: &super::tun_routes_spec::TunRouteSpec,
) -> std::io::Result<()> {
    let rows = dump_table(AF_INET)?;
    for r in &rows {
        let Some((dst, plen)) = row_dest(r) else {
            continue;
        };
        if plen == 32
            && ips.contains(&dst)
            && sock4_ip(&r.NextHop) == Some(spec.gateway)
            && luid_alias(&r.InterfaceLuid).as_deref() == Some(spec.dev.as_str())
        {
            del_row(r);
        }
    }
    Ok(())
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
    unsafe {
        let _ = DeleteIpForwardEntry2(row);
    }
}

/// 安装分两段：[`pre_apply`]（bypass host 路由，不依赖 TUN 设备）与
/// [`post_apply`]（拆分默认路由，需要设备就绪）。
///
/// pre 先于数据面执行：bypass 路由比拆分路由更具体，数据面一起、旁路立即生效，
/// 与 Linux 版「fwmark 规则/旁路表先行」的空窗消除语义对应。
pub async fn pre_apply(spec: &super::tun_routes_spec::TunRouteSpec) -> std::io::Result<()> {
    let (dev_luid, _) = iface_by_alias(&spec.dev)?;
    for host in &spec.bypass_hosts {
        add_row(new_row(dev_luid, *host, 32, spec.gateway, SPLIT_METRIC))
            .map_err(|e| std::io::Error::new(e.kind(), format!("bypass {host}: {e}")))?;
    }
    Ok(())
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

/// 逆序卸载。全部忽略错误：适配器可能已随进程死亡销毁。
pub async fn revert(spec: &super::tun_routes_spec::TunRouteSpec) -> std::io::Result<()> {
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
        // bypass：dev 上经原网关的 /32
        if plen == 32 && sock4_ip(&r.NextHop) == Some(spec.gateway) && alias == spec.dev {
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
