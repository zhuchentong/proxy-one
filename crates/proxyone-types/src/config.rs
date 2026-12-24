//! 配置数据模型：`config.toml` 的结构、默认值与序列化约定，以及配置文件定位。
//!
//! 这里只含纯数据与路径计算；读取、清洗、迁移与写回在 `proxyone-core` 的
//! `config` 模块（该模块同时 re-export 本文件的全部类型）。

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
    ///
    /// 没写这个键就是空名单。空名单序列化时整个省略，所以缺省值必须是空的：否则后台发给
    /// 桌面端/命令行的配置原样送回来时会凭空多出旧版默认名单，入库后还会在下次启动时被
    /// 迁移成置顶直连规则。旧版默认名单只出现在全新安装的默认配置里（[`General::default`]）；
    /// 0.2.x 的 `config.toml` 升级迁移时没写这个键也按那份名单补（`proxyone_core::store::parse_toml`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bypass_hosts: Vec<String>,
    /// 是否已经提示过「关闭窗口后驻留托盘」；勾选「不再提示」后置为 true。
    #[serde(default, skip_serializing_if = "is_false")]
    pub close_hint_shown: bool,
    /// 从 accept 开始计数的在途 TCP 连接上限；0 表示不限制。
    #[serde(
        default = "d_max_connections",
        skip_serializing_if = "is_default_max_connections"
    )]
    pub max_connections: usize,
    /// 首字节嗅探与 SOCKS5 认证/请求读取的超时（秒）；HTTP 请求头仍使用其 30s 超时。
    #[serde(
        default = "d_handshake_timeout_secs",
        skip_serializing_if = "is_default_handshake_timeout_secs"
    )]
    pub handshake_timeout_secs: u64,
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
            max_connections: d_max_connections(),
            handshake_timeout_secs: d_handshake_timeout_secs(),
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

fn d_max_connections() -> usize {
    4096
}

fn is_default_max_connections(v: &usize) -> bool {
    *v == d_max_connections()
}

fn d_handshake_timeout_secs() -> u64 {
    10
}

fn is_default_handshake_timeout_secs(v: &u64) -> bool {
    *v == d_handshake_timeout_secs()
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

/// 自动分流（gfwlist + GeoData）配置；默认关闭，升级不改变既有分流行为。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitRouting {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub auto_update: bool,
    #[serde(
        default = "d_split_interval",
        skip_serializing_if = "is_split_interval_default"
    )]
    pub update_interval_hours: u64,
    /// 可选的镜像 URL；仅接受 https，留空使用内置源。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gfwlist_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country_mmdb_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geosite_url: Option<String>,
}

impl Default for SplitRouting {
    fn default() -> Self {
        SplitRouting {
            enabled: false,
            auto_update: true,
            update_interval_hours: d_split_interval(),
            gfwlist_url: None,
            country_mmdb_url: None,
            geosite_url: None,
        }
    }
}

fn d_split_interval() -> u64 {
    24
}

fn is_split_interval_default(v: &u64) -> bool {
    *v == d_split_interval()
}

fn split_is_default(s: &SplitRouting) -> bool {
    *s == SplitRouting::default()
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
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
    /// TUN 内 UDP 转发（引擎 SOCKS5 入口接受 UDP ASSOCIATE：直连绑物理口 /
    /// socks5 上游级联；关闭则拒绝 0x03，QUIC 等回落 TCP）。
    #[serde(default = "d_true", skip_serializing_if = "is_true")]
    pub udp_enabled: bool,
    /// UDP 会话空闲超时（秒）：无双向报文即回收 NAT 表项与出站 socket。
    #[serde(
        default = "d_tun_udp_timeout",
        skip_serializing_if = "is_default_udp_timeout"
    )]
    pub udp_timeout: u64,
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
    /// tun2proxy 会话上限（TCP/UDP 共享）；默认 200 与 tun2proxy 原默认值一致。
    #[serde(
        default = "d_tun_max_sessions",
        skip_serializing_if = "is_default_tun_max_sessions"
    )]
    pub max_sessions: usize,
    /// tun2proxy TCP 会话空闲超时（秒）。
    #[serde(
        default = "d_tun_tcp_timeout",
        skip_serializing_if = "is_default_tun_tcp_timeout"
    )]
    pub tcp_timeout_secs: u64,
}

impl Default for TunConfig {
    fn default() -> Self {
        TunConfig {
            enabled: false,
            tun_name: d_tun_name(),
            mtu: d_tun_mtu(),
            fake_ip_pool: d_tun_pool(),
            ipv6_enabled: false,
            udp_enabled: d_true(),
            udp_timeout: d_tun_udp_timeout(),
            fwmark: d_tun_fwmark(),
            route_table: d_tun_table(),
            bypass_cidrs: Vec::new(),
            drain_secs: d_tun_drain(),
            max_sessions: d_tun_max_sessions(),
            tcp_timeout_secs: d_tun_tcp_timeout(),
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

fn d_tun_udp_timeout() -> u64 {
    10
}

fn is_default_udp_timeout(v: &u64) -> bool {
    *v == d_tun_udp_timeout()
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

fn d_tun_max_sessions() -> usize {
    200
}

fn is_default_tun_max_sessions(v: &usize) -> bool {
    *v == d_tun_max_sessions()
}

fn d_tun_tcp_timeout() -> u64 {
    600
}

fn is_default_tun_tcp_timeout(v: &u64) -> bool {
    *v == d_tun_tcp_timeout()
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
    /// 自动分流参数；全默认（enabled=false）时整个段不落盘。
    #[serde(default, skip_serializing_if = "split_is_default")]
    pub split_routing: SplitRouting,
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
            split_routing: SplitRouting::default(),
        }
    }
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
    pub fn new(kind: LoadErrorKind, message: impl Into<String>) -> Self {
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

/// 配置查找顺序：exe 同目录（便携模式）→ 用户配置目录 → 工作目录。
/// Windows 用户配置目录 = `%LOCALAPPDATA%\proxyone`；
/// Linux = `$XDG_CONFIG_HOME/proxyone`（默认 `~/.config`），数据目录再兜底。
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(d) = exe_dir() {
        v.push(d.join("config.toml"));
    }
    #[cfg(windows)]
    if let Some(d) = crate::paths::data_dir() {
        v.push(d.join("config.toml"));
    }
    #[cfg(not(windows))]
    {
        if let Some(d) = crate::paths::config_dir() {
            v.push(d.join("config.toml"));
        }
        if let Some(d) = crate::paths::data_dir() {
            v.push(d.join("config.toml"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("config.toml"));
    }
    v
}

/// GUI 在未连接 daemon 时用于展示/提示的默认配置路径（不落盘、不创建文件）。
pub fn default_config_path() -> PathBuf {
    let preferred = {
        #[cfg(windows)]
        {
            crate::paths::data_dir()
        }
        #[cfg(not(windows))]
        {
            crate::paths::config_dir().or_else(crate::paths::data_dir)
        }
    };
    preferred
        .map(|d| d.join("config.toml"))
        .or_else(|| candidate_paths().into_iter().next())
        .unwrap_or_else(|| PathBuf::from("config.toml"))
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
    fn split_routing_defaults_to_disabled_and_roundtrips_when_enabled() {
        let cfg = Config::default();
        assert!(!cfg.split_routing.enabled);
        assert!(cfg.split_routing.auto_update);
        assert_eq!(cfg.split_routing.update_interval_hours, 24);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(!text.contains("[split_routing]"));
        let enabled = SplitRouting {
            enabled: true,
            update_interval_hours: 12,
            gfwlist_url: Some("https://example.test/gfwlist.txt".into()),
            ..SplitRouting::default()
        };
        let cfg2 = Config {
            split_routing: enabled,
            ..Config::default()
        };
        let round: Config = toml::from_str(&toml::to_string_pretty(&cfg2).unwrap()).unwrap();
        assert_eq!(round, cfg2);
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
    fn old_configs_without_tun_section_still_parse() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:9000\"\n").unwrap();
        assert!(!parsed.tun.enabled);
        assert_eq!(parsed.tun.tun_name, "proxyone");
        assert_eq!(parsed.general.listen, "127.0.0.1:9000");
    }

    #[test]
    fn tun_udp_defaults_on_and_overrides_roundtrip() {
        // 旧配置没有 UDP 字段：默认开启、10s 空闲超时
        let parsed: Config = toml::from_str("[tun]\nenabled = true\n").unwrap();
        assert!(parsed.tun.udp_enabled, "UDP 默认开启");
        assert_eq!(parsed.tun.udp_timeout, 10);
        // 默认值不落盘（老配置读回再写出不应多出字段）
        let text = toml::to_string_pretty(&parsed).unwrap();
        assert!(!text.contains("udp_enabled"));
        assert!(!text.contains("udp_timeout"));

        let parsed: Config =
            toml::from_str("[tun]\nudp_enabled = false\nudp_timeout = 30\n").unwrap();
        assert!(!parsed.tun.udp_enabled);
        assert_eq!(parsed.tun.udp_timeout, 30);
        let round = toml::to_string_pretty(&parsed).unwrap();
        assert!(round.contains("udp_enabled = false"));
        assert!(round.contains("udp_timeout = 30"));
        let back: Config = toml::from_str(&round).unwrap();
        assert_eq!(back, parsed);
    }

    #[test]
    fn bypass_hosts_absent_means_empty_so_sending_a_config_back_is_lossless() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        assert!(parsed.general.bypass_hosts.is_empty());

        // 后台发出去的配置里空名单被省略；原样送回来（TOML 或 IPC 的 JSON）不能多出东西
        let mut sent = General::default();
        sent.bypass_hosts.clear();
        let toml_text = toml::to_string(&sent).unwrap();
        assert!(!toml_text.contains("bypass_hosts"));
        let back: General = toml::from_str(&toml_text).unwrap();
        assert_eq!(back, sent);
        let json_text = serde_json::to_string(&sent).unwrap();
        assert!(!json_text.contains("bypass_hosts"));
        let back: General = serde_json::from_str(&json_text).unwrap();
        assert_eq!(back, sent);
    }

    #[test]
    fn fresh_default_config_still_carries_the_legacy_bypass_list() {
        // 全新安装：旧版默认名单照旧出现在默认配置里，随后被迁移成置顶直连规则
        assert_eq!(
            General::default().bypass_hosts,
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
    fn general_and_tun_limit_defaults_are_backward_compatible() {
        let parsed: Config = toml::from_str("[general]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        assert_eq!(parsed.general.max_connections, 4096);
        assert_eq!(parsed.general.handshake_timeout_secs, 10);
        assert_eq!(parsed.tun.max_sessions, 200);
        assert_eq!(parsed.tun.tcp_timeout_secs, 600);

        let text = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!text.contains("max_connections"));
        assert!(!text.contains("handshake_timeout_secs"));
        assert!(!text.contains("max_sessions"));
        assert!(!text.contains("tcp_timeout_secs"));

        let custom: Config = toml::from_str(
            "[general]\nmax_connections = 0\nhandshake_timeout_secs = 5\n[tun]\nmax_sessions = 512\ntcp_timeout_secs = 120\n",
        )
        .unwrap();
        assert_eq!(custom.general.max_connections, 0);
        assert_eq!(custom.general.handshake_timeout_secs, 5);
        assert_eq!(custom.tun.max_sessions, 512);
        assert_eq!(custom.tun.tcp_timeout_secs, 120);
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
}
