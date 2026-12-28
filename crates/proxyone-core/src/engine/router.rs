//! 出站路由：转发规则（代理/直连/CF 优选）→ gfwlist → GeoData → 上游优先级链。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::config::{RouteAction, RouteRule};
use crate::split::{RuleSource, SplitDecision, SplitMatcher};

use super::log_agg::{self, LogCategory};
use super::rules::{ConnGuard, Verdict};
use super::state::{EngineCtx, HealthStatus, LogLevel};
use super::stream::PrefixedStream;
use super::upstream::{self, DialError};

#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("直连失败: {0}")]
    Direct(String),
    #[error("所有上游均连接失败: {0}")]
    Exhausted(String),
    #[error("已拒绝: {0}")]
    Rejected(String),
}

/// 目标是否为「已无域名映射的字面 fake-IP」。纯函数，便于单测。
///
/// TUN 的 virtual DNS 给每个域名分配一个池内假地址，映射只保留一段时间。应用
/// 用到超过保留期的缓存时，连接以字面 fake-IP 到达引擎，真实域名已无从得知。
/// 热路径使用预解析的池，避免每条连接重新解析配置里的 CIDR。
pub(crate) fn is_stale_fake_ip_in_pool(host: &str, pool: &cidr::Ipv4Cidr) -> bool {
    host.parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| pool.contains(&ip))
}

#[cfg(test)]
pub(crate) fn is_stale_fake_ip(cfg: &crate::config::Config, host: &str) -> bool {
    let pool = crate::platform::tun_routes_spec::fake_ip_pool_from_config(&cfg.tun.fake_ip_pool);
    is_stale_fake_ip_in_pool(host, &pool)
}

/// 编译后的规则表与版本号一起使用的快照。
///
/// `rules` 保留完整规则（含禁用项），`index` 只记录启用规则的匹配桶。两者
/// 在构建后不可变；规则热更新时整体替换，因此查询不需要额外加锁或校验版本。
#[derive(Debug, Clone)]
pub struct RuleSet {
    rules: Arc<Vec<RouteRule>>,
    index: RuleIndex,
}

impl RuleSet {
    pub fn new(rules: Vec<RouteRule>) -> Self {
        Self::from_arc(Arc::new(rules))
    }

    pub fn from_arc(rules: Arc<Vec<RouteRule>>) -> Self {
        let index = RuleIndex::compile(&rules);
        Self { rules, index }
    }

    pub fn rules(&self) -> &[RouteRule] {
        &self.rules
    }

    pub fn rules_arc(&self) -> &Arc<Vec<RouteRule>> {
        &self.rules
    }

    /// host 必须已由 [`normalize_host`] 归一化。
    pub(crate) fn match_rule_normalized(&self, host: &str, port: u16) -> Option<usize> {
        self.index.match_rule(host, port, &self.rules)
    }
}

/// 规则匹配索引：按模式形态分桶，查询时只检查可能命中的规则。
///
/// - 普通模式（精确匹配或裸域后缀）放入 `suffix`；
/// - `*.domain` 单独放入 `star_suffix`，只匹配真子域、不匹配 apex；
/// - 尾部 `*` 模式放入 `prefix`，按规则顺序保留，查询时检查 `starts_with`。
///
/// 桶内下标升序，查询取所有命中桶中的最小下标，保持 first-match 语义。
#[derive(Debug, Default, Clone)]
struct RuleIndex {
    suffix: HashMap<String, Vec<usize>>,
    star_suffix: HashMap<String, Vec<usize>>,
    prefix: Vec<(String, usize)>,
}

impl RuleIndex {
    fn compile(rules: &[RouteRule]) -> Self {
        let mut index = Self::default();
        for (idx, rule) in rules.iter().enumerate() {
            if !rule.enabled {
                continue;
            }
            let pattern = normalize_host(&rule.host);
            let pattern = pattern.as_ref();
            if pattern.is_empty() {
                continue;
            }
            if let Some(domain) = pattern.strip_prefix("*.") {
                index
                    .star_suffix
                    .entry(domain.to_string())
                    .or_default()
                    .push(idx);
            } else if let Some(prefix) = pattern.strip_suffix('*') {
                index.prefix.push((prefix.to_string(), idx));
            } else {
                index
                    .suffix
                    .entry(pattern.to_string())
                    .or_default()
                    .push(idx);
            }
        }
        index
    }

    fn match_rule(&self, host: &str, port: u16, rules: &[RouteRule]) -> Option<usize> {
        if host.is_empty() {
            return None;
        }
        let mut best: Option<usize> = None;
        if let Some(bucket) = self.suffix.get(host) {
            consider_bucket(bucket, port, rules, &mut best);
        }
        // 枚举每个 '.' 之后的真后缀：普通后缀模式与 *.domain 都只看这些后缀
        // （*.domain 不看完整 host，因此不会命中 apex）。
        for (dot, _) in host.match_indices('.') {
            let suffix = &host[dot + 1..];
            if let Some(bucket) = self.suffix.get(suffix) {
                consider_bucket(bucket, port, rules, &mut best);
            }
            if let Some(bucket) = self.star_suffix.get(suffix) {
                consider_bucket(bucket, port, rules, &mut best);
            }
        }
        // prefix 按下标升序存放；一旦下标不优于当前答案即可停止。
        for (prefix, idx) in &self.prefix {
            if best.is_some_and(|b| *idx >= b) {
                break;
            }
            if host.starts_with(prefix) && port_matches(rules, *idx, port) {
                best = Some(*idx);
                break;
            }
        }
        best
    }
}

fn consider_bucket(bucket: &[usize], port: u16, rules: &[RouteRule], best: &mut Option<usize>) {
    for &idx in bucket {
        if best.is_some_and(|b| idx >= b) {
            break;
        }
        if port_matches(rules, idx, port) {
            *best = Some(idx);
            break;
        }
    }
}

fn port_matches(rules: &[RouteRule], idx: usize, port: u16) -> bool {
    rules
        .get(idx)
        .is_some_and(|rule| rule.port.is_none_or(|p| p == port))
}

/// 纯函数：给定按配置顺序排列的优先级、状态与启停标记，产出本连接的候选尝试顺序。
///
/// 已停用的上游不参与；其余规则：优先级数字小者优先（同优先级按配置顺序）；
/// 状态为 DOWN 的候选仅在全部 DOWN 时才参与尝试（尽力拨号）。
pub fn candidate_order(
    priorities: &[i32],
    statuses: &[HealthStatus],
    enabled: &[bool],
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..priorities.len())
        .filter(|&i| enabled.get(i).copied().unwrap_or(true))
        .collect();
    order.sort_by_key(|&i| (priorities[i], i));
    let eligible: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| statuses.get(i).copied() != Some(HealthStatus::Down))
        .collect();
    if eligible.is_empty() { order } else { eligible }
}

/// 单条模式匹配（host 需已归一化）。
///
/// `*.example.com` 仅子域；`192.168.*` 前缀通配；
/// 其余为域名后缀（含裸域）或 IP 字面量精确匹配。
fn pattern_matches(host: &str, pattern: &str) -> bool {
    let pattern = normalize_host(pattern);
    let pattern = pattern.as_ref();
    if pattern.is_empty() {
        return false;
    }
    if let Some(domain) = pattern.strip_prefix("*.") {
        subdomain_of(host, domain).is_some()
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        host.starts_with(prefix)
    } else {
        host == pattern || subdomain_of(host, pattern).is_some()
    }
}

/// 转发规则 first-match：返回命中的规则下标。
///
/// - 规则按配置顺序自上而下匹配，命中即停；
/// - `port` 不匹配时继续尝试下一条（不是整表不匹配）；
/// - `enabled = false` 的规则直接跳过。
pub fn match_rule(host: &str, port: u16, rules: &[RouteRule]) -> Option<usize> {
    let host = normalize_host(host);
    if host.is_empty() {
        return None;
    }
    match_rule_normalized(host.as_ref(), port, rules)
}

fn match_rule_normalized(host: &str, port: u16, rules: &[RouteRule]) -> Option<usize> {
    rules.iter().position(|rule| {
        rule.enabled && rule.port.is_none_or(|p| p == port) && pattern_matches(host, &rule.host)
    })
}

/// 小写化、去 FQDN 尾点、去 IPv6 方括号；已是规范形式时零分配借用。
fn normalize_host(s: &str) -> Cow<'_, str> {
    let s = s.trim();
    let s = s.strip_suffix('.').unwrap_or(s);
    let s = s.trim_start_matches('[').trim_end_matches(']');
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

/// `host` 是 `domain` 的子域时返回剩余前缀（以 `.` 结尾），否则 `None`。
fn subdomain_of<'a>(host: &'a str, domain: &str) -> Option<&'a str> {
    host.strip_suffix(domain).filter(|s| s.ends_with('.'))
}

/// 直连拨号：零上游回退与 cf 回落共用，失败不影响上游健康状态。
async fn dial_direct(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
) -> Result<(Route, PrefixedStream), ConnectError> {
    let timeout = Duration::from_secs(ctx.cfg.health.timeout_secs.max(1));
    match upstream::connect_timeout(&format!("{host}:{port}"), timeout).await {
        Ok(s) => {
            if ctx.cfg.general.forward_log {
                log_agg::record(
                    ctx,
                    LogCategory::Forward,
                    format!("→ {proto} {host}:{port} 直连"),
                );
            }
            Ok((Route::Direct, PrefixedStream::new(s, Vec::new())))
        }
        Err(e) => Err(ConnectError::Direct(format!(
            "直连 {host}:{port} 失败: {e}"
        ))),
    }
}

/// 规则命中 `direct`：日志标注规则来源，失败不回落。
async fn dial_rule_direct(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
    rule: usize,
) -> Result<(Route, PrefixedStream), ConnectError> {
    let timeout = Duration::from_secs(ctx.cfg.health.timeout_secs.max(1));
    match upstream::connect_timeout(&format!("{host}:{port}"), timeout).await {
        Ok(s) => {
            if ctx.cfg.general.forward_log {
                log_agg::record(
                    ctx,
                    LogCategory::Forward,
                    format!("→ {proto} {host}:{port} [规则#{} 直连]", rule + 1),
                );
            }
            Ok((
                Route::RuleDirect { rule },
                PrefixedStream::new(s, Vec::new()),
            ))
        }
        Err(e) => Err(ConnectError::Direct(format!(
            "规则#{} 直连 {host}:{port} 失败: {e}",
            rule + 1
        ))),
    }
}

/// 上游进程出站（Windows TUN 逐流拦截）：绑定物理网卡直连，不进任何上游，失败不回落。
#[cfg(target_os = "windows")]
async fn dial_exempt_direct(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
) -> Result<(Route, PrefixedStream), ConnectError> {
    let timeout = Duration::from_secs(ctx.cfg.health.timeout_secs.max(1));
    match upstream::connect_timeout(&format!("{host}:{port}"), timeout).await {
        Ok(s) => {
            if ctx.cfg.general.forward_log {
                log_agg::record(
                    ctx,
                    LogCategory::Forward,
                    format!("→ {proto} {host}:{port} [上游进程出站 直连]"),
                );
            }
            Ok((Route::Direct, PrefixedStream::new(s, Vec::new())))
        }
        Err(e) => Err(ConnectError::Direct(format!(
            "上游进程出站 {host}:{port} 直连失败: {e}"
        ))),
    }
}

/// 自动分流直连：日志标注来源，失败不回落。
async fn dial_split_direct(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
    source: RuleSource,
    detail: Option<&str>,
) -> Result<(Route, PrefixedStream), ConnectError> {
    let timeout = Duration::from_secs(ctx.cfg.health.timeout_secs.max(1));
    match upstream::connect_timeout(&format!("{host}:{port}"), timeout).await {
        Ok(s) => {
            if ctx.cfg.general.forward_log {
                let tag = detail
                    .map(|d| format!("{}({d})", source.label()))
                    .unwrap_or_else(|| source.label().to_string());
                log_agg::record(
                    ctx,
                    LogCategory::Forward,
                    format!("→ {proto} {host}:{port} [自动分流 {tag} 直连]"),
                );
            }
            Ok((
                Route::SplitDirect { source },
                PrefixedStream::new(s, Vec::new()),
            ))
        }
        Err(e) => Err(ConnectError::Direct(format!(
            "自动分流直连 {host}:{port} 失败: {e}"
        ))),
    }
}

/// 本连接的出站路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// 直连目标（零上游 / cf 回落零上游）。
    Direct,
    /// 经配置中第 `usize` 个上游隧道转发（优先级链）。
    Upstream(usize),
    /// 规则命中 `direct`。
    RuleDirect { rule: usize },
    /// 规则命中 `proxy`，强制使用第 `idx` 个上游。
    RuleUpstream { rule: usize, idx: usize },
    /// 规则命中 `cf`，拨优选 IP。
    Pinned { rule: usize, ip: std::net::IpAddr },
    /// 自动分流判定直连（来源用于日志标注）。
    SplitDirect { source: RuleSource },
}

impl Route {
    /// 上游索引：用于流量记账与 `Proxy-Authorization`。
    pub fn upstream_idx(self) -> Option<usize> {
        match self {
            Route::Upstream(idx) => Some(idx),
            Route::RuleUpstream { idx, .. } => Some(idx),
            Route::Direct
            | Route::RuleDirect { .. }
            | Route::Pinned { .. }
            | Route::SplitDirect { .. } => None,
        }
    }
}

/// 守卫纯函数：隧道失败是否应触发健康检查。
fn should_trigger(route: Route, failed: bool) -> bool {
    failed && route.upstream_idx().is_some()
}

/// 转发阶段上游侧连接失败 → 静默触发一轮健康检查。
pub fn note_upstream_failure(ctx: &Arc<EngineCtx>, route: Route, failed: bool) {
    if should_trigger(route, failed) {
        let _ = ctx.health_tx.try_send(());
    }
}

fn resolve_upstream(ctx: &Arc<EngineCtx>, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    // 已停用的上游视同不存在：规则回退到优先级链
    ctx.upstream_by_name
        .get(name)
        .into_iter()
        .flatten()
        .copied()
        .find(|&i| ctx.state.upstream_enabled(i))
}

/// 尝试一个上游；失败时完成标记 DOWN / 触发健康检查并返回错误描述。
async fn try_upstream(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
    i: usize,
) -> Result<PrefixedStream, String> {
    let name = ctx.cfg.upstreams[i].name.clone();
    // 双保险：候选列表已不含停用的上游，这里兜住按名字直接指定的情况
    if !ctx.state.upstream_enabled(i) {
        return Err(format!("[{name}] 已停用"));
    }
    // TUN 期间没有出站豁免的本机上游：转发过去必然形成环路，直接拒绝（不判为 DOWN）
    if super::egress::upstream_blocked(&ctx.cfg.upstreams[i].addr) {
        return Err(format!(
            "TUN 模式下本机上游 [{name}] 尚未建立出站豁免，为防止环路暂不转发"
        ));
    }
    match upstream::dial(ctx, i, host, port).await {
        Ok(s) => {
            ctx.state.record_conn(i);
            if ctx.state.set_active_idx(i) {
                ctx.log(
                    LogLevel::Ok,
                    format!("🔀 使用上游 [{name}] 服务 {host}:{port}"),
                );
            }
            if ctx.cfg.general.forward_log {
                log_agg::record(
                    ctx,
                    LogCategory::Forward,
                    format!("→ {proto} {host}:{port} 经 [{name}]"),
                );
            }
            Ok(s)
        }
        Err(DialError::ProxyDown(msg)) => {
            let changed = ctx.mark_down(i);
            if changed {
                ctx.log(
                    LogLevel::Error,
                    format!("⛔ 上游 [{name}] 拨号失败 → 标记 DOWN: {msg}"),
                );
            } else {
                log_agg::record(
                    ctx,
                    LogCategory::ProxyDown,
                    format!("上游 [{name}] 拨号失败（已 DOWN）: {msg}"),
                );
            }
            let _ = ctx.health_tx.try_send(());
            Err(format!("[{name}] {msg}"))
        }
        Err(DialError::OriginUnreachable(msg)) => {
            log_agg::record(
                ctx,
                LogCategory::OriginUnreachable,
                format!("经上游 [{name}] 连接 {host}:{port} 失败: {msg}"),
            );
            Err(format!("[{name}] {msg}"))
        }
    }
}

/// 按优先级链拨号；零上游（或全部停用）时退化为直连。
async fn connect_chain(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
    skip: Option<usize>,
) -> Result<(Route, PrefixedStream), ConnectError> {
    if !ctx.state.any_enabled() {
        return dial_direct(ctx, proto, host, port).await;
    }
    let mut errs: Vec<String> = Vec::new();
    for i in ctx.candidates().iter().copied() {
        if Some(i) == skip {
            continue;
        }
        match try_upstream(ctx, proto, host, port, i).await {
            Ok(s) => return Ok((Route::Upstream(i), s)),
            Err(e) => errs.push(e),
        }
    }
    // 逐个列出：只留最后一个会把首发原因（如上游拨号失败）淹没在后续的连带
    // 错误里——全部 DOWN 时轮到的下一个上游往往报「尚未建立出站豁免」。
    if errs.is_empty() {
        errs.push("无候选上游".to_string());
    }
    Err(ConnectError::Exhausted(errs.join("；")))
}

/// 拨优选 IP：纯 TCP，TLS 由客户端完成（探活阶段才校验证书）。
async fn dial_pinned(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
    ip: std::net::IpAddr,
    rule: usize,
) -> Result<PrefixedStream, String> {
    let timeout = Duration::from_millis(ctx.cfg.cf_pool.dial_timeout_ms.clamp(200, 10_000));
    let started = Instant::now();
    match upstream::connect_timeout(&format!("{ip}:{port}"), timeout).await {
        Ok(s) => {
            if ctx.cfg.general.forward_log {
                log_agg::record(
                    ctx,
                    LogCategory::Forward,
                    format!(
                        "→ {proto} {host}:{port} [规则#{} 优选] {ip} (tcp {}ms)",
                        rule + 1,
                        started.elapsed().as_millis()
                    ),
                );
            }
            Ok(PrefixedStream::new(s, Vec::new()))
        }
        Err(e) => Err(format!("{ip}:{port} 连接失败: {e}")),
    }
}

/// 一次选路的结果：避免 connect_tracked / connect_target_with 重复归一化与匹配。
struct Selection<'a> {
    normalized_host: Cow<'a, str>,
    rule_idx: Option<usize>,
    direct_without_rule: bool,
    split: Option<Arc<SplitDecision>>,
    verdict: Verdict,
}

/// 用一份规则快照完成一次完整选路判定（规则 → 零上游 → 自动分流）。
fn select_route<'a>(
    ctx: &EngineCtx,
    rules: &RuleSet,
    host: &'a str,
    port: u16,
    split: Option<&SplitMatcher>,
) -> Selection<'a> {
    let normalized_host = normalize_host(host);
    let rule_idx = if normalized_host.is_empty() {
        None
    } else {
        rules
            .match_rule_normalized(normalized_host.as_ref(), port)
            .filter(|&i| rules.rules()[i].action != RouteAction::Unknown)
    };
    if let Some(ri) = rule_idx {
        let rule = &rules.rules()[ri];
        return Selection {
            normalized_host,
            rule_idx: Some(ri),
            direct_without_rule: false,
            split: None,
            verdict: Verdict::Rule {
                action: rule.action,
                upstream: rule.upstream.clone(),
            },
        };
    }
    // 全部上游被临时停用时与零上游同样处理：不查自动分流，直接直连
    let direct_without_rule = !ctx.state.any_enabled();
    let split_decision =
        if !direct_without_rule && ctx.cfg.split_routing.enabled && !normalized_host.is_empty() {
            split.and_then(|s| s.decide(normalized_host.as_ref()))
        } else {
            None
        };
    let verdict = if direct_without_rule {
        Verdict::Direct
    } else if let Some(decision) = &split_decision {
        match decision.action {
            RouteAction::Direct => Verdict::Direct,
            RouteAction::Proxy | RouteAction::Cf | RouteAction::Unknown => Verdict::Chain,
        }
    } else {
        Verdict::Chain
    };
    Selection {
        normalized_host,
        rule_idx: None,
        direct_without_rule,
        split: split_decision,
        verdict,
    }
}

/// 为目标 `host:port` 选择一条出站路径并建立连接。
///
/// 顺序：转发规则（first-match）→ 零上游 → 上游优先级链。
/// `cf` 规则失败（无候选 / 拨号失败）回落上游链；零上游时链本身退化为直连。
///
/// 只选路、不登记连接；引擎的处理流程走 [`connect_tracked`]，这里供测试直接调用。
#[cfg(test)]
pub async fn connect_target(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
) -> Result<(Route, PrefixedStream), ConnectError> {
    let (rules, _) = ctx.rules.snapshot_set();
    let selection = select_route(ctx, &rules, host, port, Some(&ctx.split));
    connect_target_with(ctx, proto, host, port, &rules, &selection).await
}

/// 按给定的一份规则表选路并建连接；规则表由调用方从 [`super::rules::RuleTable`] 取快照。
async fn connect_target_with(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
    rules: &RuleSet,
    selection: &Selection<'_>,
) -> Result<(Route, PrefixedStream), ConnectError> {
    let rule_slice = rules.rules();
    // TUN 期间以字面 fake-IP 到达 = virtual DNS 的映射已过期：真实域名已无从得知。
    // 直连会连到一个不存在的地址；转给上游则上游替我们去连它，再被逐流拦截
    // 误判成上游出站、豁免成黑洞路由。立即拒绝，应用随之重新解析。
    if super::egress::bypass_active() && is_stale_fake_ip_in_pool(host, &ctx.fake_ip_pool) {
        return Err(ConnectError::Rejected(format!(
            "fake-IP {host} 无域名映射（应用缓存了过期的解析结果）"
        )));
    }
    // TUN 环路看门狗：同一目标短时间反复出现是环路的特征
    if super::egress::bypass_active() {
        super::tun_watch::note_target(host, port);
    }
    // Windows TUN：本机上游客户端自己的出站被 TUN 捕获后若再转回上游即成环
    // （单条连接 1 秒内放大数百次）。在规则判定之前识别并改为直连。
    #[cfg(target_os = "windows")]
    if super::egress::bypass_active() && crate::platform::tun_guard::intercept(host, port) {
        return dial_exempt_direct(ctx, proto, host, port).await;
    }
    let _ = &selection.normalized_host;
    if let Some(ri) = selection.rule_idx {
        let rule = &rule_slice[ri];
        if rule.action != RouteAction::Unknown {
            ctx.state.record_rule_hit(ri);
        }
        match rule.action {
            RouteAction::Direct => {
                return dial_rule_direct(ctx, proto, host, port, ri).await;
            }
            RouteAction::Proxy => {
                if let Some(idx) = resolve_upstream(ctx, &rule.upstream) {
                    match try_upstream(ctx, proto, host, port, idx).await {
                        Ok(s) => {
                            return Ok((Route::RuleUpstream { rule: ri, idx }, s));
                        }
                        Err(e) => {
                            ctx.log(
                                LogLevel::Warn,
                                format!(
                                    "规则#{} 指定上游 [{}] 失败（{e}），回退优先级链",
                                    ri + 1,
                                    rule.upstream
                                ),
                            );
                        }
                    }
                    return connect_chain(ctx, proto, host, port, Some(idx)).await;
                }
                return connect_chain(ctx, proto, host, port, None).await;
            }
            RouteAction::Cf => {
                if let Some(ip) = ctx.pool.pick(rule) {
                    match dial_pinned(ctx, proto, host, port, ip, ri).await {
                        Ok(s) => {
                            ctx.state.record_rule_ip(ri, ip);
                            return Ok((Route::Pinned { rule: ri, ip }, s));
                        }
                        Err(e) => {
                            ctx.log(
                                LogLevel::Warn,
                                format!("规则#{} 优选拨号失败（{e}），回退上游链", ri + 1),
                            );
                            ctx.pool.note_dial_failure(rule, ip);
                        }
                    }
                } else {
                    ctx.pool.ensure_host(rule);
                    if ctx.cf_miss_logged.lock().unwrap().insert(ri) {
                        ctx.log(
                            LogLevel::Warn,
                            format!(
                                "规则#{}（{}）优选无可用候选 → 回退上游链",
                                ri + 1,
                                rule.host
                            ),
                        );
                    }
                }
                return connect_chain(ctx, proto, host, port, None).await;
            }
            RouteAction::Unknown => {}
        }
    }

    // 规则未命中且零上游时仍走直连
    if selection.direct_without_rule {
        return dial_direct(ctx, proto, host, port).await;
    }
    if let Some(decision) = &selection.split {
        match decision.action {
            RouteAction::Direct => {
                return dial_split_direct(
                    ctx,
                    proto,
                    host,
                    port,
                    decision.source,
                    decision.detail.as_deref(),
                )
                .await;
            }
            RouteAction::Proxy => {
                if ctx.cfg.general.forward_log {
                    let tag = decision
                        .detail
                        .as_deref()
                        .map(|d| format!("{}({d})", decision.source.label()))
                        .unwrap_or_else(|| decision.source.label().to_string());
                    log_agg::record(
                        ctx,
                        LogCategory::Forward,
                        format!("→ {proto} {host}:{port} [自动分流 {tag} 代理]"),
                    );
                }
                return connect_chain(ctx, proto, host, port, None).await;
            }
            RouteAction::Cf | RouteAction::Unknown => {}
        }
    }
    connect_chain(ctx, proto, host, port, None).await
}

/// 带登记的连接：选路结论登记在引擎里，转发规则变化且结论不同时连接会被断开。
pub struct Connected {
    pub route: Route,
    pub stream: PrefixedStream,
    pub guard: ConnGuard,
}

/// 为目标建连接并登记选路结论：规则热更新时只断开结论变了的连接，
/// 见 [`EngineCtx::set_rules`]。
pub async fn connect_tracked(
    ctx: &Arc<EngineCtx>,
    proto: &str,
    host: &str,
    port: u16,
) -> Result<Connected, ConnectError> {
    let (rules, version) = ctx.rules.snapshot_set();
    let selection = select_route(ctx, &rules, host, port, Some(&ctx.split));
    let verdict = selection.verdict.clone();
    let (route, stream) = connect_target_with(ctx, proto, host, port, &rules, &selection).await?;
    let guard = ctx.conns.register_with_split(
        &ctx.rules,
        &ctx.cfg,
        Some(&ctx.split),
        host,
        port,
        verdict,
        version,
    );
    Ok(Connected {
        route,
        stream,
        guard,
    })
}

/// 选路时实际生效的规则：动作未知的规则不生效，目标按「没有命中规则」处理。
pub(super) fn effective_rule<'a>(
    rules: &'a [RouteRule],
    host: &str,
    port: u16,
) -> Option<(usize, &'a RouteRule)> {
    match_rule(host, port, rules)
        .filter(|&i| rules[i].action != RouteAction::Unknown)
        .map(|i| (i, &rules[i]))
}

/// 使用已编译索引的 [`effective_rule`]；host 在内部只归一化一次。
pub(super) fn effective_rule_set<'a>(
    rules: &'a RuleSet,
    host: &str,
    port: u16,
) -> Option<(usize, &'a RouteRule)> {
    let host = normalize_host(host);
    if host.is_empty() {
        return None;
    }
    rules
        .match_rule_normalized(host.as_ref(), port)
        .filter(|&i| rules.rules()[i].action != RouteAction::Unknown)
        .map(|i| (i, &rules.rules()[i]))
}

/// 与 [`plan_route`] 相同，但按给定的一份规则表判定（规则表可以热更新）。
pub fn plan_route_with(
    rules: &[RouteRule],
    cfg: &crate::config::Config,
    host: &str,
    port: u16,
) -> RoutePlan {
    plan_route_with_split(rules, cfg, None, host, port)
}

/// 带自动分流快照的选路结论；`split = None` 时仅评估手动规则与旧回退路径。
///
/// 只看配置本身：配置里有上游就算有上游。运行中的引擎可能已把上游全部停用，
/// 需要按运行时状态回答时用 [`plan_route_with_upstreams`]。
pub fn plan_route_with_split(
    rules: &[RouteRule],
    cfg: &crate::config::Config,
    split: Option<&SplitMatcher>,
    host: &str,
    port: u16,
) -> RoutePlan {
    plan_route_with_upstreams(rules, cfg, split, has_upstream(cfg), host, port)
}

/// 配置里是否有启用的上游（全部 `enabled = false` 等同零上游）。
pub fn has_upstream(cfg: &crate::config::Config) -> bool {
    cfg.upstreams.iter().any(|u| u.enabled)
}

/// 同 [`plan_route_with_split`]，但「是否有上游」由调用方给出：运行中的引擎以
/// [`StateStore::any_enabled`] 为准（临时停用不写回不可变的配置），没在运行时看配置。
pub fn plan_route_with_upstreams(
    rules: &[RouteRule],
    cfg: &crate::config::Config,
    split: Option<&SplitMatcher>,
    has_upstream: bool,
    host: &str,
    port: u16,
) -> RoutePlan {
    if let Some((index, rule)) = effective_rule(rules, host, port) {
        return RoutePlan::Rule {
            index,
            action: rule.action,
        };
    }
    if !has_upstream {
        return RoutePlan::DirectWithoutRule;
    }
    if cfg.split_routing.enabled
        && let Some(split) = split
        && let Some(decision) = split.decide(host)
    {
        return RoutePlan::Split {
            action: decision.action,
            source: decision.source,
            detail: decision.detail.clone(),
        };
    }
    RoutePlan::Chain
}

/// 同 [`plan_route_with_upstreams`]，但使用已编译规则索引的 [`RuleSet`]。
pub fn plan_route_with_set(
    rules: &RuleSet,
    cfg: &crate::config::Config,
    split: Option<&SplitMatcher>,
    has_upstream: bool,
    host: &str,
    port: u16,
) -> RoutePlan {
    if let Some((index, rule)) = effective_rule_set(rules, host, port) {
        return RoutePlan::Rule {
            index,
            action: rule.action,
        };
    }
    if !has_upstream {
        return RoutePlan::DirectWithoutRule;
    }
    if cfg.split_routing.enabled
        && let Some(split) = split
        && let Some(decision) = split.decide(host)
    {
        return RoutePlan::Split {
            action: decision.action,
            source: decision.source,
            detail: decision.detail.clone(),
        };
    }
    RoutePlan::Chain
}

/// 一次选路的结论（不建连接）：后台用它回答「这个域名会走哪条线路」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutePlan {
    /// 命中第 `index` 条规则（从 0 起），按规则的动作走。
    Rule { index: usize, action: RouteAction },
    /// 没有命中规则：没有配置上游。
    DirectWithoutRule,
    /// 没有命中规则：走上游优先级链。
    Chain,
    /// 自动分流（gfwlist / GeoData）给出的代理或直连结论。
    Split {
        action: RouteAction,
        source: RuleSource,
        detail: Option<String>,
    },
}

/// 判断 `host:port` 会走哪条线路，不建连接。
///
/// 判定顺序与 [`connect_target`] 一致：转发规则（first-match）→ 零上游 → 上游优先级链。
/// 只给出规则指定的动作；规则指定失败后的回落（上游拨不通、优选无候选）不在这里体现。
/// 动作未知的规则与 [`connect_target`] 一样视同未命中。
pub fn plan_route(cfg: &crate::config::Config, host: &str, port: u16) -> RoutePlan {
    plan_route_with(&cfg.routes, cfg, host, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::{Config, RouteRule};
    use crate::engine::state::StateStore;
    use tokio::net::TcpListener;

    const UP: HealthStatus = HealthStatus::Up;
    const DOWN: HealthStatus = HealthStatus::Down;
    const UNKNOWN: HealthStatus = HealthStatus::Unknown;

    fn statuses(values: &[HealthStatus]) -> Vec<HealthStatus> {
        values.to_vec()
    }

    /// 测试用引擎上下文：真实 Config/StateStore，超时压到 1s。
    /// 传入的 host 模式转换为置顶 direct 规则。
    fn ctx_with(rules: &[&str], upstreams: bool) -> Arc<EngineCtx> {
        let mut cfg = Config::default();
        if !upstreams {
            cfg.upstreams.clear();
        }
        cfg.routes = rules
            .iter()
            .map(|host| rule(host, RouteAction::Direct))
            .collect();
        cfg.health.timeout_secs = 1;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        EngineCtx::new(Arc::new(cfg.clone()), Arc::new(StateStore::new(&cfg)), tx)
    }

    fn ctx_routed(rules: Vec<RouteRule>, upstreams: bool) -> Arc<EngineCtx> {
        let mut cfg = Config::default();
        if !upstreams {
            cfg.upstreams.clear();
        }
        cfg.routes = rules;
        cfg.health.timeout_secs = 1;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        EngineCtx::new(Arc::new(cfg.clone()), Arc::new(StateStore::new(&cfg)), tx)
    }

    fn rule(host: &str, action: RouteAction) -> RouteRule {
        RouteRule {
            host: host.into(),
            action,
            ..RouteRule::default()
        }
    }

    #[test]
    fn orders_by_priority_then_config_index() {
        let pri = [2, 1, 1];
        let st = statuses(&[UP, UP, UP]);
        assert_eq!(candidate_order(&pri, &st, &[true; 3]), vec![1, 2, 0]);
    }

    #[test]
    fn skips_down_but_keeps_priority_order() {
        let pri = [1, 2, 3];
        let st = statuses(&[DOWN, UP, UP]);
        assert_eq!(candidate_order(&pri, &st, &[true; 3]), vec![1, 2]);
    }

    #[test]
    fn all_down_falls_back_to_all() {
        let pri = [1, 2];
        let st = statuses(&[DOWN, DOWN]);
        assert_eq!(candidate_order(&pri, &st, &[true; 3]), vec![0, 1]);
    }

    #[test]
    fn disabled_upstreams_never_enter_the_candidate_order() {
        let pri = [1, 2, 3];
        let st = statuses(&[DOWN, UP, UP]);
        assert_eq!(candidate_order(&pri, &st, &[false, true, true]), vec![1, 2]);
        // 全部停用：没有候选，调用方按零上游处理（直连）
        assert!(candidate_order(&pri, &st, &[false; 3]).is_empty());
        // 启用的全部 DOWN 时仍尽力拨号，停用的不参与
        assert_eq!(
            candidate_order(&pri, &[DOWN, DOWN, DOWN], &[true, false, true]),
            vec![0, 2]
        );
    }

    #[test]
    fn all_upstreams_disabled_routes_like_zero_upstreams() {
        let cfg = Config::default();
        let mut off = cfg.clone();
        for u in &mut off.upstreams {
            u.enabled = false;
        }
        assert!(has_upstream(&cfg));
        assert!(!has_upstream(&off));
        assert_eq!(plan_route(&cfg, "www.example.com", 443), RoutePlan::Chain);
        assert_eq!(
            plan_route(&off, "www.example.com", 443),
            RoutePlan::DirectWithoutRule
        );
        // 运行时停用：配置里仍有上游，由调用方把「已无可用上游」传进来
        assert_eq!(
            plan_route_with_upstreams(&cfg.routes, &cfg, None, false, "www.example.com", 443),
            RoutePlan::DirectWithoutRule
        );
        // 命中规则时与启停无关
        let mut with_rule = off.clone();
        with_rule.routes = vec![rule("a.example.com", RouteAction::Proxy)];
        assert_eq!(
            plan_route(&with_rule, "a.example.com", 443),
            RoutePlan::Rule {
                index: 0,
                action: RouteAction::Proxy
            }
        );
    }

    /// 停用的上游不出现在运行时候选里；重新启用后立即回到候选。
    #[test]
    fn engine_candidates_follow_the_enable_switches() {
        let cfg = Config::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg.clone()), Arc::new(StateStore::new(&cfg)), tx);
        let n = cfg.upstreams.len();
        assert_eq!(ctx.candidates().len(), n);
        for i in 0..n {
            ctx.state.set_upstream_enabled(i, false);
        }
        assert!(ctx.candidates().is_empty());
        assert!(!ctx.state.any_enabled());
        let snap = ctx.state.snapshot();
        assert!(snap.upstreams.iter().all(|u| u.disabled));
        ctx.state.set_upstream_enabled(0, true);
        assert_eq!(ctx.candidates().as_ref(), &[0]);
        assert!(!ctx.state.snapshot().upstreams[0].disabled);
    }

    #[test]
    fn tunnel_failure_notifies_health_only_for_upstream_routes() {
        let cfg = Config::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let ctx = EngineCtx::new(Arc::new(cfg.clone()), Arc::new(StateStore::new(&cfg)), tx);

        note_upstream_failure(&ctx, Route::Direct, true);
        assert!(rx.try_recv().is_err());
        note_upstream_failure(&ctx, Route::Upstream(0), false);
        assert!(rx.try_recv().is_err());
        note_upstream_failure(&ctx, Route::Upstream(0), true);
        assert!(rx.try_recv().is_ok());
        // 规则指定的上游同样触发健康检查
        note_upstream_failure(&ctx, Route::RuleUpstream { rule: 0, idx: 0 }, true);
        assert!(rx.try_recv().is_ok());
        // 优选失败不牵涉上游健康
        note_upstream_failure(
            &ctx,
            Route::Pinned {
                rule: 0,
                ip: "1.2.3.4".parse().unwrap(),
            },
            true,
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn unknown_is_eligible() {
        let pri = [1, 2];
        let st = statuses(&[UNKNOWN, UNKNOWN]);
        assert_eq!(candidate_order(&pri, &st, &[true; 3]), vec![0, 1]);
    }

    #[test]
    fn match_rule_is_first_match_and_respects_port() {
        let mut r1 = rule("example.com", RouteAction::Direct);
        r1.port = Some(8443);
        let r2 = rule("*.example.com", RouteAction::Proxy);
        let r3 = rule("example.com", RouteAction::Cf);
        let rules = vec![r1, r2, r3];
        // 端口不匹配 → 继续下一条；`*.example.com` 仅子域，不匹配 apex
        assert_eq!(match_rule("example.com", 443, &rules), Some(2));
        assert_eq!(match_rule("example.com", 8443, &rules), Some(0));
        assert_eq!(match_rule("a.example.com", 443, &rules), Some(1));
        assert_eq!(match_rule("other.com", 443, &rules), None);
    }

    #[test]
    fn match_rule_skips_disabled() {
        let mut off = rule("a.com", RouteAction::Direct);
        off.enabled = false;
        let on = rule("a.com", RouteAction::Cf);
        assert_eq!(match_rule("a.com", 443, &[off, on]), Some(1));
    }

    #[test]
    fn compiled_rule_index_matches_linear_matcher_on_edge_cases() {
        let patterns = [
            "example.com",
            "*.example.com",
            "*.test",
            "a.b.test",
            "Example.COM.",
            "*.UPPER.test",
            "foo*",
            "*",
            "x*y",
            "127.*",
            "1.2.3.4",
            "*.",
            "*..",
            ".com",
            "a..com",
            "",
        ];
        let mut rules: Vec<RouteRule> = patterns
            .iter()
            .enumerate()
            .map(|(i, pattern)| {
                let mut r = rule(pattern, RouteAction::Direct);
                r.port = match i % 4 {
                    0 => None,
                    1 => Some(443),
                    2 => Some(8443),
                    _ => Some(80),
                };
                r.enabled = i % 7 != 5;
                r
            })
            .collect();
        // 重复 pattern 与禁用规则混排，验证取最小下标而不是桶内任意一条。
        let mut dup = rule("example.com", RouteAction::Proxy);
        dup.port = Some(80);
        rules.push(dup);
        let mut off = rule("example.com", RouteAction::Cf);
        off.enabled = false;
        rules.push(off);

        let hosts = [
            "example.com",
            "EXAMPLE.COM.",
            "a.example.com",
            "a.b.example.com",
            "example.com.",
            "example.com..",
            "a.test",
            "test",
            "A.B.TEST",
            "x.y.test",
            "foo",
            "foo.bar",
            "xyz",
            "anything",
            "127.0.0.1",
            "127.0.0.1:443",
            "1.2.3.4",
            ".com",
            "a..com",
            "",
            "   ",
            "[2001:db8::1]",
        ];
        let set = RuleSet::new(rules.clone());
        for port in [22, 80, 443, 8443] {
            for host in hosts {
                let expected = match_rule(host, port, &rules);
                let normalized = normalize_host(host);
                let got = if normalized.is_empty() {
                    None
                } else {
                    set.match_rule_normalized(normalized.as_ref(), port)
                };
                assert_eq!(got, expected, "host={host:?} port={port}");
            }
        }
    }

    #[test]
    fn candidate_cache_invalidates_on_status_and_enable_changes() {
        let cfg = Config::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let store = Arc::new(StateStore::new(&cfg));
        let ctx = EngineCtx::new(Arc::new(cfg.clone()), store.clone(), tx);
        let before = ctx.candidates();

        // 状态变化使该上游退到候选末尾，下一次读取必须重算。
        store.update(0, |u| u.status = HealthStatus::Down);
        let after = ctx.candidates();
        assert_ne!(before, after);

        // 停用/启用同样改变候选集合；重复设置不产生错误计数。
        let epoch = store.route_epoch();
        store.set_upstream_enabled(0, false);
        let epoch_after = store.route_epoch();
        assert!(epoch_after > epoch);
        assert!(!ctx.candidates().contains(&0));
        store.set_upstream_enabled(0, false);
        assert_eq!(store.route_epoch(), epoch_after);
        store.set_upstream_enabled(0, true);
        assert_eq!(ctx.candidates().as_ref(), after.as_ref());
    }

    #[test]
    fn stale_fake_ip_is_a_literal_inside_the_pool() {
        let mut cfg = Config::default();
        // 真机回归：应用缓存的 fake-IP 在映射过期后以字面形式到达
        assert!(is_stale_fake_ip(&cfg, "198.18.0.100"));
        assert!(is_stale_fake_ip(&cfg, "198.19.255.254"));
        // 池外地址、域名、带端口的写法都不是
        assert!(!is_stale_fake_ip(&cfg, "172.64.229.88"));
        assert!(!is_stale_fake_ip(&cfg, "198.20.0.1"));
        assert!(!is_stale_fake_ip(&cfg, "zcode.z.ai"));
        assert!(!is_stale_fake_ip(&cfg, "198.18.0.100:443"));
        // 池跟随配置；非法值回退默认池
        cfg.tun.fake_ip_pool = "10.255.0.0/16".into();
        assert!(is_stale_fake_ip(&cfg, "10.255.3.4"));
        assert!(!is_stale_fake_ip(&cfg, "198.18.0.100"));
        cfg.tun.fake_ip_pool = "bogus".into();
        assert!(is_stale_fake_ip(&cfg, "198.18.0.100"));
    }

    #[tokio::test]
    async fn bypassed_host_dials_direct_even_without_upstreams() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = ctx_with(&["127.*"], false);

        let (route, _up) = connect_target(&ctx, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        assert_eq!(route, Route::RuleDirect { rule: 0 });

        let (_sock, peer) = listener.accept().await.unwrap();
        assert_eq!(peer.ip().to_string(), "127.0.0.1");
    }

    #[tokio::test]
    async fn direct_failure_yields_direct_error_and_spares_upstreams() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let ctx = ctx_with(&["127.*"], true);

        let err = connect_target(&ctx, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap_err();
        assert!(matches!(err, ConnectError::Direct(_)));
        assert!(ctx.state.statuses().iter().all(|s| *s == UNKNOWN));
    }

    #[tokio::test]
    async fn zero_upstreams_falls_back_to_direct() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = ctx_with(&[], false);

        let (route, _up) = connect_target(&ctx, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        assert_eq!(route, Route::Direct);
        let (_sock, _peer) = listener.accept().await.unwrap();
    }

    /// 配置里有上游、但全部被临时停用：与零上游一样直连；规则指定的上游停用时同样回退。
    #[tokio::test]
    async fn all_upstreams_disabled_fall_back_to_direct() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = ctx_with(&[], true);
        let n = ctx.cfg.upstreams.len();
        assert!(n > 0);
        for i in 0..n {
            ctx.state.set_upstream_enabled(i, false);
        }

        let (route, _up) = connect_target(&ctx, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        assert_eq!(route, Route::Direct);
        let (_sock, _peer) = listener.accept().await.unwrap();

        // 规则点名一个已停用的上游：视同不存在，回退优先级链，而链已空 → 直连
        let mut pinned_rule = rule("127.0.0.1", RouteAction::Proxy);
        pinned_rule.upstream = ctx.cfg.upstreams[0].name.clone();
        let ctx2 = ctx_routed(vec![pinned_rule], true);
        for i in 0..n {
            ctx2.state.set_upstream_enabled(i, false);
        }
        let (route, _up) = connect_target(&ctx2, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        assert_eq!(route, Route::Direct);
        let (_sock, _peer) = listener.accept().await.unwrap();

        // 重新启用其中之一：候选里立刻有它
        ctx.state.set_upstream_enabled(0, true);
        assert_eq!(ctx.candidates().as_ref(), &[0]);
    }

    #[tokio::test]
    async fn direct_rule_wins_over_bypass_list_semantics() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut r = rule("127.0.0.1", RouteAction::Direct);
        r.port = Some(addr.port());
        let ctx = ctx_routed(vec![r], false);
        let (route, _up) = connect_target(&ctx, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        assert_eq!(route, Route::RuleDirect { rule: 0 });
    }

    #[tokio::test]
    async fn cf_rule_without_candidates_falls_back_to_direct_when_no_upstreams() {
        // 零上游 + cf 规则：优选无候选 → 回退链 → 链退化为直连。
        // 同时证明规则分派发生在「零上游」判断之前（否则 route 仍是 Direct，
        // 但不会经过池；此处以路由结果与连通性共同约束）。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut r = rule("127.0.0.1", RouteAction::Cf);
        r.port = Some(addr.port());
        r.candidates = vec!["127.0.0.1".into()];
        // 手写候选 127.0.0.1 + 目标端口 → 命中 pinned
        let ctx = ctx_routed(vec![r], false);
        let (route, _up) = connect_target(&ctx, "CONNECT", &addr.ip().to_string(), addr.port())
            .await
            .unwrap();
        assert!(
            matches!(route, Route::Pinned { ip, .. } if ip.to_string() == "127.0.0.1"),
            "cf 规则应在零上游场景仍生效"
        );
    }

    /// `plan_route` 只给结论不建连接：后台用它回答「这个域名会走哪条线路」。
    #[test]
    fn plan_route_mirrors_the_routing_order() {
        let cfg = Config {
            routes: vec![
                rule("api.example.com", RouteAction::Cf),
                rule("example.com", RouteAction::Direct),
            ],
            ..Config::default()
        };
        assert_eq!(
            plan_route(&cfg, "api.example.com", 443),
            RoutePlan::Rule {
                index: 0,
                action: RouteAction::Cf
            },
            "先写的先命中：范围小的规则要排在覆盖面大的规则前面"
        );
        assert_eq!(
            plan_route(&cfg, "www.example.com", 443),
            RoutePlan::Rule {
                index: 1,
                action: RouteAction::Direct
            },
            "父域名的规则也覆盖子域名"
        );
        assert_eq!(
            plan_route(&cfg, "printer.lan", 8080),
            RoutePlan::Chain,
            "没有命中规则且有上游时走优先级链"
        );
    }

    #[test]
    fn plan_route_matches_connect_target_on_unknown_rules_and_zero_upstreams() {
        let mut cfg = Config {
            routes: vec![rule("broken.example.com", RouteAction::Unknown)],
            ..Config::default()
        };
        assert_eq!(
            plan_route(&cfg, "broken.example.com", 443),
            RoutePlan::Chain,
            "动作未知的规则不算命中，按未命中继续"
        );
        cfg.upstreams.clear();
        assert_eq!(
            plan_route(&cfg, "host.example.com", 443),
            RoutePlan::DirectWithoutRule,
            "没有命中规则且零上游时直连"
        );
        assert_eq!(
            plan_route(&cfg, "unknown.example.org", 443),
            RoutePlan::DirectWithoutRule,
            "没有上游时直连"
        );
    }
}
