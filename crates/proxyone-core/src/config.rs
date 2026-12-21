//! 配置的读取、清洗、迁移与写回。
//!
//! 数据结构（[`Config`] 等）、加载错误与文件定位在 `proxyone_types::config`，
//! 这里 re-export 以保持 `config::Config` 等路径不变。

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

pub use proxyone_types::config::{
    CfPool, Config, LoadError, LoadErrorKind, RouteAction, RouteRule, RouteStrategy, TunConfig,
    UpstreamConfig, UpstreamKind, candidate_paths, default_config_path,
};

/// 加载期清洗：丢弃非法规则、降级未知取值、收敛数值参数。
///
/// 返回的告警由调用方写入日志；任何情况下都不 panic，保证坏配置不会
/// 让整个应用回退到默认配置。
pub fn sanitize(cfg: &mut Config) -> Vec<String> {
    let mut warnings = Vec::new();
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
        if r.legacy_use_pool.take().is_some() {
            warnings.push(format!(
                "规则 {}: use_pool 已废弃（手写候选优先、池始终兜底），已忽略",
                r.host
            ));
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
        let s = raw.trim().to_string();
        if s.parse::<cidr::AnyIpCidr>().is_err() {
            warnings.push(format!("TUN bypass_cidr 非法（{s}），已丢弃"));
            continue;
        }
        if !kept_cidrs.contains(&s) {
            kept_cidrs.push(s);
        }
    }
    t.bypass_cidrs = kept_cidrs;
    t.drain_secs = t.drain_secs.clamp(0, 60);

    warnings
}

/// 把旧版 `general.bypass_hosts` 迁移为 `action = "direct"` 的规则。
///
/// 迁移项置于规则表**顶部**，保持「排除名单命中即直连」的旧语义；
/// 已有同 host 规则时跳过（显式规则优先）。返回迁移条数并清空原名单。
pub fn migrate_legacy_bypass(cfg: &mut Config) -> usize {
    if cfg.general.bypass_hosts.is_empty() {
        return 0;
    }
    let mut existing: std::collections::HashSet<String> =
        cfg.routes.iter().map(|r| r.host.clone()).collect();
    let mut migrated = Vec::new();
    for raw in cfg.general.bypass_hosts.drain(..) {
        let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() || host.contains('/') {
            continue;
        }
        let ip_literal = host.parse::<std::net::IpAddr>().is_ok();
        if host.contains(':') && !ip_literal {
            continue;
        }
        if !existing.insert(host.clone()) {
            continue;
        }
        migrated.push(RouteRule {
            host,
            action: RouteAction::Direct,
            ..RouteRule::default()
        });
    }
    let count = migrated.len();
    if count > 0 {
        migrated.append(&mut cfg.routes);
        cfg.routes = migrated;
    }
    count
}

pub struct LoadedConfig {
    pub config: Config,
    pub path: PathBuf,
    pub parse_error: Option<LoadError>,
    /// 加载期清洗告警（非法规则被丢弃/降级等），启动后写入日志。
    pub warnings: Vec<String>,
}

/// 即改即存的配置字段：由界面映射为 daemon action，或经 LocalBackend 直接落盘。
/// daemon 与 GUI 客户端共用，故定义在 core 而非任一侧。
#[derive(Debug, Clone)]
pub enum IncidentalChange {
    Theme(String),
    Sysproxy(bool),
    Tun(bool),
    CloseHintShown(bool),
}

impl IncidentalChange {
    pub fn apply_to(&self, cfg: &mut Config) {
        match self {
            IncidentalChange::Theme(v) => cfg.general.theme = v.clone(),
            IncidentalChange::Sysproxy(v) => cfg.general.sysproxy = *v,
            IncidentalChange::Tun(v) => cfg.tun.enabled = *v,
            IncidentalChange::CloseHintShown(v) => cfg.general.close_hint_shown = *v,
        }
    }
}

/// 重新读取配置文件的结果：新配置、revision 与加载告警 / 解析错误。
#[derive(Debug, Clone)]
pub struct ReloadInfo {
    pub config: Config,
    pub revision: u64,
    pub warnings: Vec<String>,
    pub parse_error: Option<LoadError>,
}

/// 曾用名数据目录 `%LOCALAPPDATA%\failgate`（仅迁移用）。
#[cfg(windows)]
fn legacy_data_dir() -> Option<PathBuf> {
    std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .map(|d| d.join("failgate"))
}

/// 品牌更名的一次性迁移：目标目录不存在且旧目录存在时，把旧目录
/// （config.toml、状态文件、日志）整体复制过来。复制而非移动——
/// 旧日志文件可能被上一版本进程占用，移动会失败而复制总能成功。
#[cfg(windows)]
pub fn migrate_legacy_data_dir() {
    let (Some(new_dir), Some(old_dir)) = (crate::platform::dirs::data_dir(), legacy_data_dir())
    else {
        return;
    };
    if new_dir.exists() || !old_dir.exists() {
        return;
    }
    copy_tree(&old_dir, &new_dir);
}

#[cfg(not(windows))]
pub fn migrate_legacy_data_dir() {}

#[cfg(windows)]
fn copy_tree(src: &Path, dst: &Path) {
    if !src.is_dir() {
        return;
    }
    let _ = std::fs::create_dir_all(dst);
    let Ok(entries) = std::fs::read_dir(src) else {
        return;
    };
    for entry in entries.flatten() {
        let to = dst.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            let _ = std::fs::copy(entry.path(), to);
        }
    }
}

/// 日志目录：`<数据目录>/logs`。
pub fn logs_dir() -> Option<PathBuf> {
    crate::platform::dirs::data_dir().map(|d| d.join("logs"))
}

pub fn load_or_create() -> LoadedConfig {
    let candidates = candidate_paths();
    for path in &candidates {
        if path.exists() {
            match std::fs::read_to_string(path) {
                Ok(text) => match toml::from_str::<Config>(&text) {
                    Ok(mut cfg) => {
                        let mut warnings = sanitize(&mut cfg);
                        let migrated = migrate_legacy_bypass(&mut cfg);
                        if migrated > 0 || !warnings.is_empty() {
                            let saved = save(path, &cfg);
                            if migrated > 0 {
                                let note = format!(
                                    "已将 {migrated} 条旧版排除名单迁移为直连规则（置于规则表顶部）"
                                );
                                match saved {
                                    Ok(()) => warnings.push(format!("{note}，并已写回配置")),
                                    Err(e) => {
                                        warnings.push(format!("{note}，但写回配置失败: {e:#}"))
                                    }
                                }
                            } else if let Err(e) = saved {
                                warnings.push(format!("配置规范化后写回失败: {e:#}"));
                            }
                        }
                        return LoadedConfig {
                            config: cfg,
                            path: path.clone(),
                            parse_error: None,
                            warnings,
                        };
                    }
                    Err(e) => {
                        return LoadedConfig {
                            config: Config::default(),
                            path: path.clone(),
                            parse_error: Some(LoadError::new(LoadErrorKind::Parse, e.to_string())),
                            warnings: Vec::new(),
                        };
                    }
                },
                Err(e) => {
                    return LoadedConfig {
                        config: Config::default(),
                        path: path.clone(),
                        parse_error: Some(LoadError::new(
                            LoadErrorKind::Read,
                            format!("读取失败: {e}"),
                        )),
                        warnings: Vec::new(),
                    };
                }
            }
        }
    }
    // 新配置默认写入用户配置目录（兜底 exe 目录/工作目录），并预创建父目录
    let preferred = {
        #[cfg(windows)]
        {
            crate::platform::dirs::data_dir()
        }
        #[cfg(not(windows))]
        {
            crate::platform::dirs::config_dir().or_else(crate::platform::dirs::data_dir)
        }
    };
    let target = preferred
        .map(|d| d.join("config.toml"))
        .or_else(|| candidates.first().cloned())
        .unwrap_or_else(|| PathBuf::from("config.toml"));
    let mut cfg = Config::default();
    migrate_legacy_bypass(&mut cfg);
    if let Err(e) = target.parent().map_or(Ok(()), std::fs::create_dir_all) {
        return LoadedConfig {
            config: cfg,
            path: target,
            parse_error: Some(LoadError::new(
                LoadErrorKind::Dir,
                format!("创建配置目录失败: {e}"),
            )),
            warnings: Vec::new(),
        };
    }
    if let Err(e) = save(&target, &cfg) {
        return LoadedConfig {
            config: cfg,
            path: target,
            parse_error: Some(LoadError::new(
                LoadErrorKind::Write,
                format!("默认配置写入失败: {e}"),
            )),
            warnings: Vec::new(),
        };
    }
    LoadedConfig {
        config: cfg,
        path: target,
        parse_error: None,
        warnings: Vec::new(),
    }
}

pub fn save(path: &Path, cfg: &Config) -> Result<()> {
    let text = toml::to_string_pretty(cfg).context("序列化配置失败")?;
    std::fs::write(path, text).with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(())
}

/// 生成与目标文件同目录的时间戳备份路径（不创建文件）。
///
/// 文件名形如 `config.toml.bak.20261214-153000`；同秒冲突时追加 `-1`、`-2`。
pub fn backup_path(path: &Path) -> PathBuf {
    let file = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".into());
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut candidate = path.with_file_name(format!("{file}.bak.{stamp}"));
    let mut n = 1;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{file}.bak.{stamp}-{n}"));
        n += 1;
    }
    candidate
}

/// 把现有配置复制为时间戳备份；返回备份路径。
pub fn backup_file(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        anyhow::bail!("原配置不存在，无法备份: {}", path.display());
    }
    let target = backup_path(path);
    std::fs::copy(path, &target)
        .with_context(|| format!("备份配置到 {} 失败", target.display()))?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tun_sanitize_constrains_values() {
        let mut cfg = Config::default();
        cfg.tun.enabled = true;
        cfg.tun.tun_name = "  ".into();
        cfg.tun.mtu = 10;
        cfg.tun.fwmark = 0;
        cfg.tun.route_table = 254;
        cfg.tun.fake_ip_pool = "not-a-cidr".into();
        cfg.tun.bypass_cidrs = vec!["10.0.0.0/8".into(), "bogus".into(), "10.0.0.0/8".into()];
        cfg.tun.drain_secs = 999;
        let warnings = sanitize(&mut cfg);
        assert_eq!(cfg.tun.tun_name, "proxyone");
        assert_eq!(cfg.tun.mtu, 576);
        assert_eq!(cfg.tun.fwmark, 666);
        assert_eq!(cfg.tun.route_table, 100);
        assert_eq!(cfg.tun.fake_ip_pool, "198.18.0.0/15");
        assert_eq!(cfg.tun.bypass_cidrs, vec!["10.0.0.0/8"]);
        assert_eq!(cfg.tun.drain_secs, 60);
        assert!(warnings.iter().any(|w| w.contains("设备名非法")));
        assert!(warnings.iter().any(|w| w.contains("fwmark")));
        assert!(warnings.iter().any(|w| w.contains("保留表")));
        assert!(warnings.iter().any(|w| w.contains("fake_ip_pool")));
        assert!(warnings.iter().any(|w| w.contains("bypass_cidr 非法")));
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
    fn backup_file_copies_original_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "proxyone-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, b"not valid = [").unwrap();
        let backup = backup_file(&path).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), b"not valid = [");
        let _ = std::fs::remove_dir_all(&dir);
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
        cfg.routes.push(rule("OpenCode.AI.", RouteAction::Unknown));
        let warnings = sanitize(&mut cfg);
        assert_eq!(cfg.routes[0].host, "opencode.ai");
        assert_eq!(cfg.routes[0].action, RouteAction::Proxy);
        assert!(warnings.iter().any(|w| w.contains("未知动作")));
    }

    #[test]
    fn sanitize_drops_invalid_rules_and_candidates() {
        let mut cfg = Config::default();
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
    fn legacy_use_pool_is_warned_and_dropped() {
        let text = r#"
[[routes]]
host = "cf.example"
action = "cf"
use_pool = false
"#;
        let mut cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.routes[0].legacy_use_pool, Some(false));
        let warnings = sanitize(&mut cfg);
        assert_eq!(cfg.routes[0].action, RouteAction::Cf);
        assert_eq!(cfg.routes[0].legacy_use_pool, None);
        assert!(warnings.iter().any(|w| w.contains("use_pool")));
        assert!(!toml::to_string_pretty(&cfg).unwrap().contains("use_pool"));
    }

    #[test]
    fn sanitize_clears_unknown_upstream_and_warns_duplicates() {
        let mut cfg = Config::default();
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
    fn migrate_bypass_converts_to_direct_rules_and_clears_list() {
        let mut cfg = Config::default();
        cfg.routes.push(rule("explicit.com", RouteAction::Proxy));
        cfg.general.bypass_hosts = vec![
            " Example.COM. ".into(),
            "explicit.com".into(),
            "".into(),
            "bad/path".into(),
            "::1".into(),
            "127.*".into(),
        ];
        assert_eq!(migrate_legacy_bypass(&mut cfg), 3);
        assert!(cfg.general.bypass_hosts.is_empty());
        // 迁移项置顶，旧「名单命中即直连」语义优先
        assert_eq!(cfg.routes[0].host, "example.com");
        assert_eq!(cfg.routes[0].action, RouteAction::Direct);
        assert!(
            cfg.routes
                .iter()
                .any(|r| r.host == "::1" && r.action == RouteAction::Direct)
        );
        assert!(
            cfg.routes
                .iter()
                .any(|r| r.host == "127.*" && r.action == RouteAction::Direct)
        );
        // 已有显式规则不被覆盖
        assert!(
            cfg.routes
                .iter()
                .any(|r| r.host == "explicit.com" && r.action == RouteAction::Proxy)
        );
    }

    #[test]
    fn migrate_bypass_is_idempotent_and_dedupes() {
        let mut cfg = Config::default();
        cfg.general.bypass_hosts = vec!["a.com".into(), "A.com".into()];
        assert_eq!(migrate_legacy_bypass(&mut cfg), 1);
        assert_eq!(migrate_legacy_bypass(&mut cfg), 0);
        assert_eq!(
            cfg.routes
                .iter()
                .filter(|r| r.host == "a.com" && r.action == RouteAction::Direct)
                .count(),
            1
        );
    }
}
