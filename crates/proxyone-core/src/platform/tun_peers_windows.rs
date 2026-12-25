//! 上游进程的节点 IP 嗅探（Windows 上游豁免的数据来源）。
//!
//! 本机回环上游（clash/fmclient 等代理客户端）的「远端节点服务器」无法从
//! proxyone 侧获知，但其 **TCP 连接本身可观测**：`GetExtendedTcpTable` 带
//! OWNER_PID 的两张表能把「监听 7890 的进程」与「该进程已建立的出站连接
//! 远端 IP」关联起来——那就是当前节点服务器，对其装 `/32 via 原网关`
//! bypass 路由即可让上游出站绕开 TUN（详见设计 §3.2 方案 A）。
//!
//! 已知边界：
//! - 仅覆盖 **TCP 类节点**（vmess/vless/trojan/ss over TCP 等）；UDP 类节点
//!   （hysteria/tuic）的远端不在 TCP 表内；
//! - 周期嗅探只统计 `ESTABLISHED` 状态的连接，且只覆盖采样时在线的节点——
//!   豁免生效前的出站仍会被 TUN 捕获，由 [`crate::platform::tun_guard`] 逐流
//!   拦截补位（那边不过滤状态）；
//! - 局域网/回环/链路本地目的不参与豁免（它们本来就不进 TUN）。

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_CONNECTIONS, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;

/// 连接表中的一行（已解码为主机序），供 [`crate::platform::tun_guard`] 做纯逻辑判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnRow {
    pub local: Ipv4Addr,
    pub local_port: u16,
    pub remote: Ipv4Addr,
    pub remote_port: u16,
    pub pid: u32,
}

/// 监听指定端口的进程 PID（`端口 → PID`；一个端口可能被多进程监听，取全部）。
pub fn listener_pids(ports: &[u16]) -> std::io::Result<BTreeMap<u16, Vec<u32>>> {
    let want: std::collections::BTreeSet<u16> = ports.iter().copied().collect();
    let mut out: BTreeMap<u16, Vec<u32>> = BTreeMap::new();
    for row in owner_pid_rows(TCP_TABLE_OWNER_PID_LISTENER)? {
        let port = row_port(row.dwLocalPort);
        if want.contains(&port) {
            let pids = out.entry(port).or_default();
            if !pids.contains(&row.dwOwningPid) {
                pids.push(row.dwOwningPid);
            }
        }
    }
    Ok(out)
}

/// 某 PID 全部 ESTABLISHED 出站连接的远端 IPv4（去重、剔除非公网目标）。
pub fn pid_established_peers(pid: u32) -> std::io::Result<Vec<Ipv4Addr>> {
    let mut out = Vec::new();
    for row in owner_pid_rows(TCP_TABLE_OWNER_PID_CONNECTIONS)? {
        if row.dwOwningPid != pid || row.dwState != MIB_TCP_STATE_ESTAB as u32 {
            continue;
        }
        let ip = row_remote_ip(row.dwRemoteAddr);
        if is_global_target(ip) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out.sort();
    Ok(out)
}

/// 全部 TCP 连接（不含监听），**不过滤状态**。
///
/// 逐流拦截用：tun2proxy 在收到 SYN 时就向引擎发起 CONNECT，此时发起方套接字
/// 还是 `SYN_SENT`，只看 `ESTABLISHED` 会漏掉环路的第一跳。
pub fn connection_rows() -> std::io::Result<Vec<ConnRow>> {
    Ok(owner_pid_rows(TCP_TABLE_OWNER_PID_CONNECTIONS)?
        .into_iter()
        .map(|r| ConnRow {
            local: row_remote_ip(r.dwLocalAddr),
            local_port: row_port(r.dwLocalPort),
            remote: row_remote_ip(r.dwRemoteAddr),
            remote_port: row_port(r.dwRemotePort),
            pid: r.dwOwningPid,
        })
        .collect())
}

/// 拉一张 OWNER_PID TCP 表（自带 size 探测重试）。
fn owner_pid_rows(
    class: windows_sys::Win32::NetworkManagement::IpHelper::TCP_TABLE_CLASS,
) -> std::io::Result<Vec<MIB_TCPROW_OWNER_PID>> {
    unsafe {
        let mut size: u32 = 16 * 1024;
        loop {
            let mut buf = vec![0u8; size as usize];
            let rc = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut _,
                &mut size,
                0,
                AF_INET as u32,
                class,
                0,
            );
            if rc == 122 {
                // ERROR_INSUFFICIENT_BUFFER：按返回的所需大小重试
                continue;
            }
            if rc != 0 {
                return Err(std::io::Error::from_raw_os_error(rc as i32));
            }
            let table = buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
            let n = (*table).dwNumEntries as usize;
            return Ok(std::slice::from_raw_parts((*table).table.as_ptr(), n).to_vec());
        }
    }
}

/// 行内的 IPv4。`dwLocalAddr` / `dwRemoteAddr` 是按网络序存放的 4 字节（内存布局
/// 即地址字节序），直接按 u32 内存字节解释——不能用 `to_be_bytes()`（那会反转）。
fn row_remote_ip(dw: u32) -> Ipv4Addr {
    Ipv4Addr::from(dw.to_ne_bytes())
}

/// 行内的端口。`dwLocalPort` 低 16 位按网络序（htons）存放，转主机序即得。
fn row_port(dw: u32) -> u16 {
    ((dw & 0xffff) as u16).swap_bytes()
}

/// 豁免目标筛选：公网单播地址（回环/私网/链路本地/组播不进 TUN，无需豁免）。
fn is_global_target(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_fields_decode_network_order() {
        // 内核以网络序 4 字节存放 192.168.1.59：内存布局 [192,168,1,59]，
        // 按 little-endian u32 读出后再按内存字节还原必须得回原地址
        let bytes = [192u8, 168, 1, 59];
        let dw = u32::from_ne_bytes(bytes);
        assert_eq!(row_remote_ip(dw), Ipv4Addr::new(192, 168, 1, 59));
        // 真机回归：fmclient 曾被误解析为 1.0.0.127（应为 127.0.0.1 的回环连接）
        let lo = u32::from_ne_bytes([127, 0, 0, 1]);
        assert_eq!(row_remote_ip(lo), Ipv4Addr::new(127, 0, 0, 1));
        // 端口：内核存 htons(7890) 的数值 = 0xD21E，swap 后得 0x1ED2 = 7890
        assert_eq!(row_port(0xD21Eu32), 7890);
    }

    #[test]
    fn global_target_filter() {
        assert!(is_global_target("39.107.90.188".parse().unwrap()));
        assert!(!is_global_target("127.0.0.1".parse().unwrap()));
        assert!(!is_global_target("192.168.1.1".parse().unwrap()));
        assert!(!is_global_target("10.0.0.33".parse().unwrap()));
        assert!(!is_global_target("172.16.5.5".parse().unwrap()));
        assert!(!is_global_target("169.254.1.1".parse().unwrap()));
        assert!(!is_global_target("224.0.0.251".parse().unwrap()));
    }

    /// 读取本机真实 TCP 表。手工验证：
    /// `cargo test -p proxyone-core real_tcp_tables -- --ignored --nocapture`
    #[test]
    #[ignore = "读取本机真实 TCP 表"]
    fn real_tcp_tables() {
        let listeners = listener_pids(&[7890, 8890]).expect("listener table");
        println!("监听 7890/8890 的进程：{listeners:?}");
        for pids in listeners.values() {
            for pid in pids {
                let peers = pid_established_peers(*pid).expect("connections table");
                println!("PID {pid} 的已建立出站远端：{peers:?}");
            }
        }
    }

    /// 逐流拦截在每个新目的地上取一次连接表；在真机上量一下单次开销。
    /// `cargo test -p proxyone-core connection_rows_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "读取本机真实 TCP 表"]
    fn connection_rows_cost() {
        let t0 = std::time::Instant::now();
        let rows = connection_rows().expect("connections table");
        let first = t0.elapsed();
        let t1 = std::time::Instant::now();
        for _ in 0..100 {
            let _ = connection_rows().expect("connections table");
        }
        let avg = t1.elapsed() / 100;
        println!("连接表 {} 行：首次 {first:?}，之后平均 {avg:?}", rows.len());
    }
}
