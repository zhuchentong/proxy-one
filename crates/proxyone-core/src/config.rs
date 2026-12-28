//! 配置的清洗、规范化与旧格式迁移。
//!
//! 数据结构（[`Config`] 等）、加载错误与文件定位在 `proxyone_types::config`，
//! 这里 re-export 以保持 `config::Config` 等路径不变。
//! 配置的唯一来源是 SQLite 配置库：打开、迁移与导入导出见 [`crate::store`]。

use std::path::{Path, PathBuf};

pub use proxyone_types::config::{
    CfPool, Config, LoadError, LoadErrorKind, RouteAction, RouteRule, RouteStrategy, SplitRouting,
    TunConfig, UpstreamConfig, UpstreamKind, candidate_paths, default_config_path,
};

/// 解析单个 TUN bypass 目标为 IPv4 CIDR（跨平台纯解析，不做平台限制）。
///
/// 接受裸 IPv4 地址、`a.b.c.d/32` 与任意 IPv4 CIDR；CIDR 允许带主机位，
/// 统一按网络地址规范化（如 `10.66.0.5/24` → `10.66.0.0/24`）。
/// IPv6、越界前缀长度与非法项返回可展示给用户的错误。
pub fn parse_tun_bypass_cidr(raw: &str) -> Result<cidr::Ipv4Cidr, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("TUN bypass 地址不能为空".into());
    }
    if let Ok(ip) = s.parse::<std::net::Ipv4Addr>() {
        return Ok(cidr::Ipv4Cidr::new_host(ip));
    }
    if s.parse::<std::net::Ipv6Addr>().is_ok() || s.contains(':') {
        return Err(format!("TUN bypass 地址 {s} 仅支持 IPv4"));
    }
    let Some((addr, len)) = s.split_once('/') else {
        return Err(format!("TUN bypass 地址 {s} 非法"));
    };
    let Ok(ip) = addr.parse::<std::net::Ipv4Addr>() else {
        return Err(format!("TUN bypass 地址 {s} 非法"));
    };
    let Ok(prefix) = len.parse::<u8>() else {
        return Err(format!("TUN bypass 地址 {s} 前缀长度非法（应为 0–32）"));
    };
    if prefix == 0 || prefix > 32 {
        return Err(format!("TUN bypass 地址 {s} 前缀长度非法（应为 1–32）"));
    }
    let mask = u32::MAX << (32 - prefix);
    let net = std::net::Ipv4Addr::from(u32::from(ip) & mask);
    cidr::Ipv4Cidr::new(net, prefix).map_err(|_| format!("TUN bypass 地址 {s} 非法"))
}

/// 规范化单个 TUN bypass 目标，统一返回 `a.b.c.d/32` 或 `a.b.c.d/len`。
///
/// Linux 接受 IPv4 单地址或 CIDR 网段（网络地址规范化）；Windows 本期仅支持
/// `/32` 单地址，CIDR 网段会被拒绝并提示暂仅 Linux 支持。
pub fn normalize_tun_bypass_cidr(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let c = parse_tun_bypass_cidr(s)?;
    #[cfg(target_os = "windows")]
    if !c.is_host_address() {
        return Err(format!(
            "TUN bypass 地址 {s} 仅支持 IPv4 单地址（/32）；CIDR 网段暂仅 Linux 支持"
        ));
    }
    Ok(format!("{c:#}"))
}

/// 规范化并去重一组 TUN bypass 目标；空行忽略，任何非法项返回错误。
pub fn normalize_tun_bypass_cidrs(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for (idx, item) in raw.iter().enumerate() {
        let s = item.trim();
        if s.is_empty() {
            continue;
        }
        let normalized = normalize_tun_bypass_cidr(s)
            .map_err(|e| format!("绕过 TUN 地址第 {} 项：{e}", idx + 1))?;
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// 加载期清洗：丢弃非法规则、降级未知取值、收敛数值参数。
///
/// 返回的告警由调用方写入日志；任何情况下都不 panic，保证坏配置不会
/// 让整个应用回退到默认配置。
pub fn sanitize(cfg: &mut Config) -> Vec<String> {
    let mut warnings = Vec::new();
    if cfg.general.max_connections != 0 {
        cfg.general.max_connections = cfg.general.max_connections.clamp(16, 65_536);
    }
    cfg.general.handshake_timeout_secs = cfg.general.handshake_timeout_secs.clamp(1, 60);
    let upstream_names: Vec<String> = cfg.upstreams.iter().map(|u| u.name.clone()).collect();
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::with_capacity(cfg.routes.len());
    for mut r in cfg.routes.drain(..) {
        r.host = r.host.trim().trim_end_matches('.').to_ascii_lowercase();
        if r.host.is_empty() {
            warnings.push("转发规则缺少 host，已忽略".into());
            continue;
        }
        let ip_literal = r.host.parse::<std::net::IpAddr>().is_ok();
        if r.host.contains('/') || (r.host.contains(':') && !ip_literal) {
            warnings.push(format!("转发规则 host 非法（{}），已忽略", r.host));
            continue;
        }
        if r.action == RouteAction::Unknown {
            warnings.push(format!("规则 {}: 未知动作，已按代理处理", r.host));
            r.action = RouteAction::Proxy;
        }
        if r.strategy == Some(RouteStrategy::Unknown) {
            r.strategy = None;
        }
        if !r.test_path.starts_with('/') {
            r.test_path.insert(0, '/');
        }
        if r.action == RouteAction::Proxy
            && !r.upstream.is_empty()
            && !upstream_names.iter().any(|n| n == &r.upstream)
        {
            warnings.push(format!(
                "规则 {}: 上游 [{}] 不存在，已改为按优先级链",
                r.host, r.upstream
            ));
            r.upstream.clear();
        }
        if r.action == RouteAction::Cf {
            let mut cands = Vec::new();
            for c in r.candidates.drain(..) {
                match c.trim().parse::<std::net::IpAddr>() {
                    Ok(ip) => {
                        let s = ip.to_string();
                        if !cands.contains(&s) {
                            cands.push(s);
                        }
                    }
                    Err(_) => {
                        warnings.push(format!("规则 {}: 候选 IP 非法（{c}），已丢弃", r.host))
                    }
                }
            }
            r.candidates = cands;
        }
        let key = (r.host.clone(), r.port);
        if !seen.insert(key) {
            warnings.push(format!(
                "规则 {} 端口 {} 重复，仅第一条生效",
                r.host,
                r.port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "任意".into())
            ));
        }
        kept.push(r);
    }
    cfg.routes = kept;

    let p = &mut cfg.cf_pool;
    if p.strategy == RouteStrategy::Unknown {
        p.strategy = RouteStrategy::Latency;
    }
    p.scan_sample = p.scan_sample.clamp(1, 20_000);
    p.scan_concurrency = p.scan_concurrency.clamp(1, 256);
    p.probe_concurrency = p.probe_concurrency.clamp(1, 64);
    p.max_hosts = p.max_hosts.clamp(1, 256);
    p.max_candidates = p.max_candidates.clamp(1, 64);
    p.rotate_candidates = p.rotate_candidates.clamp(1, 16);
    p.throughput_top_n = p.throughput_top_n.clamp(0, 256);
    p.budget_mb_per_refresh = p.budget_mb_per_refresh.clamp(1, 1024);
    p.dial_timeout_ms = p.dial_timeout_ms.clamp(200, 10_000);
    p.probe_timeout_secs = p.probe_timeout_secs.clamp(1, 30);
    p.refresh_secs = p.refresh_secs.max(60);
    p.revalidate_secs = p.revalidate_secs.max(60);
    p.health_secs = p.health_secs.max(30);
    let known = ["cleanip", "seed", "dns", "range"];
    p.sources.retain(|s| known.contains(&s.as_str()));
    if p.sources.is_empty() {
        p.sources = CfPool::default().sources;
    }
    // 覆盖地址仅接受 https，去掉首尾空白后为空/非法一律回退内置地址
    p.cleanip_url = p
        .cleanip_url
        .take()
        .map(|u| u.trim().to_string())
        .filter(|u| u.starts_with("https://") && u.len() > "https://".len());

    if cfg.tun.enabled && cfg.general.sysproxy {
        cfg.general.sysproxy = false;
        warnings.push(
            "TUN 与系统代理（sysproxy）互斥，已关闭系统代理开关（TUN 接管全机流量时系统代理会链路叠加）"
                .into(),
        );
    }

    let t = &mut cfg.tun;
    t.tun_name = t.tun_name.trim().to_string();
    if t.tun_name.is_empty() || t.tun_name.len() > 15 {
        warnings.push("TUN 设备名非法（空或超过 15 字节），已回退 proxyone".into());
        t.tun_name = TunConfig::default().tun_name;
    }
    t.mtu = t.mtu.clamp(576, 9000);
    if t.fwmark == 0 {
        warnings.push("TUN fwmark 不能为 0（会把无标记流量送进旁路表），已回退 666".into());
        t.fwmark = TunConfig::default().fwmark;
    }
    if matches!(t.route_table, 0 | 253 | 254 | 255) {
        warnings.push(format!(
            "TUN route_table {} 为内核保留表，已回退 100",
            t.route_table
        ));
        t.route_table = TunConfig::default().route_table;
    }
    if t.fake_ip_pool.parse::<cidr::Ipv4Cidr>().is_err() {
        warnings.push(format!(
            "TUN fake_ip_pool 非法（{}），已回退 198.18.0.0/15",
            t.fake_ip_pool
        ));
        t.fake_ip_pool = TunConfig::default().fake_ip_pool;
    }
    let mut kept_cidrs = Vec::new();
    for raw in t.bypass_cidrs.drain(..) {
        if raw.trim().is_empty() {
            continue;
        }
        match normalize_tun_bypass_cidr(&raw) {
            Ok(s) => {
                if !kept_cidrs.contains(&s) {
                    kept_cidrs.push(s);
                }
            }
            Err(e) => warnings.push(format!("{e}，已丢弃")),
        }
    }
    t.bypass_cidrs = kept_cidrs;
    t.drain_secs = t.drain_secs.clamp(0, 60);
    // UDP 会话空闲超时：太短会让游戏/QUIC 的静默流被频繁重建，太长占用 NAT 表
    t.udp_timeout = t.udp_timeout.clamp(3, 300);
    t.max_sessions = t.max_sessions.clamp(1, 4096);
    t.tcp_timeout_secs = t.tcp_timeout_secs.clamp(30, 86_400);

    let s = &mut cfg.split_routing;
    s.update_interval_hours = s.update_interval_hours.clamp(1, 720);
    for (label, url) in [
        ("gfwlist_url", &mut s.gfwlist_url),
        ("country_mmdb_url", &mut s.country_mmdb_url),
        ("geosite_url", &mut s.geosite_url),
    ] {
        let raw = url.take().map(|u| u.trim().to_string());
        *url = match raw {
            Some(u) if u.starts_with("https://") && u.len() > "https://".len() => Some(u),
            Some(_) => {
                warnings.push(format!("自动分流 {label} 仅支持 https，已回退默认地址"));
                None
            }
            None => None,
        };
    }

    warnings
}

/// 校验并规范化自动分流配置；后台与桌面端保存前共用。
///
/// 与 [`sanitize`] 的宽松回退不同，这里是写入前的严格校验：间隔越界、
/// 非 HTTPS 或缺少主机名的镜像地址都会返回可展示给用户的错误。
pub fn validate_split_routing(split: &SplitRouting) -> Result<SplitRouting, String> {
    if !(1..=720).contains(&split.update_interval_hours) {
        return Err("自动分流配置无效：更新间隔须为 1–720 小时".into());
    }
    let mut out = split.clone();
    for (label, slot) in [
        ("gfwlist 地址", &mut out.gfwlist_url),
        ("Country.mmdb 地址", &mut out.country_mmdb_url),
        ("geosite.dat 地址", &mut out.geosite_url),
    ] {
        let Some(raw) = slot.as_deref() else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            *slot = None;
            continue;
        }
        if let Err(reason) = validate_split_url(trimmed) {
            return Err(format!("自动分流配置无效：{label} {reason}"));
        }
        *slot = Some(trimmed.to_string());
    }
    Ok(out)
}

fn validate_split_url(url: &str) -> Result<(), String> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("仅支持 https 地址".into());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err("缺少主机名".into());
    }
    if authority
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("主机名或端口非法".into());
    }
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(after) = hostport.strip_prefix('[') {
        let Some(end) = after.find(']') else {
            return Err("IPv6 主机名缺少 ]".into());
        };
        if end == 0 {
            return Err("缺少主机名".into());
        }
        let suffix = &after[end + 1..];
        if !suffix.is_empty() {
            let Some(port) = suffix.strip_prefix(':') else {
                return Err("主机名或端口非法".into());
            };
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return Err("主机名或端口非法".into());
            }
        }
        &after[..end]
    } else {
        let mut parts = hostport.splitn(2, ':');
        let host = parts.next().unwrap_or_default();
        if let Some(port) = parts.next()
            && (port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()))
        {
            return Err("主机名或端口非法".into());
        }
        host
    };
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | '\\'))
    {
        return Err("缺少主机名或主机名非法".into());
    }
    Ok(())
}

/// 校验并规范化一条转发规则；后台的规则操作与桌面端共用。
///
/// 与 [`sanitize`] 的分工：`sanitize` 是加载期的宽松清洗（能修就修、修不了就丢），
/// 这里是写入前的严格把关（不合格就拒绝，错误信息给用户看）。
///
/// 规范化：host 去首尾空白、末尾的点并转小写；候选去重并统一成标准写法；
/// 空的测试路径补成 `/`；上游名去首尾空白。返回的规则可以直接入库。
pub fn normalize_rule(cfg: &Config, rule: &RouteRule) -> std::result::Result<RouteRule, String> {
    let mut r = rule.clone();
    r.host = r.host.trim().trim_end_matches('.').to_ascii_lowercase();
    if r.host.is_empty() {
        return Err("host 必填".into());
    }
    if r.host.contains('/') || r.host.contains(':') || r.host.contains(char::is_whitespace) {
        return Err("host 不能包含路径、端口或空格".into());
    }
    if r.port == Some(0) {
        return Err("端口必须是 1–65535 的整数".into());
    }
    if r.action == RouteAction::Unknown {
        return Err("未知的转发动作".into());
    }
    if r.strategy == Some(RouteStrategy::Unknown) {
        return Err("未知的负载策略".into());
    }
    if r.action == RouteAction::Cf && r.host.contains('*') {
        return Err("CF 优选规则需要具体域名，不能使用通配符 *".into());
    }
    r.upstream = r.upstream.trim().to_string();
    if r.action == RouteAction::Proxy
        && !r.upstream.is_empty()
        && !cfg.upstreams.iter().any(|u| u.name == r.upstream)
    {
        return Err(format!("上游 [{}] 不存在", r.upstream));
    }
    let mut candidates = Vec::new();
    for raw in &r.candidates {
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        let ip: std::net::IpAddr = text
            .parse()
            .map_err(|_| format!("候选 [{text}] 不是合法 IP"))?;
        let canonical = ip.to_string();
        if !candidates.contains(&canonical) {
            candidates.push(canonical);
        }
    }
    r.candidates = candidates;
    let p = r.test_path.trim();
    if p.is_empty() {
        r.test_path = "/".to_string();
    } else if p.starts_with('/') {
        r.test_path = p.to_string();
    } else {
        return Err("测试路径必须以 / 开头".into());
    }
    Ok(r)
}

/// 新旧配置是否只有转发规则不同（且规则确实变了）。
///
/// 为 true 时，运行中的引擎可以热更新：不停监听，只断开路由结果变了的连接；
/// 其余任何字段变了都要重启引擎才能生效。
pub fn only_rules_differ(old: &Config, new: &Config) -> bool {
    if old.routes == new.routes {
        return false;
    }
    let mut rest = new.clone();
    rest.routes.clone_from(&old.routes);
    rest == *old
}

/// 新旧配置是否只有上游的启停标记不同；是则返回变化了的 `(序号, 是否启用)`。
///
/// 为 `Some` 时运行中的引擎不必重启：拨动运行时开关即可（见
/// [`crate::engine::EngineHandle::apply_config`]）。上游的其他字段（地址、优先级、
/// 增删）或配置的任何其他部分变了都返回 `None`，照常走重启。
pub fn upstream_enabled_toggles(old: &Config, new: &Config) -> Option<Vec<(usize, bool)>> {
    let mut rest = new.clone();
    rest.upstreams.clone_from(&old.upstreams);
    if rest != *old || old.upstreams.len() != new.upstreams.len() {
        return None;
    }
    let mut toggles = Vec::new();
    for (i, (o, n)) in old.upstreams.iter().zip(&new.upstreams).enumerate() {
        let (mut o, mut n) = (o.clone(), n.clone());
        o.enabled = true;
        n.enabled = true;
        if o != n {
            return None;
        }
        if old.upstreams[i].enabled != new.upstreams[i].enabled {
            toggles.push((i, new.upstreams[i].enabled));
        }
    }
    Some(toggles)
}

/// 即改即存的配置字段：由界面映射为 daemon action，或经 LocalBackend 直接落盘。
/// daemon 与 GUI 客户端共用，故定义在 core 而非任一侧。
#[derive(Debug, Clone)]
pub enum IncidentalChange {
    Theme(String),
    Sysproxy(bool),
    Tun(bool),
    CloseHintShown(bool),
    /// 临时停用 / 重新启用第 `index` 个上游（首页开关）。序号按已保存的配置计。
    UpstreamEnabled {
        index: usize,
        on: bool,
    },
}

impl IncidentalChange {
    pub fn apply_to(&self, cfg: &mut Config) {
        match self {
            IncidentalChange::Theme(v) => cfg.general.theme = v.clone(),
            IncidentalChange::Sysproxy(v) => cfg.general.sysproxy = *v,
            IncidentalChange::Tun(v) => cfg.tun.enabled = *v,
            IncidentalChange::CloseHintShown(v) => cfg.general.close_hint_shown = *v,
            IncidentalChange::UpstreamEnabled { index, on } => {
                if let Some(up) = cfg.upstreams.get_mut(*index) {
                    up.enabled = *on;
                }
            }
        }
    }
}

/// 「重新加载配置」的结果：后台当前的配置、版本号与加载告警。
///
/// 配置的唯一来源是配置库，所以重新加载只是取回后台当前的配置，不再有「解析失败」一说。
#[derive(Debug, Clone)]
pub struct ReloadInfo {
    pub config: Config,
    pub revision: u64,
    pub warnings: Vec<String>,
}

/// 日志目录：`<数据目录>/logs`。
pub fn logs_dir() -> Option<PathBuf> {
    crate::platform::dirs::data_dir().map(|d| d.join("logs"))
}

/// 生成与目标文件同目录的时间戳备份路径（不创建文件）。
///
/// 文件名形如 `config.db.bak-20261214-153000`；同秒冲突时追加 `-1`、`-2`。
pub fn backup_path(path: &Path) -> PathBuf {
    let file = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.db".into());
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut candidate = path.with_file_name(format!("{file}.bak-{stamp}"));
    let mut n = 1;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{file}.bak-{stamp}-{n}"));
        n += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rules_differ_is_true_for_rule_edits_alone() {
        let rule = |host: &str| crate::config::RouteRule {
            host: host.into(),
            action: crate::config::RouteAction::Direct,
            ..Default::default()
        };
        let base = Config {
            routes: vec![rule("a.example.com"), rule("b.example.com")],
            ..Default::default()
        };

        let mut rules_only = base.clone();
        rules_only.routes.push(rule("c.example.com"));
        assert!(only_rules_differ(&base, &rules_only));
        assert!(only_rules_differ(&rules_only, &base), "反向比较也一样");

        // 只是换了位置也算
        let mut moved = base.clone();
        moved.routes.swap(0, 1);
        assert!(only_rules_differ(&base, &moved));

        // 没有任何变化、或规则以外的字段也变了：都要按「需要重启」处理
        assert!(!only_rules_differ(&base, &base));
        let mut both = rules_only.clone();
        both.general.theme = "light".into();
        assert!(!only_rules_differ(&base, &both));
        let mut other = base.clone();
        other.general.theme = "light".into();
        assert!(!only_rules_differ(&base, &other));
    }

    #[test]
    fn upstream_toggles_are_detected_only_when_nothing_else_changed() {
        let base = Config::default();
        assert_eq!(base.upstreams.len(), 2);

        let mut toggled = base.clone();
        toggled.upstreams[1].enabled = false;
        assert_eq!(
            upstream_enabled_toggles(&base, &toggled),
            Some(vec![(1, false)])
        );
        assert_eq!(
            upstream_enabled_toggles(&toggled, &base),
            Some(vec![(1, true)]),
            "反向比较也一样"
        );

        let mut both = toggled.clone();
        both.upstreams[0].enabled = false;
        assert_eq!(
            upstream_enabled_toggles(&base, &both),
            Some(vec![(0, false), (1, false)])
        );

        // 没有任何变化：空列表（调用方据此什么都不做）
        assert_eq!(upstream_enabled_toggles(&base, &base), Some(vec![]));

        // 上游的其他字段、增删、规则或别的设置变了：都要按「需要重启」处理
        let mut addr = base.clone();
        addr.upstreams[0].addr = "127.0.0.1:9".into();
        addr.upstreams[0].enabled = false;
        assert_eq!(upstream_enabled_toggles(&base, &addr), None);
        let mut fewer = both.clone();
        fewer.upstreams.pop();
        assert_eq!(upstream_enabled_toggles(&base, &fewer), None);
        let mut rules = toggled.clone();
        rules.routes.clear();
        assert_eq!(upstream_enabled_toggles(&base, &rules), None);
        let mut theme = toggled.clone();
        theme.general.theme = "light".into();
        assert_eq!(upstream_enabled_toggles(&base, &theme), None);
    }

    #[test]
    fn incidental_upstream_toggle_edits_only_that_flag() {
        let mut cfg = Config::default();
        assert!(cfg.upstreams.iter().all(|u| u.enabled));
        IncidentalChange::UpstreamEnabled {
            index: 1,
            on: false,
        }
        .apply_to(&mut cfg);
        assert!(cfg.upstreams[0].enabled);
        assert!(!cfg.upstreams[1].enabled);
        // 序号越界：什么都不改
        let before = cfg.clone();
        IncidentalChange::UpstreamEnabled { index: 9, on: true }.apply_to(&mut cfg);
        assert_eq!(cfg, before);
        // 默认值不写进 JSON，老版本读到的配置不变
        let json = serde_json::to_value(Config::default()).unwrap();
        assert!(json["upstreams"][0].get("enabled").is_none());
        let off = serde_json::to_value(&cfg).unwrap();
        assert_eq!(off["upstreams"][1]["enabled"], false);
        let parsed: Config = serde_json::from_value(off).unwrap();
        assert_eq!(parsed, cfg);
        let mut legacy = serde_json::to_value(Config::default()).unwrap();
        for u in legacy["upstreams"].as_array_mut().unwrap() {
            let _ = u.as_object_mut().unwrap().remove("enabled");
        }
        let parsed: Config = serde_json::from_value(legacy).unwrap();
        assert!(parsed.upstreams.iter().all(|u| u.enabled), "缺省按启用");
    }
    #[test]
    fn tun_sanitize_constrains_values() {
        let mut cfg = Config::default();
        cfg.tun.enabled = true;
        cfg.tun.tun_name = "  ".into();
        cfg.tun.mtu = 10;
        cfg.tun.fwmark = 0;
        cfg.tun.route_table = 254;
        cfg.tun.fake_ip_pool = "not-a-cidr".into();
        cfg.tun.bypass_cidrs = vec![
            "39.107.90.188".into(),
            "10.0.0.0/8".into(),
            "bogus".into(),
            "39.107.90.188/32".into(),
        ];
        cfg.tun.drain_secs = 999;
        cfg.tun.udp_timeout = 1;
        cfg.tun.max_sessions = 99999;
        cfg.tun.tcp_timeout_secs = 1;
        cfg.general.max_connections = 1;
        cfg.general.handshake_timeout_secs = 0;
        let warnings = sanitize(&mut cfg);
        assert_eq!(cfg.tun.tun_name, "proxyone");
        assert_eq!(cfg.tun.mtu, 576);
        assert_eq!(cfg.tun.fwmark, 666);
        assert_eq!(cfg.tun.route_table, 100);
        assert_eq!(cfg.tun.fake_ip_pool, "198.18.0.0/15");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(cfg.tun.bypass_cidrs, vec!["39.107.90.188/32", "10.0.0.0/8"]);
            assert!(!warnings.iter().any(|w| w.contains("仅支持 IPv4 单地址")));
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(cfg.tun.bypass_cidrs, vec!["39.107.90.188/32"]);
            assert!(warnings.iter().any(|w| w.contains("仅支持 IPv4 单地址")));
        }
        assert_eq!(cfg.tun.drain_secs, 60);
        assert_eq!(cfg.tun.udp_timeout, 3, "UDP 空闲超时下限 3s");
        assert_eq!(cfg.tun.max_sessions, 4096);
        assert_eq!(cfg.tun.tcp_timeout_secs, 30);
        assert_eq!(cfg.general.max_connections, 16);
        assert_eq!(cfg.general.handshake_timeout_secs, 1);
        assert!(warnings.iter().any(|w| w.contains("设备名非法")));
        assert!(warnings.iter().any(|w| w.contains("fwmark")));
        assert!(warnings.iter().any(|w| w.contains("保留表")));
        assert!(warnings.iter().any(|w| w.contains("fake_ip_pool")));
        assert!(warnings.iter().any(|w| w.contains("非法")));
    }

    #[test]
    fn normalize_tun_bypass_cidrs_accepts_hosts_and_cidrs() {
        assert_eq!(
            normalize_tun_bypass_cidr(" 39.107.90.188 ").unwrap(),
            "39.107.90.188/32"
        );
        assert_eq!(
            normalize_tun_bypass_cidr("39.107.90.188/32").unwrap(),
            "39.107.90.188/32"
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                normalize_tun_bypass_cidr("10.0.0.0/8").unwrap(),
                "10.0.0.0/8"
            );
            assert_eq!(
                normalize_tun_bypass_cidr("10.66.0.5/24").unwrap(),
                "10.66.0.0/24"
            );
            assert_eq!(
                normalize_tun_bypass_cidr("10.66.0.1/32").unwrap(),
                "10.66.0.1/32"
            );
        }
        #[cfg(target_os = "windows")]
        {
            let err = normalize_tun_bypass_cidr("10.0.0.0/8").unwrap_err();
            assert!(err.contains("暂仅 Linux 支持"), "{err}");
        }
        assert!(normalize_tun_bypass_cidr("0.0.0.0/0").is_err());
        assert!(normalize_tun_bypass_cidr("10.0.0.0/33").is_err());
        assert!(normalize_tun_bypass_cidr("2001:db8::1/128").is_err());
        assert!(normalize_tun_bypass_cidr("bogus").is_err());
        assert!(normalize_tun_bypass_cidr("  ").is_err());

        let list = normalize_tun_bypass_cidrs(&[
            "".into(),
            "39.107.90.188".into(),
            "39.107.90.188/32".into(),
            "1.2.3.4/32".into(),
        ])
        .unwrap();
        assert_eq!(list, vec!["39.107.90.188/32", "1.2.3.4/32"]);
        let err = normalize_tun_bypass_cidrs(&["10.0.0.0/33".into()]).unwrap_err();
        assert!(err.contains("第 1 项"), "错误应包含位置：{err}");
        #[cfg(target_os = "linux")]
        {
            let list = normalize_tun_bypass_cidrs(&[
                "10.66.0.5/24".into(),
                "10.66.0.0/24".into(),
                "10.0.0.0/8".into(),
            ])
            .unwrap();
            assert_eq!(list, vec!["10.66.0.0/24", "10.0.0.0/8"]);
        }
    }

    #[test]
    fn tun_and_sysproxy_are_mutually_exclusive() {
        let mut cfg = Config::default();
        cfg.general.sysproxy = true;
        cfg.tun.enabled = true;
        let warnings = sanitize(&mut cfg);
        assert!(cfg.tun.enabled, "TUN 意图应保留");
        assert!(!cfg.general.sysproxy, "系统代理应被关闭");
        assert!(warnings.iter().any(|w| w.contains("互斥")));
    }

    #[test]
    fn normalize_rule_cleans_up_a_valid_rule() {
        let cfg = Config::default();
        let raw = RouteRule {
            host: " Example.COM. ".into(),
            port: Some(443),
            action: RouteAction::Cf,
            candidates: vec![" 1.1.1.1 ".into(), "1.1.1.1".into(), "".into()],
            test_path: "  ".into(),
            upstream: "  ".into(),
            ..RouteRule::default()
        };
        let r = normalize_rule(&cfg, &raw).unwrap();
        assert_eq!(r.host, "example.com");
        assert_eq!(r.port, Some(443));
        assert_eq!(r.candidates, vec!["1.1.1.1"]);
        assert_eq!(r.test_path, "/");
        assert_eq!(r.upstream, "");
        assert_eq!(normalize_rule(&cfg, &r).unwrap(), r, "规范化是幂等的");
    }

    #[test]
    fn normalize_rule_rejects_bad_input_with_the_desktop_messages() {
        let mut cfg = Config::default();
        cfg.upstreams[0].name = "a".into();
        let base = RouteRule {
            host: "example.com".into(),
            action: RouteAction::Direct,
            test_path: "/".into(),
            ..RouteRule::default()
        };
        let check = |host: &str, port: Option<u16>, action, msg: &str| {
            let mut r = base.clone();
            r.host = host.into();
            r.port = port;
            r.action = action;
            assert_eq!(normalize_rule(&cfg, &r).unwrap_err(), msg);
        };
        check("  ", None, RouteAction::Direct, "host 必填");
        check(
            "a/b",
            None,
            RouteAction::Direct,
            "host 不能包含路径、端口或空格",
        );
        check(
            "a:b",
            None,
            RouteAction::Direct,
            "host 不能包含路径、端口或空格",
        );
        check(
            "a b",
            None,
            RouteAction::Direct,
            "host 不能包含路径、端口或空格",
        );
        check(
            "a.com",
            Some(0),
            RouteAction::Direct,
            "端口必须是 1–65535 的整数",
        );
        check("a.com", None, RouteAction::Unknown, "未知的转发动作");
        check(
            "*.a.com",
            None,
            RouteAction::Cf,
            "CF 优选规则需要具体域名，不能使用通配符 *",
        );

        let mut r = base.clone();
        r.strategy = Some(RouteStrategy::Unknown);
        assert_eq!(normalize_rule(&cfg, &r).unwrap_err(), "未知的负载策略");

        let mut r = base.clone();
        r.action = RouteAction::Proxy;
        r.upstream = "nope".into();
        assert_eq!(normalize_rule(&cfg, &r).unwrap_err(), "上游 [nope] 不存在");
        r.action = RouteAction::Direct;
        assert!(normalize_rule(&cfg, &r).is_ok(), "非代理规则不检查上游");

        let mut r = base.clone();
        r.candidates = vec!["bad".into()];
        assert_eq!(
            normalize_rule(&cfg, &r).unwrap_err(),
            "候选 [bad] 不是合法 IP"
        );

        let mut r = base.clone();
        r.test_path = "health".into();
        assert_eq!(
            normalize_rule(&cfg, &r).unwrap_err(),
            "测试路径必须以 / 开头"
        );
    }

    fn rule(host: &str, action: RouteAction) -> RouteRule {
        RouteRule {
            host: host.into(),
            action,
            ..RouteRule::default()
        }
    }

    #[test]
    fn sanitize_lowercases_and_downgrades_unknown_action() {
        let mut cfg = Config::default();
        cfg.routes.clear();
        cfg.routes.push(rule("OpenCode.AI.", RouteAction::Unknown));
        let warnings = sanitize(&mut cfg);
        assert_eq!(cfg.routes[0].host, "opencode.ai");
        assert_eq!(cfg.routes[0].action, RouteAction::Proxy);
        assert!(warnings.iter().any(|w| w.contains("未知动作")));
    }

    #[test]
    fn sanitize_drops_invalid_rules_and_candidates() {
        let mut cfg = Config::default();
        cfg.routes.clear();
        cfg.routes.push(rule("", RouteAction::Direct));
        cfg.routes.push(rule("a.com/path", RouteAction::Direct));
        let mut cf = rule("cf.example", RouteAction::Cf);
        cf.candidates = vec!["not-an-ip".into(), "1.2.3.4".into(), "1.2.3.4".into()];
        cfg.routes.push(cf);
        let warnings = sanitize(&mut cfg);
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.routes[0].candidates, ["1.2.3.4"]);
        assert!(warnings.iter().any(|w| w.contains("缺少 host")));
        assert!(warnings.iter().any(|w| w.contains("host 非法")));
        assert!(warnings.iter().any(|w| w.contains("候选 IP 非法")));
    }

    #[test]
    fn sanitize_clears_unknown_upstream_and_warns_duplicates() {
        let mut cfg = Config::default();
        cfg.routes.clear();
        let mut a = rule("dup.example", RouteAction::Proxy);
        a.upstream = "nope".into();
        cfg.routes.push(a);
        cfg.routes.push(rule("dup.example", RouteAction::Direct));
        let warnings = sanitize(&mut cfg);
        assert!(cfg.routes[0].upstream.is_empty());
        assert!(warnings.iter().any(|w| w.contains("不存在")));
        assert!(warnings.iter().any(|w| w.contains("重复")));
    }

    #[test]
    fn sanitize_clamps_pool_and_filters_sources() {
        let mut cfg = Config::default();
        cfg.cf_pool.scan_sample = 0;
        cfg.cf_pool.max_candidates = 9999;
        cfg.cf_pool.refresh_secs = 1;
        cfg.cf_pool.sources = vec!["seed".into(), "bogus".into()];
        sanitize(&mut cfg);
        assert_eq!(cfg.cf_pool.scan_sample, 1);
        assert_eq!(cfg.cf_pool.max_candidates, 64);
        assert_eq!(cfg.cf_pool.refresh_secs, 60);
        assert_eq!(cfg.cf_pool.sources, ["seed"]);
        cfg.cf_pool.sources.clear();
        sanitize(&mut cfg);
        assert_eq!(cfg.cf_pool.sources, ["cleanip", "seed", "dns", "range"]);
    }

    #[test]
    fn sanitize_cleans_cleanip_url_and_keeps_cleanip_source() {
        let mut cfg = Config::default();
        cfg.cf_pool.sources = vec!["cleanip".into(), "bogus".into()];
        cfg.cf_pool.cleanip_url = Some(" http://insecure.example/x ".into());
        sanitize(&mut cfg);
        assert_eq!(cfg.cf_pool.sources, ["cleanip"]);
        assert_eq!(cfg.cf_pool.cleanip_url, None);

        cfg.cf_pool.cleanip_url = Some(" https://mirror.example/list.txt ".into());
        sanitize(&mut cfg);
        assert_eq!(
            cfg.cf_pool.cleanip_url.as_deref(),
            Some("https://mirror.example/list.txt")
        );
    }

    #[test]
    fn validate_split_routing_normalizes_urls_and_interval() {
        let mut split = SplitRouting {
            enabled: true,
            auto_update: false,
            update_interval_hours: 720,
            gfwlist_url: Some("  https://mirror.example/gfwlist.txt  ".into()),
            country_mmdb_url: Some("   ".into()),
            geosite_url: None,
        };
        let normalized = validate_split_routing(&split).unwrap();
        assert_eq!(normalized.update_interval_hours, 720);
        assert_eq!(
            normalized.gfwlist_url.as_deref(),
            Some("https://mirror.example/gfwlist.txt")
        );
        assert_eq!(normalized.country_mmdb_url, None);
        assert_eq!(normalized.geosite_url, None);

        split.update_interval_hours = 1;
        assert!(validate_split_routing(&split).is_ok());
        split.update_interval_hours = 0;
        assert!(
            validate_split_routing(&split)
                .unwrap_err()
                .contains("1–720")
        );
        split.update_interval_hours = 721;
        assert!(
            validate_split_routing(&split)
                .unwrap_err()
                .contains("1–720")
        );
    }

    #[test]
    fn validate_split_routing_rejects_insecure_or_hostless_urls() {
        let mut split = SplitRouting::default();
        for bad in [
            "http://mirror.example/x",
            "https://",
            "https:///path",
            "https://?query",
            "https://example.com:abc",
            "https://[::1",
            "https://exa mple.com/x",
        ] {
            split.gfwlist_url = Some(bad.into());
            assert!(validate_split_routing(&split).is_err(), "{bad} 应被拒绝");
        }
        for good in [
            "https://example.com/x",
            "https://example.com:8443/x",
            "https://[2001:db8::1]:443/x",
        ] {
            split.gfwlist_url = Some(good.into());
            assert!(validate_split_routing(&split).is_ok(), "{good} 应被接受");
        }
    }
}
