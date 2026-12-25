//! CF 优选池页：池启停、默认策略、刷新状态与候选明细。
//!
//! 池数据来自引擎快照 [`Snapshot::pool`]，本页只读运行态；启停与默认策略
//! 属于配置编辑，需经页脚「保存并应用」重启引擎后生效。

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use super::App;
use super::icons;
use super::theme::{Palette, SPACE_SM, SPACE_XS, SZ_SECTION, SZ_SMALL, Tone, palette};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, badge, button_with_icon, card, latency_color, meta_row,
    page_header, page_scroll, select_input, styled_button_sm, toggle_switch,
};
use proxyone_core::config::{RouteAction, RouteRule, RouteStrategy};
use proxyone_core::engine::{HostStatus, Snapshot};
use proxyone_core::util::fmt_bytes;
use proxyone_types::engine::state::RuleRuntime;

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

/// 三类任务的时间行：`上次 … · 下次 …`；尚未执行过显示占位。
fn timing_line(label: &str, last: &Option<String>, next: Option<u64>) -> String {
    match (last, next) {
        (Some(t), Some(secs)) => format!("{label}：上次 {t} · 下次 {}", fmt_countdown(secs)),
        (Some(t), None) => format!("{label}：上次 {t}"),
        _ => format!("{label}：尚未执行"),
    }
}

/// 折叠卡片「当前节点」的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurrentNodeSource {
    /// 规则运行态记录的实际最近成功拨号 IP（在池候选内）。
    Runtime,
    /// 实际最近使用来自规则手写候选（不在池候选内）。
    Manual,
    /// 实际最近使用不在池候选内且非手写候选（候选已失效等）。
    RuntimeUnlisted,
    /// 无运行态记录，回退到池排序第一的首选候选。
    Preferred,
}

impl CurrentNodeSource {
    fn label(self) -> &'static str {
        match self {
            CurrentNodeSource::Runtime => "当前使用",
            CurrentNodeSource::Manual => "当前使用（手写候选）",
            CurrentNodeSource::RuntimeUnlisted => "当前使用（池外）",
            CurrentNodeSource::Preferred => "首选（按池排序）",
        }
    }

    fn tone(self) -> Tone {
        match self {
            CurrentNodeSource::Runtime => Tone::Success,
            CurrentNodeSource::Manual | CurrentNodeSource::RuntimeUnlisted => Tone::Warning,
            CurrentNodeSource::Preferred => Tone::Info,
        }
    }
}

/// 折叠卡片展示的当前节点摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CurrentNode {
    ip: String,
    latency_ms: Option<u64>,
    throughput_bps: Option<u64>,
    checked: Option<String>,
    source: CurrentNodeSource,
}

fn normalize_rule_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

/// host 匹配键：与池内 `HostKey::from_rule` 及规则页 `pool_host_status` 同口径。
fn host_key(host: &str, port: u16, path: &str) -> String {
    format!(
        "{}:{}:{}",
        host.trim().to_ascii_lowercase(),
        port,
        normalize_rule_path(path)
    )
}

fn rule_host_key(rule: &RouteRule) -> String {
    host_key(&rule.host, rule.port.unwrap_or(443), &rule.test_path)
}

fn host_status_key(h: &HostStatus) -> String {
    host_key(&h.host, h.port, &h.path)
}

/// 计算 host 卡片的当前节点：优先规则运行态最近成功拨号 IP，否则回退池首选。
fn resolve_current_node(
    h: &HostStatus,
    rules: &[RouteRule],
    runtimes: &[RuleRuntime],
) -> Option<CurrentNode> {
    let key = host_status_key(h);
    let matched = rules
        .iter()
        .enumerate()
        .find(|(_, r)| r.enabled && r.action == RouteAction::Cf && rule_host_key(r) == key);
    if let Some((idx, rule)) = matched
        && let Some(ip) = runtimes.get(idx).and_then(|rt| rt.last_ip.as_deref())
    {
        let candidate = h.ranked.iter().find(|c| c.ip == ip);
        let source = if candidate.is_some() {
            CurrentNodeSource::Runtime
        } else if rule.candidates.iter().any(|c| c.trim() == ip) {
            CurrentNodeSource::Manual
        } else {
            CurrentNodeSource::RuntimeUnlisted
        };
        return Some(CurrentNode {
            ip: ip.to_string(),
            latency_ms: candidate.map(|c| c.latency_ms),
            throughput_bps: candidate.and_then(|c| c.throughput_bps),
            checked: candidate.and_then(|c| c.checked.clone()),
            source,
        });
    }
    h.ranked.first().map(|c| CurrentNode {
        ip: c.ip.clone(),
        latency_ms: Some(c.latency_ms),
        throughput_bps: c.throughput_bps,
        checked: c.checked.clone(),
        source: CurrentNodeSource::Preferred,
    })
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
            self.cf_pool_status_card(ui, snap);
            ui.add_space(SPACE_SM);
            self.cf_pool_params_card(ui, snap);
            ui.add_space(SPACE_SM);
            self.cf_hosts_section(ui, snap);
        });
    }

    /// 规则页顶部的只读摘要：池状态 + 跳转管理入口。
    pub(crate) fn cf_summary(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let state = cf_rule_state(&self.cfg.routes);
        let running = self.engine.is_running();
        let pending = self.cf_pool_pending();
        let (label, tone) = match state {
            CfRuleState::NoRules if snap.pool.generic_mode && running => ("通用池", Tone::Info),
            CfRuleState::NoRules => ("未配置", Tone::Neutral),
            CfRuleState::WildcardOnly => ("规则不支持池验证", Tone::Warning),
            CfRuleState::Ready if pending => ("待保存", Tone::Warning),
            CfRuleState::Ready if !running => ("未运行", Tone::Neutral),
            CfRuleState::Ready if snap.pool.enabled => ("已启用", Tone::Success),
            CfRuleState::Ready => ("已停用", Tone::Neutral),
        };
        let show_stats = state == CfRuleState::Ready
            || (state == CfRuleState::NoRules && snap.pool.generic_mode);

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("CF 优选池").strong().size(SZ_SECTION));
            badge(ui, label, tone, self.dark);
            if show_stats {
                ui.label(
                    egui::RichText::new(format!(
                        "host {} · 存活 {}{}",
                        snap.pool.hosts.len(),
                        snap.pool.alive_candidates,
                        if state == CfRuleState::NoRules {
                            "（含通用池）"
                        } else {
                            ""
                        }
                    ))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
            }
            if pending {
                ui.label(
                    egui::RichText::new("保存后生效")
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if button_with_icon(
                    ui,
                    icons::chevron_right(),
                    "管理",
                    ButtonVariant::Secondary,
                    ButtonSize::Sm,
                    self.dark,
                )
                .clicked()
                {
                    self.page = super::Page::CfPool;
                }
            });
        });
    }

    /// 池状态卡：开关、徽章、刷新入口、摘要与引导（运行参数与候选各自独立卡片）。
    fn cf_pool_status_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let pool = &snap.pool;
        let rule_state = cf_rule_state(&self.cfg.routes);
        let best_ms = pool.hosts.iter().filter_map(|h| h.best_ms).min();
        let alive_pct = (pool.total_candidates > 0)
            .then_some(pool.alive_candidates as f64 * 100.0 / pool.total_candidates as f64);
        let progress_text = pool.progress.summary();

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
                if pool.generic_mode {
                    badge(ui, "通用池", Tone::Info, self.dark);
                }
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
                            button_with_icon(
                                ui,
                                icons::refresh(),
                                "立即刷新",
                                ButtonVariant::Secondary,
                                ButtonSize::Sm,
                                self.dark,
                            )
                        })
                        .inner
                        .clicked();
                    if clicked {
                        self.engine.refresh_pool();
                        self.notify(("已请求刷新优选池".into(), p.tone(Tone::Success).fg));
                    }
                });
            });
            if pool.busy && !progress_text.is_empty() {
                ui.label(
                    egui::RichText::new(&progress_text)
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            }
            ui.add_space(SPACE_XS);

            let mut items: Vec<(&str, String)> = vec![
                ("host", pool.hosts.len().to_string()),
                ("候选", pool.total_candidates.to_string()),
                (
                    "存活",
                    match alive_pct {
                        Some(pct) => format!("{}（{pct:.0}%）", pool.alive_candidates),
                        None => pool.alive_candidates.to_string(),
                    },
                ),
                (
                    "最快",
                    best_ms
                        .map(|ms| format!("{ms} ms"))
                        .unwrap_or_else(|| "—".into()),
                ),
            ];
            match rule_state {
                CfRuleState::NoRules if !cfg_enabled => items.push(("状态", "已停用".into())),
                CfRuleState::NoRules => {
                    items.push(("模式", "通用池（内置 cloudflare.com）".into()))
                }
                CfRuleState::WildcardOnly => items.push(("提示", "通配规则不参与池验证".into())),
                CfRuleState::Ready if !cfg_enabled => items.push(("状态", "已停用".into())),
                CfRuleState::Ready => {}
            }
            meta_row(ui, self.dark, &items);
            if let Some(err) = pool.last_error() {
                ui.label(egui::RichText::new(err).size(SZ_SMALL).color(p.danger));
            }
            if let Some(reason) =
                refresh_block_reason(self.engine.is_running(), cfg_enabled, pool.enabled)
            {
                ui.label(
                    egui::RichText::new(reason)
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                );
            }
            if !pool.failure_reasons.is_empty() {
                let detail = pool
                    .failure_reasons
                    .iter()
                    .map(|(reason, n)| format!("{reason} ×{n}"))
                    .collect::<Vec<_>>()
                    .join(" · ");
                ui.label(
                    egui::RichText::new(format!("失败原因：{detail}"))
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                );
                ui.label(
                    egui::RichText::new(
                        "请确认 cf 规则域名托管在 Cloudflare 且开启橙云代理（用于 SNI 证书校验）",
                    )
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
            }

            match rule_state {
                CfRuleState::NoRules => {
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new(
                            "未配置 cf 规则，当前为通用池：内置 cloudflare.com 验证边缘 IP；\
                             配置规则后自动为该域名验证专属候选",
                        )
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
        });
    }

    /// 运行参数卡：三类任务时间线、扫描统计与预算、默认策略。
    fn cf_pool_params_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let pool = &snap.pool;
        let mut strategy_changed = None;

        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("节点池").strong().size(SZ_SECTION));
            ui.add_space(SPACE_XS);

            // 三类任务时间分开显示：刷新/复验/健康检查互不覆盖
            for text in [
                if pool.busy {
                    timing_line("全量刷新", &pool.last_refresh, None)
                } else {
                    timing_line("全量刷新", &pool.last_refresh, pool.next_refresh_in_secs)
                },
                timing_line("复验", &pool.last_revalidate, pool.next_revalidate_in_secs),
                timing_line("健康检查", &pool.last_health, pool.next_health_in_secs),
            ] {
                ui.label(egui::RichText::new(text).size(SZ_SMALL).color(p.text_muted));
            }

            let stats = &pool.refresh;
            let mut volume = String::new();
            if stats.scanned > 0 {
                volume.push_str(&format!("扫描 {}", stats.scanned));
            }
            if stats.bytes > 0 {
                if !volume.is_empty() {
                    volume.push_str(" · ");
                }
                volume.push_str(&format!("流量 {}", fmt_bytes(stats.bytes)));
            }
            if stats.elapsed_ms > 0 {
                if !volume.is_empty() {
                    volume.push_str(" · ");
                }
                volume.push_str(&format!("耗时 {:.1}s", stats.elapsed_ms as f64 / 1000.0));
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
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
            ui.add_space(SPACE_XS);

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
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            });
            ui.label(
                egui::RichText::new("修改后需保存并重启引擎")
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
            if strategy != self.cfg.cf_pool.strategy {
                strategy_changed = Some(strategy);
            }
        });

        if let Some(strategy) = strategy_changed {
            self.cfg.cf_pool.strategy = strategy;
            self.dirty = true;
        }
    }

    /// 各 host 候选：每个 host 独立顶层卡片，默认折叠，展开后显示池候选表格。
    fn cf_hosts_section(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let pool = &snap.pool;
        if pool.hosts.is_empty() {
            ui.label(
                egui::RichText::new("暂无 host 候选数据")
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
            return;
        }
        let dark = self.dark;
        let rules = &self.persisted_cfg.routes;
        let runtimes = &snap.rules;
        for h in &pool.hosts {
            let key = host_status_key(h);
            let expanded = self.cf_expanded_hosts.contains(&key);
            let current = resolve_current_node(h, rules, runtimes);
            if host_candidate_card(ui, &p, dark, h, current.as_ref(), expanded) {
                if expanded {
                    self.cf_expanded_hosts.remove(&key);
                } else {
                    self.cf_expanded_hosts.insert(key);
                }
            }
            ui.add_space(SPACE_SM);
        }
    }
}

/// 表格单元格统一文案样式（字号走主题令牌）。
fn cell_text(ui: &mut egui::Ui, text: impl Into<String>, color: egui::Color32, size: f32) {
    ui.label(egui::RichText::new(text.into()).size(size).color(color));
}

/// 单个 host 的候选卡片：折叠只展示当前节点摘要，展开显示池候选表格。
fn host_candidate_card(
    ui: &mut egui::Ui,
    p: &Palette,
    dark: bool,
    h: &HostStatus,
    current: Option<&CurrentNode>,
    expanded: bool,
) -> bool {
    let mut toggled = false;
    let has_ranked = !h.ranked.is_empty();
    // 与外层卡同底色 + 自身边框分组；表格斑马纹用 surface_raised 形成行区分
    card(ui, p, CardVariant::Default, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            if has_ranked {
                let (icon, text) = if expanded {
                    (icons::chevron_down(), "收起")
                } else {
                    (icons::chevron_right(), "展开")
                };
                if button_with_icon(
                    ui,
                    icon,
                    text,
                    ButtonVariant::Tertiary,
                    ButtonSize::Sm,
                    dark,
                )
                .clicked()
                {
                    toggled = true;
                }
            }
            let title = egui::RichText::new(format!("{}:{}{}", h.host, h.port, h.path))
                .strong()
                .size(SZ_SMALL)
                .color(p.text);
            let title_resp = if has_ranked {
                ui.add(egui::Label::new(title).sense(egui::Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
            } else {
                ui.add(egui::Label::new(title))
            };
            if title_resp.clicked() {
                toggled = true;
            }
            if h.generic {
                badge(ui, "通用", Tone::Info, dark);
            }
            ui.label(
                egui::RichText::new(format!("存活 {}/{}", h.alive, h.candidates))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
        });

        if let Some(node) = current {
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                badge(ui, node.source.label(), node.source.tone(), dark);
                ui.label(
                    egui::RichText::new(&node.ip)
                        .monospace()
                        .size(SZ_SMALL)
                        .color(p.text),
                );
                if let Some(ms) = node.latency_ms {
                    ui.label(
                        egui::RichText::new(format!("{ms} ms"))
                            .size(SZ_SMALL)
                            .color(latency_color(ms, dark)),
                    );
                }
                if let Some(bps) = node.throughput_bps {
                    ui.label(
                        egui::RichText::new(format!("{}/s", fmt_bytes(bps)))
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                }
                if let Some(checked) = &node.checked {
                    ui.label(
                        egui::RichText::new(format!("验证 {checked}"))
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                }
            });
        }

        if !has_ranked {
            ui.add_space(SPACE_XS);
            ui.label(
                egui::RichText::new("暂无存活候选，可点击「立即刷新」重试")
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
            return;
        }
        if !expanded {
            return;
        }

        ui.add_space(SPACE_XS);
        ui.label(
            egui::RichText::new(format!("池候选 · {}", h.ranked.len()))
                .size(SZ_SMALL)
                .color(p.text_muted),
        );
        ui.add_space(SPACE_XS);
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + SPACE_XS * 2.0;
        // 窄窗（480 最小宽度）收窄固定列，保证 IP 列不被截断
        let table_w = ui.available_width();
        let (rank_w, delay_w, tput_w, checked_w) = if table_w >= 420.0 {
            (30.0, 68.0, 88.0, 96.0)
        } else {
            (26.0, 58.0, 72.0, 84.0)
        };
        TableBuilder::new(ui)
            .id_salt(format!("cf-host-{}-{}{}", h.host, h.port, h.path))
            .striped(true)
            .vscroll(false)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(rank_w))
            .column(Column::remainder())
            .column(Column::exact(delay_w))
            .column(Column::exact(tput_w))
            .column(Column::exact(checked_w))
            .header(row_h, |mut header| {
                header.col(|ui| {
                    cell_text(ui, "#", p.text_muted, SZ_SMALL);
                });
                header.col(|ui| {
                    cell_text(ui, "IP", p.text_muted, SZ_SMALL);
                });
                for name in ["延迟", "吞吐", "验证"] {
                    header.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            cell_text(ui, name, p.text_muted, SZ_SMALL)
                        });
                    });
                }
            })
            .body(|mut body| {
                for (rank, c) in h.ranked.iter().enumerate() {
                    let selected = current.is_some_and(|n| n.ip == c.ip);
                    body.row(row_h, |mut row| {
                        row.set_selected(selected);
                        row.col(|ui| {
                            cell_text(ui, format!("#{}", rank + 1), p.text_muted, SZ_SMALL);
                        });
                        row.col(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(&c.ip)
                                        .monospace()
                                        .size(SZ_SMALL)
                                        .color(p.text),
                                );
                                if let Some(node) = current.filter(|n| n.ip == c.ip) {
                                    let tag = if node.source == CurrentNodeSource::Preferred {
                                        "首选"
                                    } else {
                                        "当前"
                                    };
                                    badge(ui, tag, node.source.tone(), dark);
                                }
                            });
                        });
                        row.col(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(format!("{} ms", c.latency_ms))
                                            .size(SZ_SMALL)
                                            .color(latency_color(c.latency_ms, dark)),
                                    );
                                },
                            );
                        });
                        row.col(|ui| {
                            let text = c
                                .throughput_bps
                                .map(|bps| format!("{}/s", fmt_bytes(bps)))
                                .unwrap_or_else(|| "—".into());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(text)
                                            .size(SZ_SMALL)
                                            .color(p.text_muted),
                                    );
                                },
                            );
                        });
                        row.col(|ui| {
                            ui.label(
                                egui::RichText::new(c.checked.as_deref().unwrap_or("—"))
                                    .size(SZ_SMALL)
                                    .color(p.text_muted),
                            );
                        });
                    });
                }
            });
    });
    toggled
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
    use super::{
        CfRuleState, CurrentNodeSource, cf_rule_state, fmt_countdown, host_status_key,
        refresh_block_reason, resolve_current_node, rule_host_key, timing_line,
    };
    use proxyone_core::config::{RouteAction, RouteRule};
    use proxyone_types::engine::cf::{CandidateView, HostStatus};
    use proxyone_types::engine::state::RuleRuntime;

    fn cf_rule(host: &str, enabled: bool) -> RouteRule {
        RouteRule {
            host: host.to_string(),
            action: RouteAction::Cf,
            enabled,
            ..Default::default()
        }
    }

    fn cand(ip: &str, latency_ms: u64, throughput_bps: Option<u64>) -> CandidateView {
        CandidateView {
            ip: ip.to_string(),
            latency_ms,
            throughput_bps,
            checked: Some("12-24 09:00".into()),
        }
    }

    fn host_status(host: &str, port: u16, path: &str, ranked: Vec<CandidateView>) -> HostStatus {
        HostStatus {
            host: host.to_string(),
            port,
            path: path.to_string(),
            candidates: ranked.len(),
            alive: ranked.len(),
            best_ms: ranked.iter().map(|c| c.latency_ms).min(),
            generic: false,
            ranked,
        }
    }

    fn runtime(last_ip: Option<&str>) -> RuleRuntime {
        RuleRuntime {
            last_ip: last_ip.map(str::to_string),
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
    fn timing_line_covers_pending_states() {
        assert_eq!(timing_line("复验", &None, None), "复验：尚未执行");
        assert_eq!(
            timing_line("复验", &Some("12-15 09:26".into()), None),
            "复验：上次 12-15 09:26"
        );
        assert_eq!(
            timing_line("复验", &Some("12-15 09:26".into()), Some(120)),
            "复验：上次 12-15 09:26 · 下次 2 分 0 秒"
        );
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

    #[test]
    fn host_key_matches_rule_normalization() {
        let rule = RouteRule {
            host: " API.Example.COM ".into(),
            port: Some(8443),
            action: RouteAction::Cf,
            test_path: "health".into(),
            ..Default::default()
        };
        assert_eq!(rule_host_key(&rule), "api.example.com:8443:/health");
        let h = HostStatus {
            host: "api.example.com".into(),
            port: 8443,
            path: "/health".into(),
            ..Default::default()
        };
        assert_eq!(host_status_key(&h), "api.example.com:8443:/health");

        let default_port = RouteRule {
            host: "api.example.com".into(),
            action: RouteAction::Cf,
            test_path: String::new(),
            ..Default::default()
        };
        assert_eq!(rule_host_key(&default_port), "api.example.com:443:/");
    }

    #[test]
    fn current_node_prefers_runtime_last_ip_and_maps_metrics() {
        let h = host_status(
            "api.example.com",
            443,
            "/",
            vec![
                cand("104.16.0.1", 42, Some(12_000_000)),
                cand("104.16.0.2", 80, None),
            ],
        );
        let rules = [cf_rule("api.example.com", true)];
        let runtimes = [runtime(Some("104.16.0.2"))];
        let node = resolve_current_node(&h, &rules, &runtimes).unwrap();
        assert_eq!(node.source, CurrentNodeSource::Runtime);
        assert_eq!(node.ip, "104.16.0.2");
        assert_eq!(node.latency_ms, Some(80));
        assert_eq!(node.throughput_bps, None);
        assert_eq!(node.checked.as_deref(), Some("12-24 09:00"));
    }

    #[test]
    fn current_node_falls_back_to_preferred_without_runtime_record() {
        let h = host_status(
            "api.example.com",
            443,
            "/",
            vec![
                cand("104.16.0.1", 42, Some(12_000_000)),
                cand("104.16.0.2", 80, None),
            ],
        );
        let node = resolve_current_node(&h, &[], &[]).unwrap();
        assert_eq!(node.source, CurrentNodeSource::Preferred);
        assert_eq!(node.ip, "104.16.0.1");
        assert_eq!(node.latency_ms, Some(42));

        let rules = [cf_rule("api.example.com", true)];
        let node = resolve_current_node(&h, &rules, &[]).unwrap();
        assert_eq!(node.source, CurrentNodeSource::Preferred);
        assert_eq!(node.ip, "104.16.0.1");
    }

    #[test]
    fn current_node_marks_manual_and_unlisted_runtime_ip() {
        let h = host_status(
            "api.example.com",
            443,
            "/",
            vec![cand("104.16.0.1", 42, Some(12_000_000))],
        );
        let mut manual_rule = cf_rule("api.example.com", true);
        manual_rule.candidates = vec!["1.2.3.4".into()];
        let runtimes = [runtime(Some("1.2.3.4"))];
        let node = resolve_current_node(&h, &[manual_rule.clone()], &runtimes).unwrap();
        assert_eq!(node.source, CurrentNodeSource::Manual);
        assert_eq!(node.ip, "1.2.3.4");
        assert_eq!(node.latency_ms, None);
        assert_eq!(node.throughput_bps, None);

        let runtimes = [runtime(Some("5.6.7.8"))];
        let node = resolve_current_node(&h, &[manual_rule], &runtimes).unwrap();
        assert_eq!(node.source, CurrentNodeSource::RuntimeUnlisted);
        assert_eq!(node.ip, "5.6.7.8");
        assert_eq!(node.latency_ms, None);
    }

    #[test]
    fn current_node_ignores_disabled_non_cf_rules_and_uses_first_match() {
        let h = host_status(
            "api.example.com",
            443,
            "/",
            vec![
                cand("104.16.0.1", 42, Some(12_000_000)),
                cand("104.16.0.2", 80, Some(8_000_000)),
            ],
        );
        let mut disabled = cf_rule("api.example.com", false);
        disabled.candidates = vec!["9.9.9.9".into()];
        let proxy = RouteRule {
            host: "api.example.com".into(),
            action: RouteAction::Proxy,
            ..Default::default()
        };
        let rules = [disabled, proxy, cf_rule("api.example.com", true)];
        let runtimes = [
            runtime(Some("9.9.9.9")),
            runtime(None),
            runtime(Some("104.16.0.2")),
        ];
        let node = resolve_current_node(&h, &rules, &runtimes).unwrap();
        assert_eq!(node.source, CurrentNodeSource::Runtime);
        assert_eq!(node.ip, "104.16.0.2");

        let duplicated = [
            cf_rule("api.example.com", true),
            cf_rule("api.example.com", true),
        ];
        let runtimes = [runtime(Some("104.16.0.1")), runtime(Some("104.16.0.2"))];
        let node = resolve_current_node(&h, &duplicated, &runtimes).unwrap();
        assert_eq!(node.ip, "104.16.0.1");
    }
}
