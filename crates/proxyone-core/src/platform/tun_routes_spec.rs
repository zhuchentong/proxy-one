//! [`TunRouteSpec`]：路由安装规格、默认路由探测与解析的纯逻辑（跨平台）。

use std::net::Ipv4Addr;

pub const RULE_PRIO: u32 = 5000;

/// 路由安装规格：从 [`crate::config::TunConfig`] + 本机默认路由探测构建。
#[derive(Debug, Clone, PartialEq)]
pub struct TunRouteSpec {
    pub tun_name: String,
    pub gateway: Ipv4Addr,
    pub dev: String,
    pub fwmark: u32,
    pub table: u32,
    /// 需要旁路 TUN 的 /32 主机路由目标（如 WireGuard endpoint）。
    pub bypass_hosts: Vec<Ipv4Addr>,
    /// fwmark 规则优先级。
    pub prio: u32,
    /// 网关所在 on-link 网段前缀长度（从 /proc/net/route 的 Mask 解析）。
    pub onlink_prefix: u8,
    /// fake-IP 池：virtual DNS 分配假地址的范围。
    ///
    /// 池内地址只能经 TUN 交给 virtual DNS / 数据面处理，任何让它们绕过 TUN 的
    /// 主机路由都是黑洞。Windows 的上游豁免与残留路由清理都据此判定。
    pub fake_ip_pool: cidr::Ipv4Cidr,
}

/// 解析配置里的 fake-IP 池；非法时回退默认池。
///
/// 启用配置在加载时已被 `config.rs` 纠正过，这里只是兜底，保证调用方拿到的
/// 一定是一个可用的池。
pub fn fake_ip_pool_from_config(raw: &str) -> cidr::Ipv4Cidr {
    raw.parse().unwrap_or_else(|_| {
        crate::config::TunConfig::default()
            .fake_ip_pool
            .parse()
            .expect("默认 fake-IP 池合法")
    })
}

impl TunRouteSpec {
    /// 从配置构建；返回 (spec, warnings)。
    ///
    /// 物理出口/网关取自本机默认路由；`bypass_cidrs` 中仅接受 IPv4 单地址
    /// （P1 数据面仅 IPv4），IPv6、非法项、网段与落在 fake-IP 池内的项丢弃并记入告警。
    pub fn from_config(
        t: &crate::config::TunConfig,
        default_route: Option<(Ipv4Addr, String, u8)>,
    ) -> (Option<Self>, Vec<String>) {
        let mut warnings = Vec::new();
        let Some((gateway, dev, onlink_prefix)) = default_route else {
            warnings.push("TUN 启用失败：未探测到 IPv4 默认路由".into());
            return (None, warnings);
        };
        let fake_ip_pool = fake_ip_pool_from_config(&t.fake_ip_pool);
        let mut bypass_hosts = Vec::new();
        for raw in &t.bypass_cidrs {
            match raw.parse::<cidr::AnyIpCidr>() {
                Ok(c) => match c.first_address() {
                    Some(std::net::IpAddr::V4(ip)) if c.is_host_address() => {
                        // 池内地址旁路后，一旦被 virtual DNS 分配给某个域名，
                        // 该域名的连接就全部落进黑洞
                        if fake_ip_pool.contains(&ip) {
                            warnings.push(format!(
                                "TUN bypass {raw} 落在 fake-IP 池 {} 内，已忽略",
                                t.fake_ip_pool
                            ));
                        } else if !bypass_hosts.contains(&ip) {
                            bypass_hosts.push(ip);
                        }
                    }
                    _ => warnings.push(format!(
                        "TUN bypass {raw} 非 IPv4 单地址（P1 仅 IPv4），已忽略"
                    )),
                },
                Err(_) => warnings.push(format!("TUN bypass {raw} 非法，已忽略")),
            }
        }
        (
            Some(Self {
                tun_name: t.tun_name.clone(),
                gateway,
                dev,
                fwmark: t.fwmark,
                table: t.route_table,
                bypass_hosts,
                prio: RULE_PRIO,
                onlink_prefix,
                fake_ip_pool,
            }),
            warnings,
        )
    }

    /// `ip` 是否落在 fake-IP 池内。
    pub fn is_fake_ip(&self, ip: &Ipv4Addr) -> bool {
        self.fake_ip_pool.contains(ip)
    }
}

/// 从 `/proc/net/route` 文本提取 IPv4 默认路由与其出口的 on-link 前缀长度
/// → (网关, 出口接口, 前缀长度)。
///
/// 默认路由行自身 Mask 恒为 0，前缀长度取**同接口**网段路由（Gateway=0）的
/// Mask（如 192.168.10.0/23）；找不到网段行时回退 24。
pub fn parse_proc_route(text: &str) -> Option<(Ipv4Addr, String, u8)> {
    // 第一遍：找默认路由（gw + 出口接口）
    let mut default_gw: Option<(Ipv4Addr, String)> = None;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 || cols[1] != "00000000" || cols[2] == "00000000" {
            continue;
        }
        match hex_to_ipv4(cols[2]) {
            Some(gw) => default_gw = Some((gw, cols[0].to_string())),
            None => continue,
        }
        break;
    }
    let dev = default_gw.as_ref().map(|(_, d)| d.clone())?;
    // 第二遍：同接口的 on-link 网段行 → 前缀长度（默认回退 24）
    let mut onlink_plen: u8 = 24;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 || cols[0] != dev || cols[2] != "00000000" || cols[1] == "00000000" {
            continue;
        }
        if let Some(m) = hex_to_ipv4(cols[7]) {
            let plen = u32::from(m).count_ones() as u8;
            if plen > 0 && plen < 32 {
                onlink_plen = plen;
                break;
            }
        }
    }
    let (gw, _) = default_gw.unwrap();
    Some((gw, dev, onlink_plen))
}

/// `/proc/net/route` 的 32 位字段为小端序 8 位十六进制（如网关
/// `010AA8C0` = 192.168.10.1），两两切分后**反转字节序**即 IP 字节。
fn hex_to_ipv4(hex: &str) -> Option<Ipv4Addr> {
    if hex.len() != 8 {
        return None;
    }
    let mut b = [0u8; 4];
    for (i, item) in b.iter_mut().enumerate() {
        *item = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    b.reverse();
    Some(Ipv4Addr::from(b))
}

/// 本机 IPv4 默认路由探测，无权限要求。
///
/// Linux 读 `/proc/net/route`；Windows 走 IP Helper（见 [`super::tun_routes`]）。
pub fn detect_default() -> Option<(Ipv4Addr, String, u8)> {
    #[cfg(target_os = "linux")]
    {
        parse_proc_route(&std::fs::read_to_string("/proc/net/route").ok()?)
    }
    #[cfg(target_os = "windows")]
    {
        super::tun_routes::detect_default()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TunConfig;

    #[test]
    fn parse_proc_route_extracts_default() {
        let text = concat!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n",
            "enp3s0\t00000000\t010AA8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n",
            "enp3s0\t000AA8C0\t00000000\t0001\t0\t0\t100\t00FEFFFF\t0\t0\t0\n",
            "wg0\t0000420A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n",
        );
        let (gw, dev, plen) = parse_proc_route(text).unwrap();
        assert_eq!(gw, Ipv4Addr::new(192, 168, 10, 1));
        assert_eq!(dev, "enp3s0");
        assert_eq!(plen, 23); // FFFFFE00
    }

    #[test]
    fn parse_proc_route_none_without_default() {
        let text = concat!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n",
            "wg0\t0A420000\t00000000\t0001\t0\t0\t0\t00FFFFFF\n",
        );
        assert!(parse_proc_route(text).is_none());
    }

    #[test]
    fn from_config_collects_v4_hosts_and_warns_on_others() {
        let t = TunConfig {
            enabled: true,
            bypass_cidrs: vec![
                "39.107.90.188/32".into(),
                "2001:db8::/64".into(),
                "bogus".into(),
                "10.0.0.0/8".into(),
                "39.107.90.188/32".into(),
            ],
            ..Default::default()
        };
        let (spec, warnings) = TunRouteSpec::from_config(
            &t,
            Some((Ipv4Addr::new(192, 168, 10, 1), "enp3s0".into(), 23)),
        );
        let spec = spec.unwrap();
        assert_eq!(spec.gateway, Ipv4Addr::new(192, 168, 10, 1));
        assert_eq!(spec.onlink_prefix, 23);
        assert_eq!(spec.dev, "enp3s0");
        assert_eq!(spec.bypass_hosts, vec![Ipv4Addr::new(39, 107, 90, 188)]);
        // IPv6 / 非法 / 网段各 1 条告警；重复地址去重不告警
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn from_config_drops_bypass_hosts_inside_fake_ip_pool() {
        let t = TunConfig {
            enabled: true,
            bypass_cidrs: vec!["198.18.0.1/32".into(), "39.107.90.188/32".into()],
            ..Default::default()
        };
        let (spec, warnings) = TunRouteSpec::from_config(
            &t,
            Some((Ipv4Addr::new(192, 168, 10, 1), "enp3s0".into(), 23)),
        );
        let spec = spec.unwrap();
        assert_eq!(spec.bypass_hosts, vec![Ipv4Addr::new(39, 107, 90, 188)]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("fake-IP 池"));
        // 默认池 198.18.0.0/15 的两端都在池内，紧邻其外的地址不在
        assert!(spec.is_fake_ip(&Ipv4Addr::new(198, 18, 0, 1)));
        assert!(spec.is_fake_ip(&Ipv4Addr::new(198, 19, 255, 254)));
        assert!(!spec.is_fake_ip(&Ipv4Addr::new(198, 20, 0, 1)));
        assert!(!spec.is_fake_ip(&Ipv4Addr::new(198, 17, 255, 255)));
        assert!(!spec.is_fake_ip(&Ipv4Addr::new(39, 107, 90, 188)));
    }

    #[test]
    fn fake_ip_pool_follows_config_and_falls_back_when_invalid() {
        let route = || Some((Ipv4Addr::new(192, 168, 10, 1), "enp3s0".into(), 23));
        let t = TunConfig {
            fake_ip_pool: "10.255.0.0/16".into(),
            bypass_cidrs: vec!["10.255.3.4/32".into()],
            ..Default::default()
        };
        let (spec, warnings) = TunRouteSpec::from_config(&t, route());
        let spec = spec.unwrap();
        assert!(spec.is_fake_ip(&Ipv4Addr::new(10, 255, 3, 4)));
        assert!(!spec.is_fake_ip(&Ipv4Addr::new(198, 18, 0, 1)));
        assert!(spec.bypass_hosts.is_empty());
        assert_eq!(warnings.len(), 1);

        // 非法池回退默认池，与启用配置的纠正口径一致
        let t = TunConfig {
            fake_ip_pool: "bogus".into(),
            ..Default::default()
        };
        let (spec, _) = TunRouteSpec::from_config(&t, route());
        let spec = spec.unwrap();
        assert!(spec.is_fake_ip(&Ipv4Addr::new(198, 18, 0, 1)));
    }

    #[test]
    fn from_config_fails_without_default_route() {
        let t = TunConfig::default();
        let (spec, warnings) = TunRouteSpec::from_config(&t, None);
        assert!(spec.is_none());
        assert!(!warnings.is_empty());
    }
}
