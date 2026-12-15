//! CF 优选池页：池启停、默认策略、刷新状态与候选明细。
//!
//! 池数据来自引擎快照 [`Snapshot::pool`]，本页只读运行态；启停与默认策略
//! 属于配置编辑，需经页脚「保存并应用」重启引擎后生效。

use eframe::egui;

use super::App;
use super::theme::{SPACE_SM, SPACE_XS, SZ_CAPTION, SZ_SECTION, SZ_SMALL, Tone, palette};
use super::widgets::{
    ButtonVariant, CardVariant, badge, card, page_header, page_scroll, select_input,
    styled_button_sm, toggle_switch,
};
use crate::config::{RouteAction, RouteRule, RouteStrategy};
use crate::engine::Snapshot;
use crate::util::fmt_bytes;

/// CF 规则形态：无规则 / 只有通配规则 / 存在可验证规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CfRuleState {
    NoRules,
    WildcardOnly,
    Ready,
}

/// 统计启用中的 CF 规则，并区分「只有通配主机」的无效池配置。
fn cf_rule_state(rules: &[RouteRule]) -> CfRuleState {
    let mut any = false;
    let mut verifiable = false;
    for rule in rules
        .iter()
        .filter(|r| r.enabled && r.action == RouteAction::Cf)
    {
        any = true;
        if !rule.host.contains('*') {
            verifiable = true;
        }
    }
    if !any {
        CfRuleState::NoRules
    } else if !verifiable {
        CfRuleState::WildcardOnly
    } else {
        CfRuleState::Ready
    }
}

/// 刷新按钮不可用原因；`None` 表示当前可以刷新。
fn refresh_block_reason(
    engine_running: bool,
    cfg_enabled: bool,
    runtime_enabled: bool,
) -> Option<&'static str> {
    if !engine_running {
        Some("引擎未运行，无法刷新优选池")
    } else if !cfg_enabled {
        Some("池已停用")
    } else if cfg_enabled != runtime_enabled {
        Some("配置已修改，请保存并重启引擎后再刷新")
    } else {
        None
    }
}

impl App {
    /// CF 优选池独立页。
    pub(crate) fn cf_pool_view(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        page_header(
            ui,
            self.dark,
            "CF 优选",
            Some("自动发现并验证 Cloudflare 边缘 IP"),
            |_| {},
        );
        ui.add_space(SPACE_SM);
        self.error_banner(ui);
        page_scroll(ui, "cf-pool", true, 160.0, |ui| {
            self.cf_pool_card(ui, snap);
        });
    }

    /// 规则页顶部的只读摘要：池状态 + 跳转管理入口。
    pub(crate) fn cf_summary(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let state = cf_rule_state(&self.cfg.routes);
        let running = self.engine.is_running();
        let pending = self.cf_pool_pending();
        let (label, tone) = match state {
            CfRuleState::NoRules => ("未配置", Tone::Neutral),
            CfRuleState::WildcardOnly => ("规则不支持池验证", Tone::Warning),
            CfRuleState::Ready if pending => ("待保存", Tone::Warning),
            CfRuleState::Ready if !running => ("未运行", Tone::Neutral),
            CfRuleState::Ready if snap.pool.enabled => ("已启用", Tone::Success),
            CfRuleState::Ready => ("已停用", Tone::Neutral),
        };

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("CF 优选池").strong().size(SZ_SECTION));
            badge(ui, label, tone, self.dark);
            if state == CfRuleState::Ready {
                ui.label(
                    egui::RichText::new(format!(
                        "host {} · 存活 {}",
                        snap.pool.hosts.len(),
                        snap.pool.alive_candidates
                    ))
                    .size(SZ_CAPTION)
                    .color(p.text_muted),
                );
            }
            if pending {
                ui.label(
                    egui::RichText::new("保存后生效")
                        .size(SZ_CAPTION)
                        .color(p.tone(Tone::Warning).fg),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if styled_button_sm(ui, "管理 →", ButtonVariant::Tertiary, self.dark).clicked()
                {
                    self.page = super::Page::CfPool;
                }
            });
        });
    }

    /// 池状态卡：配置与运行态分离展示，节点池统计默认展开。
    fn cf_pool_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let pool = &snap.pool;
        let rule_state = cf_rule_state(&self.cfg.routes);
        let best_ms = pool.hosts.iter().filter_map(|h| h.best_ms).min();
        let alive_pct = (pool.total_candidates > 0)
            .then(|| pool.alive_candidates as f64 * 100.0 / pool.total_candidates as f64);
        let mut strategy_changed = None;

        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            let mut cfg_enabled = self.cfg.cf_pool.enabled;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("CF 优选池").strong().size(SZ_SECTION));
                let mut on = cfg_enabled;
                if toggle_switch(ui, &mut on, self.dark).changed() {
                    cfg_enabled = on;
                    self.cfg.cf_pool.enabled = on;
                    self.dirty = true;
                }
                let running = self.engine.is_running();
                let pending = self.cf_pool_pending();
                let (state, tone) = if pending {
                    ("待保存", Tone::Warning)
                } else if !running {
                    ("未运行", Tone::Neutral)
                } else if cfg_enabled {
                    ("运行中", Tone::Success)
                } else {
                    ("已停用", Tone::Neutral)
                };
                badge(ui, state, tone, self.dark);
                if pool.busy {
                    ui.add(egui::Spinner::new().color(p.text));
                    let stage = if pool.stage.is_empty() {
                        "刷新中"
                    } else {
                        pool.stage.as_str()
                    };
                    ui.label(
                        egui::RichText::new(stage)
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                }
                let block =
                    refresh_block_reason(self.engine.is_running(), cfg_enabled, pool.enabled);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let clicked = ui
                        .add_enabled_ui(block.is_none(), |ui| {
                            styled_button_sm(ui, "立即刷新", ButtonVariant::Tertiary, self.dark)
                        })
                        .inner
                        .clicked();
                    if clicked {
                        self.engine.refresh_pool();
                        self.notify(("已请求刷新优选池".into(), p.tone(Tone::Success).fg));
                    }
                });
            });
            ui.add_space(SPACE_XS);

            let mut line = format!(
                "host {} · 候选 {} · 存活 {}",
                pool.hosts.len(),
                pool.total_candidates,
                pool.alive_candidates
            );
            if let Some(pct) = alive_pct {
                line.push_str(&format!("（{pct:.0}%）"));
            }
            if let Some(ms) = best_ms {
                line.push_str(&format!(" · 最快 {ms} ms"));
            } else {
                line.push_str(" · 最快 —");
            }
            match rule_state {
                CfRuleState::NoRules => line.push_str(" · 尚未配置 CF 规则"),
                CfRuleState::WildcardOnly => line.push_str(" · 通配规则不参与池验证"),
                CfRuleState::Ready if !cfg_enabled => line.push_str(" · 已停用"),
                CfRuleState::Ready => {}
            }
            ui.label(egui::RichText::new(line).size(SZ_SMALL).color(p.text_muted));
            if let Some(err) = &pool.last_error {
                ui.label(egui::RichText::new(err).size(SZ_CAPTION).color(p.danger));
            }
            if let Some(reason) =
                refresh_block_reason(self.engine.is_running(), cfg_enabled, pool.enabled)
            {
                ui.label(
                    egui::RichText::new(reason)
                        .size(SZ_CAPTION)
                        .color(p.tone(Tone::Warning).fg),
                );
            }

            match rule_state {
                CfRuleState::NoRules => {
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new("尚未配置 CF 优选规则")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    if styled_button_sm(ui, "前往转发规则", ButtonVariant::Tertiary, self.dark)
                        .clicked()
                    {
                        self.page = super::Page::Rules;
                    }
                }
                CfRuleState::WildcardOnly => {
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new("通配主机不支持 CF 池验证，请使用具体域名")
                            .size(SZ_SMALL)
                            .color(p.tone(Tone::Warning).fg),
                    );
                    if styled_button_sm(ui, "前往转发规则", ButtonVariant::Tertiary, self.dark)
                        .clicked()
                    {
                        self.page = super::Page::Rules;
                    }
                }
                CfRuleState::Ready if pool.hosts.is_empty() => {
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new("暂无已验证候选，可点击「立即刷新」")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                }
                CfRuleState::Ready => {}
            }

            egui::CollapsingHeader::new(
                egui::RichText::new("节点池")
                    .strong()
                    .size(SZ_SMALL)
                    .color(p.text),
            )
            .id_salt("cf-pool-details")
            .default_open(true)
            .show(ui, |ui| {
                let mut timing = String::new();
                if let Some(t) = &pool.last_refresh {
                    timing.push_str(&format!("上次刷新 {t}"));
                }
                if pool.last_elapsed_ms > 0 {
                    if !timing.is_empty() {
                        timing.push_str(" · ");
                    }
                    timing.push_str(&format!(
                        "耗时 {:.1}s",
                        pool.last_elapsed_ms as f64 / 1000.0
                    ));
                }
                if !timing.is_empty() {
                    timing.push_str(" · ");
                }
                if pool.busy {
                    timing.push_str("下次刷新：刷新中");
                } else if let Some(secs) = pool.next_refresh_in_secs {
                    timing.push_str(&format!("下次刷新 {}", fmt_countdown(secs)));
                } else {
                    timing.push_str("下次刷新待触发");
                }
                if !timing.is_empty() {
                    ui.label(
                        egui::RichText::new(timing)
                            .size(SZ_CAPTION)
                            .color(p.text_muted),
                    );
                }

                let mut volume = String::new();
                if pool.last_scanned > 0 {
                    volume.push_str(&format!("扫描 {}", pool.last_scanned));
                }
                if pool.last_bytes > 0 {
                    if !volume.is_empty() {
                        volume.push_str(" · ");
                    }
                    volume.push_str(&format!("上次流量 {}", fmt_bytes(pool.last_bytes)));
                }
                if !volume.is_empty() {
                    volume.push_str(" · ");
                }
                volume.push_str(&format!(
                    "本轮预算 {} / {}",
                    fmt_bytes(pool.budget_used),
                    fmt_bytes(pool.budget_limit)
                ));
                ui.label(
                    egui::RichText::new(volume)
                        .size(SZ_CAPTION)
                        .color(p.text_muted),
                );

                let mut strategy = self.cfg.cf_pool.strategy;
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("默认策略")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    select_input(ui, "pool-default-strategy", strategy.label(), 96.0, |ui| {
                        for s in [RouteStrategy::Latency, RouteStrategy::Throughput] {
                            ui.selectable_value(&mut strategy, s, s.label());
                        }
                    });
                    ui.label(
                        egui::RichText::new("规则未单独指定时生效")
                            .size(SZ_CAPTION)
                            .color(p.text_muted),
                    );
                });
                ui.label(
                    egui::RichText::new("修改后需保存并重启引擎")
                        .size(SZ_CAPTION)
                        .color(p.text_muted),
                );
                if strategy != self.cfg.cf_pool.strategy {
                    strategy_changed = Some(strategy);
                }

                if !pool.hosts.is_empty() {
                    egui::CollapsingHeader::new(
                        egui::RichText::new("各 host 候选")
                            .size(SZ_SMALL)
                            .color(p.text),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        for h in &pool.hosts {
                            let best = h
                                .best_ms
                                .map(|ms| format!("{ms} ms"))
                                .unwrap_or_else(|| "—".into());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("{}:{}{}", h.host, h.port, h.path))
                                        .size(SZ_SMALL)
                                        .color(p.text),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "存活 {}/{} · 最快 {best}",
                                        h.alive, h.candidates
                                    ))
                                    .size(SZ_CAPTION)
                                    .color(p.text_muted),
                                );
                            });
                            if !h.top.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    for (rank, c) in h.top.iter().enumerate() {
                                        let mut txt =
                                            format!("#{} {} {} ms", rank + 1, c.ip, c.latency_ms);
                                        if let Some(bps) = c.throughput_bps {
                                            txt.push_str(&format!(
                                                " · {}/s",
                                                crate::util::fmt_bytes(bps)
                                            ));
                                        }
                                        ui.label(
                                            egui::RichText::new(txt)
                                                .size(SZ_CAPTION)
                                                .color(p.text_muted),
                                        );
                                    }
                                });
                            }
                        }
                    });
                } else {
                    ui.label(
                        egui::RichText::new("暂无 host 候选数据")
                            .size(SZ_CAPTION)
                            .color(p.text_muted),
                    );
                }
            });
        });

        if let Some(strategy) = strategy_changed {
            self.cfg.cf_pool.strategy = strategy;
            self.dirty = true;
        }
    }
}

/// 刷新倒计时人类可读格式。
fn fmt_countdown(secs: u64) -> String {
    if secs >= 86400 {
        format!("{} 天 {} 小时", secs / 86400, (secs % 86400) / 3600)
    } else if secs >= 3600 {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{secs} 秒")
    }
}

#[cfg(test)]
mod tests {
    use super::{CfRuleState, cf_rule_state, fmt_countdown, refresh_block_reason};
    use crate::config::{RouteAction, RouteRule};

    fn cf_rule(host: &str, enabled: bool) -> RouteRule {
        RouteRule {
            host: host.to_string(),
            action: RouteAction::Cf,
            enabled,
            ..Default::default()
        }
    }

    #[test]
    fn countdown_formats_days_hours_minutes() {
        assert_eq!(fmt_countdown(59), "59 秒");
        assert_eq!(fmt_countdown(125), "2 分 5 秒");
        assert_eq!(fmt_countdown(3700), "1 小时 1 分");
        assert_eq!(fmt_countdown(90061), "1 天 1 小时");
    }

    #[test]
    fn cf_rule_state_requires_enabled_and_specific_host() {
        assert_eq!(cf_rule_state(&[]), CfRuleState::NoRules);
        assert_eq!(
            cf_rule_state(&[cf_rule("api.example.com", false)]),
            CfRuleState::NoRules
        );
        assert_eq!(
            cf_rule_state(&[
                cf_rule("*.example.com", true),
                cf_rule("api.example.com", false)
            ]),
            CfRuleState::WildcardOnly
        );
        assert_eq!(
            cf_rule_state(&[cf_rule("api.example.com", true)]),
            CfRuleState::Ready
        );
    }

    #[test]
    fn refresh_block_reason_prefers_engine_and_pending_state() {
        assert_eq!(
            refresh_block_reason(false, true, true),
            Some("引擎未运行，无法刷新优选池")
        );
        assert_eq!(refresh_block_reason(true, false, false), Some("池已停用"));
        assert_eq!(
            refresh_block_reason(true, true, false),
            Some("配置已修改，请保存并重启引擎后再刷新")
        );
        assert_eq!(refresh_block_reason(true, true, true), None);
    }
}
