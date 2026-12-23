//! TUN 期间的系统 DNS 接管（Windows）。
//!
//! Linux 上拆分路由天然把 53 端口抓进 TUN；Windows 的系统解析器按适配器选 DNS，
//! 必须显式把 TUN 适配器设为解析出口。要点（对应设计 §3.4 / §6 风险清单）：
//! - 只改 **TUN 适配器自身**的 DNS，不碰物理适配器——适配器随进程死亡销毁，
//!   其 DNS 配置随之消失，「还原失败导致断网」的风险面因此收敛为缓存残留；
//! - 启停各做一次 DNS 缓存刷新（`ipconfig /flushdns`），否则旧缓存里的真实 IP
//!   会让域名绕过 fake-IP（自检 `dns_hijacked=false` 的 Windows 主因）；
//! - 查询流向：适配器 DNS 指向 fake-IP 池内地址 → 该地址被拆分路由抓进 TUN →
//!   virtual DNS 回 fake-IP。
//!
//! 需要管理员（与建适配器同一权限面，由启用方保证）。

use windows_sys::Win32::NetworkManagement::IpHelper::ConvertInterfaceAliasToLuid;

/// TUN 适配器承载 DNS 用的占位地址（fake-IP 池 198.18.0.0/15 的首个可用地址；
/// 该地址本身不需要可达——查询包被拆分路由抓进 TUN 后由 virtual DNS 应答）。
pub const TUN_DNS_ADDR: &str = "198.18.0.1";

/// 把 TUN 适配器的 DNS 设为 [`TUN_DNS_ADDR`]。
///
/// 用 `netsh`（管理员工具，tproxy-config 同款命令的动态加载版是优化项）：
/// `netsh interface ip set dns "<别名>" static <地址>`。
pub fn set_tun_dns(alias: &str) -> std::io::Result<()> {
    run_netsh(&[
        "interface",
        "ip",
        "set",
        "dns",
        alias,
        "static",
        TUN_DNS_ADDR,
    ])
}

/// 适配器存在时的 DNS 还原：清空静态 DNS（TUN 适配器的 DNS 本就是接管期产物）。
pub fn clear_tun_dns(alias: &str) -> std::io::Result<()> {
    run_netsh(&[
        "interface",
        "ip",
        "set",
        "dns",
        alias,
        "source",
        "static",
        "addr",
        "none",
    ])
}

/// 刷新系统 DNS 缓存（启停都要做：旧缓存里的真实 IP 会绕过 fake-IP）。
pub fn flush_dns_cache() -> std::io::Result<()> {
    run_simple("ipconfig", &["/flushdns"])
}

fn run_netsh(args: &[&str]) -> std::io::Result<()> {
    run_simple("netsh", args)
}

fn run_simple(prog: &str, args: &[&str]) -> std::io::Result<()> {
    let out = std::process::Command::new(prog).args(args).output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "{prog} {} 失败: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// 适配器别名是否已存在（DNS 接管前置检查；复用 LUID 转换的报错语义）。
pub fn adapter_exists(alias: &str) -> bool {
    let wide: Vec<u16> = alias.encode_utf16().chain(std::iter::once(0)).collect();
    let mut luid: windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH =
        unsafe { std::mem::zeroed() };
    unsafe { ConvertInterfaceAliasToLuid(wide.as_ptr(), &mut luid) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tun_dns_addr_is_in_default_pool() {
        let ip: std::net::Ipv4Addr = TUN_DNS_ADDR.parse().unwrap();
        let pool: cidr::Ipv4Cidr = "198.18.0.0/15".parse().unwrap();
        assert!(pool.contains(&ip));
    }

    #[test]
    fn adapter_exists_probe_safe() {
        // 只验证探测安全；本机 "Loopback Pseudo-Interface 1" 恒存在
        assert!(adapter_exists("Loopback Pseudo-Interface 1"));
        assert!(!adapter_exists("__no_such_adapter_proxyone__"));
    }
}
