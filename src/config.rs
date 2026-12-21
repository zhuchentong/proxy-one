use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamKind {
    #[default]
    Auto,
    Http,
    Socks5,
}

impl UpstreamKind {
    pub fn label(self) -> &'static str {
        match self {
            UpstreamKind::Auto => "auto",
            UpstreamKind::Http => "http",
            UpstreamKind::Socks5 => "socks5",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct General {
    #[serde(default = "d_listen")]
    pub listen: String,
    #[serde(default = "d_theme")]
    pub theme: String,
    #[serde(default = "d_forward_log")]
    pub forward_log: bool,
    /// 用户意图：引擎运行时把 Windows 系统代理指向监听地址（跨重启保持）
    #[serde(default)]
    pub sysproxy: bool,
    /// 排除名单：命中的目标直连、不经上游。匹配语义见
    /// `engine::router::is_bypassed`（域名后缀 / `*.子域` / `前缀*` / IP 字面量）。
    #[serde(default = "d_bypass", skip_serializing_if = "Vec::is_empty")]
    pub bypass_hosts: Vec<String>,
    /// 是否已经提示过「关闭窗口后驻留托盘」；勾选「不再提示」后置为 true。
    #[serde(default, skip_serializing_if = "is_false")]
    pub close_hint_shown: bool,
}

impl Default for General {
    fn default() -> Self {
        General {
            listen: d_listen(),
            theme: d_theme(),
            forward_log: d_forward_log(),
            sysproxy: false,
            bypass_hosts: d_bypass(),
            close_hint_shown: false,
        }
    }
}

fn d_bypass() -> Vec<String> {
    ["localhost", "127.*", "::1", "192.168.*"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn d_listen() -> String {
    "127.0.0.1:8888".into()
}

fn d_theme() -> String {
    "dark".into()
}

fn d_forward_log() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    #[serde(default = "d_interval")]
    pub interval_secs: u64,
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "d_test_url")]
    pub test_url: String,
    #[serde(default = "d_fail")]
    pub fail_threshold: u32,
    #[serde(default = "d_success")]
    pub success_threshold: u32,
}

impl Default for Health {
    fn default() -> Self {
        Health {
            interval_secs: d_interval(),
            timeout_secs: d_timeout(),
            test_url: d_test_url(),
            fail_threshold: d_fail(),
            success_threshold: d_success(),
        }
    }
}

fn d_interval() -> u64 {
    8
}
fn d_timeout() -> u64 {
    4
}
fn d_test_url() -> String {
    "http://www.google.com/generate_204".into()
}
fn d_fail() -> u32 {
    2
}
fn d_success() -> u32 {
    2
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamConfig {
    pub name: String,
    pub addr: String,
    #[serde(rename = "type", default)]
    pub kind: UpstreamKind,
    pub priority: i32,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateCfg {
    /// 启动时静默检查 GitHub 新版本（每 24h 至多一次）
    #[serde(default = "d_true")]
    pub auto_check: bool,
}

impl Default for UpdateCfg {
    fn default() -> Self {
        UpdateCfg {
            auto_check: d_true(),
        }
    }
}

fn d_true() -> bool {
    true
}

/// 转发动作：`proxy` 经上游链、`direct` 系统 DNS 直连、`cf` 拨 Cloudflare 优选 IP。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RouteAction {
    #[default]
    Proxy,
    Direct,
    Cf,
    /// 未知取值：加载期降级为 [`RouteAction::Proxy`] 并告警，避免整份配置解析失败。
    Unknown,
}

impl RouteAction {
    pub fn key(self) -> &'static str {
        match self {
            RouteAction::Proxy => "proxy",
            RouteAction::Direct => "direct",
            RouteAction::Cf => "cf",
            RouteAction::Unknown => "proxy",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RouteAction::Proxy => "代理",
            RouteAction::Direct => "直连",
            RouteAction::Cf => "CF 优选",
            RouteAction::Unknown => "代理",
        }
    }
}

impl Serialize for RouteAction {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.key())
    }
}

impl<'de> Deserialize<'de> for RouteAction {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "proxy" => RouteAction::Proxy,
            "direct" => RouteAction::Direct,
            "cf" => RouteAction::Cf,
            _ => RouteAction::Unknown,
        })
    }
}

/// CF 优选的排序策略：`latency` 延迟优先、`throughput` 吞吐优先。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RouteStrategy {
    #[default]
    Latency,
    Throughput,
    Unknown,
}

impl RouteStrategy {
    pub fn key(self) -> &'static str {
        match self {
            RouteStrategy::Latency => "latency",
            RouteStrategy::Throughput => "throughput",
            RouteStrategy::Unknown => "latency",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RouteStrategy::Latency => "延迟优先",
            RouteStrategy::Throughput => "吞吐优先",
            RouteStrategy::Unknown => "延迟优先",
        }
    }
}

impl Serialize for RouteStrategy {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.key())
    }
}

impl<'de> Deserialize<'de> for RouteStrategy {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "throughput" => RouteStrategy::Throughput,
            "latency" => RouteStrategy::Latency,
            _ => RouteStrategy::Unknown,
        })
    }
}

/// 一条转发规则：按配置顺序 first-match，命中即停。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteRule {
    /// 匹配模式：精确域名 / 域名后缀 / `*.子域` / 前缀 `*` / IP 字面量。
    pub host: String,
    /// 仅匹配该端口；缺省表示任意端口。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default)]
    pub action: RouteAction,
    /// 仅覆盖全局策略；`None` 继承 `[cf_pool] strategy`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<RouteStrategy>,
    /// `cf` 手写候选 IP；非空时优先于池，池始终作为兜底。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    /// `cf` 探活路径（校验证书与状态码用）。
    #[serde(default = "d_test_path", skip_serializing_if = "is_root_path")]
    pub test_path: String,
    /// `proxy` 动作强制使用的上游名；空串表示按优先级链。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upstream: String,
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// 已废弃：旧配置的 `use_pool` 仅用于加载告警，不再序列化。
    #[serde(default, rename = "use_pool", skip_serializing)]
    pub legacy_use_pool: Option<bool>,
}

impl Default for RouteRule {
    fn default() -> Self {
        RouteRule {
            host: String::new(),
            port: None,
            action: RouteAction::Proxy,
            strategy: None,
            candidates: Vec::new(),
            test_path: d_test_path(),
            upstream: String::new(),
            enabled: true,
            legacy_use_pool: None,
        }
    }
}

fn d_test_path() -> String {
    "/".into()
}

fn is_root_path(path: &String) -> bool {
    path == "/"
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_latency(s: &RouteStrategy) -> bool {
    *s == RouteStrategy::Latency
}

fn pool_is_default(p: &CfPool) -> bool {
    *p == CfPool::default()
}

/// CF 优选池参数（全局）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CfPool {
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// 全局默认排序策略；规则可用 `strategy` 单独覆盖。
    #[serde(default, skip_serializing_if = "is_latency")]
    pub strategy: RouteStrategy,
    /// 采集来源：`cleanip` / `seed` / `dns` / `range`。
    #[serde(default = "d_sources")]
    pub sources: Vec<String>,
    /// cleanip 列表接口覆盖（仅 https）；空/非法回退内置地址。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanip_url: Option<String>,
    #[serde(default = "d_refresh")]
    pub refresh_secs: u64,
    #[serde(default = "d_revalidate")]
    pub revalidate_secs: u64,
    #[serde(default = "d_health")]
    pub health_secs: u64,
    #[serde(default = "d_scan_sample")]
    pub scan_sample: u32,
    #[serde(default = "d_scan_concurrency")]
    pub scan_concurrency: u32,
    #[serde(default = "d_probe_concurrency")]
    pub probe_concurrency: u32,
    #[serde(default = "d_dial_timeout_ms")]
    pub dial_timeout_ms: u64,
    #[serde(default = "d_probe_timeout_secs")]
    pub probe_timeout_secs: u64,
    #[serde(default = "d_max_hosts")]
    pub max_hosts: usize,
    #[serde(default = "d_max_candidates")]
    pub max_candidates: usize,
    /// 绝对延迟门槛（毫秒）；0 表示只做相对排序。
    #[serde(default)]
    pub max_latency_ms: u64,
    #[serde(default = "d_throughput_bytes")]
    pub throughput_bytes: u64,
    #[serde(default = "d_throughput_top_n")]
    pub throughput_top_n: usize,
    #[serde(default = "d_rotate_candidates")]
    pub rotate_candidates: usize,
    #[serde(default = "d_budget_mb")]
    pub budget_mb_per_refresh: u64,
}

impl Default for CfPool {
    fn default() -> Self {
        CfPool {
            enabled: true,
            strategy: RouteStrategy::Latency,
            sources: d_sources(),
            cleanip_url: None,
            refresh_secs: d_refresh(),
            revalidate_secs: d_revalidate(),
            health_secs: d_health(),
            scan_sample: d_scan_sample(),
            scan_concurrency: d_scan_concurrency(),
            probe_concurrency: d_probe_concurrency(),
            dial_timeout_ms: d_dial_timeout_ms(),
            probe_timeout_secs: d_probe_timeout_secs(),
            max_hosts: d_max_hosts(),
            max_candidates: d_max_candidates(),
            max_latency_ms: 0,
            throughput_bytes: d_throughput_bytes(),
            throughput_top_n: d_throughput_top_n(),
            rotate_candidates: d_rotate_candidates(),
            budget_mb_per_refresh: d_budget_mb(),
        }
    }
}

fn d_sources() -> Vec<String> {
    ["cleanip", "seed", "dns", "range"]
        .into_iter()
        .map(str::to_string)
        .collect()
}
fn d_refresh() -> u64 {
    7 * 24 * 3600
}
fn d_revalidate() -> u64 {
    24 * 3600
}
fn d_health() -> u64 {
    600
}
fn d_scan_sample() -> u32 {
    1500
}
fn d_scan_concurrency() -> u32 {
    64
}
fn d_probe_concurrency() -> u32 {
    8
}
fn d_dial_timeout_ms() -> u64 {
    1500
}
fn d_probe_timeout_secs() -> u64 {
    4
}
fn d_max_hosts() -> usize {
    32
}
fn d_max_candidates() -> usize {
    12
}
fn d_throughput_bytes() -> u64 {
    128 * 1024
}
fn d_throughput_top_n() -> usize {
    8
}
fn d_rotate_candidates() -> usize {
    3
}
fn d_budget_mb() -> u64 {
    15
}

/// TUN 模式配置（P1：仅 Linux）。
///
/// 设计约束（来自 TUN spike 验证结论）：
/// - 默认关闭（`enabled = false`），开启需进程具备 `cap_net_admin`；
/// - 与系统代理（sysproxy）互斥，接线层负责拒绝同时启用；
/// - `route_table` 不得使用内核保留表 0/253/254/255；
/// - `fwmark` 不得为 0（0 会把无标记流量也送进旁路表，形成路由黑洞）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunConfig {
    /// TUN 总开关：默认关闭。
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    /// TUN 设备名（Linux 接口名上限 15 字节，sanitize 收敛）。
    #[serde(default = "d_tun_name")]
    pub tun_name: String,
    /// TUN MTU。
    #[serde(default = "d_tun_mtu")]
    pub mtu: u16,
    /// virtual DNS 的 fake-IP 池（CIDR）。
    #[serde(default = "d_tun_pool")]
    pub fake_ip_pool: String,
    /// IPv6 数据面（拆分 v6 默认路由 + AAAA 应答）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub ipv6_enabled: bool,
    /// 本地进程旁路标记：出站 socket 打此 mark 后经 `route_table` 走原默认路由。
    #[serde(default = "d_tun_fwmark")]
    pub fwmark: u32,
    /// 旁路路由表号（克隆原默认路由）。
    #[serde(default = "d_tun_table")]
    pub route_table: u32,
    /// 需要旁路 TUN 的目标 CIDR（如 WireGuard endpoint、局域网外主机），
    /// 以更具体的 host 路由指向原网关。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass_cidrs: Vec<String>,
    /// TUN 关闭/退出时的连接排水窗口（秒）。
    #[serde(default = "d_tun_drain")]
    pub drain_secs: u64,
}

impl Default for TunConfig {
    fn default() -> Self {
        TunConfig {
            enabled: false,
            tun_name: d_tun_name(),
            mtu: d_tun_mtu(),
            fake_ip_pool: d_tun_pool(),
            ipv6_enabled: false,
            fwmark: d_tun_fwmark(),
            route_table: d_tun_table(),
            bypass_cidrs: Vec::new(),
            drain_secs: d_tun_drain(),
        }
    }
}

fn d_tun_name() -> String {
    "proxyone".into()
}

fn d_tun_mtu() -> u16 {
    1500
}

fn d_tun_pool() -> String {
    "198.18.0.0/15".into()
}

fn d_tun_fwmark() -> u32 {
    666
}

fn d_tun_table() -> u32 {
    100
}

fn d_tun_drain() -> u64 {
    3
}

fn tun_is_default(t: &TunConfig) -> bool {
    *t == TunConfig::default()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub health: Health,
    #[serde(default)]
    pub update: UpdateCfg,
    #[serde(default = "default_upstreams")]
    pub upstreams: Vec<UpstreamConfig>,
    /// 转发规则表：first-match，优先于 `general.bypass_hosts` 与上游链。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteRule>,
    /// CF 优选池参数；全默认时整个段不落盘。
    #[serde(default, skip_serializing_if = "pool_is_default")]
    pub cf_pool: CfPool,
    /// TUN 模式参数；全默认（enabled=false）时整个段不落盘。
    #[serde(default, skip_serializing_if = "tun_is_default")]
    pub tun: TunConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            general: General::default(),
            health: Health::default(),
            update: UpdateCfg::default(),
            upstreams: default_upstreams(),
            routes: Vec::new(),
            cf_pool: CfPool::default(),
            tun: TunConfig::default(),
        }
    }
}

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
        p.sources = d_sources();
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
        t.tun_name = d_tun_name();
    }
    t.mtu = t.mtu.clamp(576, 9000);
    if t.fwmark == 0 {
        warnings.push("TUN fwmark 不能为 0（会把无标记流量送进旁路表），已回退 666".into());
        t.fwmark = d_tun_fwmark();
    }
    if matches!(t.route_table, 0 | 253 | 254 | 255) {
        warnings.push(format!(
            "TUN route_table {} 为内核保留表，已回退 100",
            t.route_table
        ));
        t.route_table = d_tun_table();
    }
    if t.fake_ip_pool.parse::<cidr::Ipv4Cidr>().is_err() {
        warnings.push(format!(
            "TUN fake_ip_pool 非法（{}），已回退 198.18.0.0/15",
            t.fake_ip_pool
        ));
        t.fake_ip_pool = d_tun_pool();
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

fn default_upstreams() -> Vec<UpstreamConfig> {
    vec![
        UpstreamConfig {
            name: "fmclient".into(),
            addr: "127.0.0.1:8890".into(),
            kind: UpstreamKind::Auto,
            priority: 1,
            username: None,
            password: None,
        },
        UpstreamConfig {
            name: "clash".into(),
            addr: "127.0.0.1:7890".into(),
            kind: UpstreamKind::Auto,
            priority: 2,
            username: None,
            password: None,
        },
    ]
}

pub struct LoadedConfig {
    pub config: Config,
    pub path: PathBuf,
    pub parse_error: Option<LoadError>,
    /// 加载期清洗告警（非法规则被丢弃/降级等），启动后写入日志。
    pub warnings: Vec<String>,
}

/// 配置加载失败的类型：只有 [`LoadErrorKind::Parse`] 适合在覆盖前备份原文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoadErrorKind {
    Parse,
    Read,
    Dir,
    Write,
}

/// 配置加载错误：类型用于保存策略，消息用于 UI 展示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadError {
    pub kind: LoadErrorKind,
    pub message: String,
}

impl LoadError {
    pub(crate) fn new(kind: LoadErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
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
pub(crate) fn migrate_legacy_data_dir() {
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
pub(crate) fn migrate_legacy_data_dir() {}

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
pub(crate) fn logs_dir() -> Option<PathBuf> {
    crate::platform::dirs::data_dir().map(|d| d.join("logs"))
}

/// 配置查找顺序：exe 同目录（便携模式）→ 用户配置目录 → 工作目录。
/// Windows 用户配置目录 = `%LOCALAPPDATA%\proxyone`；
/// Linux = `$XDG_CONFIG_HOME/proxyone`（默认 `~/.config`），数据目录再兜底。
fn candidate_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(d) = exe_dir() {
        v.push(d.join("config.toml"));
    }
    #[cfg(windows)]
    if let Some(d) = crate::platform::dirs::data_dir() {
        v.push(d.join("config.toml"));
    }
    #[cfg(not(windows))]
    {
        if let Some(d) = crate::platform::dirs::config_dir() {
            v.push(d.join("config.toml"));
        }
        if let Some(d) = crate::platform::dirs::data_dir() {
            v.push(d.join("config.toml"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("config.toml"));
    }
    v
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

/// GUI 在未连接 daemon 时用于展示/提示的默认配置路径（不落盘、不创建文件）。
pub fn default_config_path() -> PathBuf {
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
    preferred
        .map(|d| d.join("config.toml"))
        .or_else(|| candidate_paths().into_iter().next())
        .unwrap_or_else(|| PathBuf::from("config.toml"))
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
    fn default_config_roundtrips_through_toml() {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn missing_sections_fall_back_to_defaults() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:9000\"\n").unwrap();
        assert_eq!(parsed.general.listen, "127.0.0.1:9000");
        assert_eq!(parsed.general.theme, "dark");
        assert_eq!(parsed.health.interval_secs, 8);
        assert_eq!(parsed.upstreams.len(), 2);
        assert_eq!(parsed.upstreams[0].name, "fmclient");
    }

    #[test]
    fn upstream_kind_parses_from_toml_strings() {
        let parsed: Config = toml::from_str(
            "[[upstreams]]\nname = \"a\"\naddr = \"127.0.0.1:1\"\ntype = \"socks5\"\npriority = 3\n",
        )
        .unwrap();
        assert_eq!(parsed.upstreams[0].kind, UpstreamKind::Socks5);
        assert_eq!(parsed.upstreams[0].priority, 3);
        assert_eq!(parsed.upstreams[0].username, None);
    }

    #[test]
    fn theme_defaults_to_dark_for_old_configs() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        assert_ne!(parsed.general.theme, "light");
    }

    #[test]
    fn tun_defaults_to_disabled_and_omitted_from_toml() {
        let cfg = Config::default();
        assert!(!cfg.tun.enabled);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(!text.contains("[tun]"), "全默认时 [tun] 段不应落盘");
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn tun_section_roundtrips_when_enabled() {
        let text = concat!(
            "[tun]\n",
            "enabled = true\n",
            "tun_name = \"proxyone-tun\"\n",
            "mtu = 1400\n",
            "fake_ip_pool = \"198.18.0.0/15\"\n",
            "fwmark = 777\n",
            "route_table = 101\n",
            "bypass_cidrs = [\"39.107.90.188/32\"]\n",
            "drain_secs = 5\n",
        );
        let parsed: Config = toml::from_str(text).unwrap();
        assert!(parsed.tun.enabled);
        assert_eq!(parsed.tun.tun_name, "proxyone-tun");
        assert_eq!(parsed.tun.mtu, 1400);
        assert_eq!(parsed.tun.fwmark, 777);
        assert_eq!(parsed.tun.route_table, 101);
        assert_eq!(parsed.tun.bypass_cidrs, vec!["39.107.90.188/32"]);
        assert_eq!(parsed.tun.drain_secs, 5);
        let round = toml::to_string_pretty(&parsed).unwrap();
        assert!(round.contains("[tun]"));
        let re: Config = toml::from_str(&round).unwrap();
        assert_eq!(re, parsed);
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
    fn old_configs_without_tun_section_still_parse() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:9000\"\n").unwrap();
        assert!(!parsed.tun.enabled);
        assert_eq!(parsed.tun.tun_name, "proxyone");
        assert_eq!(parsed.general.listen, "127.0.0.1:9000");
    }

    #[test]
    fn bypass_hosts_default_when_key_missing() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        assert_eq!(
            parsed.general.bypass_hosts,
            ["localhost", "127.*", "::1", "192.168.*"]
        );
    }

    #[test]
    fn bypass_hosts_preserved_when_present() {
        let parsed: Config = toml::from_str("[general]\nbypass_hosts = [\"a.com\"]\n").unwrap();
        assert_eq!(parsed.general.bypass_hosts, ["a.com"]);
    }

    #[test]
    fn close_hint_defaults_false_and_serializes_when_enabled() {
        let cfg = Config::default();
        assert!(!cfg.general.close_hint_shown);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(!text.contains("close_hint_shown"));
        let mut cfg = cfg;
        cfg.general.close_hint_shown = true;
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("close_hint_shown = true"));
        let parsed: Config = toml::from_str(&text).unwrap();
        assert!(parsed.general.close_hint_shown);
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
    fn routes_and_cf_pool_roundtrip_through_toml() {
        let mut cfg = Config::default();
        cfg.routes.push(RouteRule {
            host: "opencode.ai".into(),
            port: Some(443),
            action: RouteAction::Cf,
            strategy: Some(RouteStrategy::Throughput),
            candidates: vec!["104.18.33.45".into()],
            test_path: "/models".into(),
            upstream: String::new(),
            enabled: true,
            legacy_use_pool: None,
        });
        cfg.cf_pool.scan_sample = 1500;
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, cfg);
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
    fn default_rule_serializes_to_host_and_action_only() {
        let mut cfg = Config::default();
        cfg.general.bypass_hosts.clear();
        cfg.routes.push(rule("a.com", RouteAction::Direct));
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(!text.contains("use_pool"));
        assert!(!text.contains("strategy"));
        assert!(!text.contains("test_path"));
        assert!(!text.contains("bypass_hosts"));
        assert!(!text.contains("[cf_pool]"));
        let block = text.split("[[routes]]").nth(1).unwrap();
        assert!(block.contains("host = \"a.com\""));
        assert!(block.contains("action = \"direct\""));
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
