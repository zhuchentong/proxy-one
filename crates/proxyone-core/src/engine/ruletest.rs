//! 单条转发规则的连通性测试：GUI 触发，结果写日志与规则卡片。
//!
//! 探测语义与真实路由一致但不进入转发、不记流量：
//! - `direct`：系统 DNS 解析 + 直连 TCP；
//! - `proxy`：指定上游只测该上游；未指定按优先级链取第一个非 DOWN 上游；
//!   零上游退化为直连；
//! - `cf`：池 / 手写候选 `pick` 出优选 IP 后纯 TCP 拨号；无候选时提示补池。
//!
//! 通配主机剥掉前导 `*.` 后取具体域名；仍含通配则视为不可测。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::config::{RouteAction, RouteRule};

use super::state::{EngineCtx, LogLevel};
use super::upstream;

/// 规则未指定端口时的探测端口：按 HTTPS 语义取 443。
const DEFAULT_PROBE_PORT: u16 = 443;

/// 测试请求循环：随引擎启停（与 health / cf 任务同生命周期）。
pub async fn run(
    ctx: Arc<EngineCtx>,
    mut rx: mpsc::UnboundedReceiver<usize>,
    mut stop_rx: watch::Receiver<bool>,
) {
    loop {
        let idx = tokio::select! {
            _ = stop_rx.changed() => return,
            r = rx.recv() => match r {
                Some(i) => i,
                None => return,
            },
        };
        // 克隆规则再探测：规则表随时可能被热更新，索引漂移时按取到的规则报告
        let (rules, _) = ctx.rules.snapshot();
        let Some(rule) = rules.get(idx).cloned() else {
            continue;
        };
        let outcome = probe(&ctx, &rule).await;
        let desc = match &outcome {
            Ok(s) => format!("✅ {s}"),
            Err(e) => format!("❌ {e}"),
        };
        ctx.log(
            if outcome.is_ok() {
                LogLevel::Ok
            } else {
                LogLevel::Error
            },
            format!("规则#{}（{}）测试 {desc}", idx + 1, rule.host),
        );
        ctx.state.record_rule_test(idx, desc);
    }
}

/// 对单条规则做一次探测：按其出站路径建连（TLS 由对端语义忽略，仅测连通）。
async fn probe(ctx: &Arc<EngineCtx>, rule: &RouteRule) -> Result<String, String> {
    let Some(host) = probe_host(&rule.host) else {
        return Err("通配模式无法确定具体主机，暂不支持测试".into());
    };
    let port = rule.port.unwrap_or(DEFAULT_PROBE_PORT);
    let target = format!("{host}:{port}");
    let timeout = Duration::from_secs(ctx.cfg.health.timeout_secs.clamp(1, 30));
    let started = Instant::now();
    let elapsed = || format!("{} ms", started.elapsed().as_millis());

    match rule.action {
        RouteAction::Direct => upstream::connect_timeout(&target, timeout)
            .await
            .map(|_| format!("直连 {target}（{}）", elapsed()))
            .map_err(|e| format!("直连 {target} 失败: {e}")),
        RouteAction::Proxy => {
            let idx = test_upstream_idx(ctx, &rule.upstream);
            match idx {
                Some(i) => {
                    let name = ctx.cfg.upstreams[i].name.clone();
                    upstream::dial(ctx, i, &host, port)
                        .await
                        .map(|_| format!("经上游 [{name}] {target}（{}）", elapsed()))
                        .map_err(|e| format!("经上游 [{name}] 失败: {e}"))
                }
                // 全部上游停用（或没配上游）时与引擎一致：直连
                None if !ctx.state.any_enabled() || ctx.cfg.upstreams.is_empty() => {
                    upstream::connect_timeout(&target, timeout)
                        .await
                        .map(|_| format!("无可用上游，直连 {target}（{}）", elapsed()))
                        .map_err(|e| format!("直连 {target} 失败: {e}"))
                }
                None => Err("无可用上游（全部标记 DOWN）".into()),
            }
        }
        RouteAction::Cf => match ctx.pool.pick(rule) {
            Some(ip) => upstream::connect_timeout(&format!("{ip}:{port}"), timeout)
                .await
                .map(|_| format!("优选 {ip}:{port}（{}）", elapsed()))
                .map_err(|e| format!("优选 {ip}:{port} 连接失败: {e}")),
            None => {
                ctx.pool.ensure_host(rule);
                Err("优选暂无已验证候选（已触发补池，稍后重试）".into())
            }
        },
        RouteAction::Unknown => Err("规则动作无效".into()),
    }
}

/// 测试用的上游选择：点名且启用的上游；点名了一个已停用的上游时，
/// 与引擎一致回退到优先级链（取第一个可用上游）；没点名也取链上第一个。
fn test_upstream_idx(ctx: &EngineCtx, name: &str) -> Option<usize> {
    if !name.is_empty() {
        let i = ctx.cfg.upstreams.iter().position(|u| u.name == name)?;
        if ctx.state.upstream_enabled(i) {
            return Some(i);
        }
    }
    ctx.candidates().first().copied()
}

/// 探测用主机：剥掉前导 `*.` 得到具体域名；仍含通配则不可测。
fn probe_host(pattern: &str) -> Option<String> {
    let host = pattern.strip_prefix("*.").unwrap_or(pattern);
    (!host.contains('*')).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::probe_host;

    #[test]
    fn probe_host_strips_leading_wildcard_and_rejects_patterns() {
        assert_eq!(probe_host("example.com").as_deref(), Some("example.com"));
        assert_eq!(probe_host("*.example.com").as_deref(), Some("example.com"));
        assert!(probe_host("*.example.*").is_none());
        assert!(probe_host("pre*fix.example.com").is_none());
    }
}
