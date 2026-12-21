//! 转发规则页：三态规则（代理 / 直连 / CF 优选）编辑。
//!
//! 规则按配置顺序 first-match，优先于「旧版排除名单」与上游链；
//! CF 优选池的管理入口收敛到独立的 CF 优选页，本页只保留只读摘要。
//! 保存统一走页脚 [`super::cards::App::footer`] → `save_and_apply` 重启引擎。

use eframe::egui;

use super::App;
use super::theme::{
    SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, SZ_CAPTION, SZ_SECTION, SZ_SMALL, Tone, palette,
};
use super::widgets::{
    ButtonVariant, CardVariant, badge, card, empty_state, icon_button, page_header, page_scroll,
    section_header, select_input, styled_button_sm, text_input, toggle_switch,
};
use proxyone_core::config::{self, RouteAction, RouteRule, RouteStrategy};
use proxyone_core::engine::Snapshot;

impl App {
    /// 转发规则页：池状态 + 规则列表 + 新增草稿。
    pub(crate) fn rules_view(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.page = super::Page::Main;
        }
        page_header(ui, self.dark, "转发规则", None, |_| {});
        ui.add_space(SPACE_SM);
        self.error_banner(ui);

        page_scroll(ui, "rules", true, 160.0, |ui| {
            self.cf_summary(ui, snap);
            ui.add_space(SPACE_MD);
            let title = format!("规则 · {}", self.cfg.routes.len());
            section_header(
                ui,
                self.dark,
                &title,
                Some("自上而下 first-match，命中即停；新规则默认置顶"),
                |ui| {
                    if styled_button_sm(ui, "＋ 添加规则", ButtonVariant::Tertiary, self.dark)
                        .clicked()
                    {
                        self.show_add_rule = !self.show_add_rule;
                        if self.show_add_rule {
                            self.new_rule = RuleEdit::blank();
                        }
                    }
                },
            );
            ui.add_space(SPACE_XS);
            if self.cfg.routes.is_empty() && !self.show_add_rule {
                empty_state(
                    ui,
                    self.dark,
                    "暂无转发规则",
                    Some("添加规则后按从上到下 first-match 匹配；未命中时走排除名单与上游链。"),
                    |ui| {
                        if styled_button_sm(ui, "添加第一条规则", ButtonVariant::Primary, self.dark)
                            .clicked()
                        {
                            self.show_add_rule = true;
                            self.new_rule = RuleEdit::blank();
                        }
                    },
                );
                ui.add_space(SPACE_SM);
            }
            for i in 0..self.cfg.routes.len() {
                self.rule_card(ui, snap, i);
                ui.add_space(SPACE_SM);
            }
            if self.show_add_rule {
                self.add_rule_card(ui);
                ui.add_space(SPACE_SM);
            }
        });
    }

    /// 单条规则：展示态带状态回显与行操作；编辑态展开草稿表单。
    fn rule_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot, i: usize) {
        let p = palette(self.dark);
        let Some(rule) = self.cfg.routes.get(i).cloned() else {
            return;
        };
        let editing = self.rule_edit.as_ref().is_some_and(|e| e.idx == Some(i));
        let pending = self.rule_pending(i);
        let mut begin = false;
        let mut confirm = false;
        let mut cancel = false;
        let mut move_up = false;
        let mut move_down = false;
        let mut delete = false;
        let mut toggled = false;
        let mut test = false;

        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            if editing {
                let upstreams: Vec<String> =
                    self.cfg.upstreams.iter().map(|u| u.name.clone()).collect();
                let Some(edit) = self.rule_edit.as_mut() else {
                    return;
                };
                ui.horizontal(|ui| {
                    badge(ui, &format!("#{}", i + 1), Tone::Accent, self.dark);
                    ui.label(egui::RichText::new("编辑规则").strong().size(SZ_SECTION));
                });
                ui.add_space(SPACE_XS);
                match rule_form(ui, self.dark, edit, &upstreams) {
                    FormResult::Confirm => confirm = true,
                    FormResult::Cancel => cancel = true,
                    FormResult::Idle => {}
                }
                return;
            }

            ui.horizontal(|ui| {
                badge(ui, &format!("#{}", i + 1), Tone::Neutral, self.dark);
                badge(
                    ui,
                    rule.action.label(),
                    action_color(rule.action),
                    self.dark,
                );
                let mut host = rule.host.clone();
                if let Some(port) = rule.port {
                    host.push_str(&format!(":{port}"));
                }
                let mut shown = host.clone();
                if !rule.enabled {
                    shown.push_str("（已停用）");
                }
                let color = if rule.enabled { p.text } else { p.text_muted };
                let text = egui::RichText::new(shown)
                    .strong()
                    .size(SZ_SECTION)
                    .color(color);
                ui.add(egui::Label::new(text).truncate())
                    .on_hover_text(&host);
                if pending {
                    badge(ui, "待保存", Tone::Warning, self.dark);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, "×", "删除（保存后生效）", Tone::Danger, self.dark).clicked()
                    {
                        delete = true;
                    }
                    if icon_button(ui, "↓", "下移", Tone::Neutral, self.dark).clicked() {
                        move_down = true;
                    }
                    if icon_button(ui, "↑", "上移", Tone::Neutral, self.dark).clicked() {
                        move_up = true;
                    }
                    if icon_button(ui, "改", "编辑规则", Tone::Neutral, self.dark).clicked() {
                        begin = true;
                    }
                    // 单条测试仅在引擎运行时可用：按该规则的实际出站路径建连
                    let (can_test, dark) = (self.engine.is_running(), self.dark);
                    ui.add_enabled_ui(can_test, |ui| {
                        if icon_button(
                            ui,
                            "测",
                            "测试连通性：按规则出站路径建连，结果写日志并回显本卡片",
                            Tone::Neutral,
                            dark,
                        )
                        .clicked()
                        {
                            test = true;
                        }
                    });
                    let mut on = rule.enabled;
                    if toggle_switch(ui, &mut on, self.dark).changed() {
                        toggled = true;
                    }
                });
            });

            ui.add_space(SPACE_XXS);
            let mut detail = rule_detail(&rule, self.cfg.cf_pool.strategy);
            if rule.action == RouteAction::Cf
                && let Some(h) = pool_host_status(snap, &rule)
            {
                detail.push_str(&format!(
                    " · 存活 {}/{} · 最快 {}",
                    h.alive,
                    h.candidates,
                    h.best_ms
                        .map(|ms| format!("{ms} ms"))
                        .unwrap_or_else(|| "—".into())
                ));
            }
            if !pending && let Some(rt) = snap.rules.get(i) {
                if rt.hits > 0 {
                    detail.push_str(&format!(" · 命中 {}", rt.hits));
                }
                if let Some(ip) = &rt.last_ip {
                    detail.push_str(&format!(" · 最近 IP {ip}"));
                }
                if let Some(used) = &rt.last_used {
                    detail.push_str(&format!(" · 最近 {used}"));
                }
                if let Some(t) = &rt.last_test {
                    detail.push_str(&format!(" · 测试 {t}"));
                }
            }
            ui.label(
                egui::RichText::new(detail.clone())
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            )
            .on_hover_text(detail);
        });

        if begin {
            self.rule_edit = Some(RuleEdit::from_rule(i, &rule));
        }
        if confirm {
            self.confirm_rule_edit();
        }
        if cancel {
            self.rule_edit = None;
        }
        if move_up {
            self.move_rule(i, true);
        }
        if move_down {
            self.move_rule(i, false);
        }
        if delete {
            self.delete_rule(i);
        }
        if toggled {
            self.toggle_rule(i);
        }
        if test {
            self.engine.test_rule(i);
        }
    }

    /// 新增规则草稿卡。
    fn add_rule_card(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        let upstreams: Vec<String> = self.cfg.upstreams.iter().map(|u| u.name.clone()).collect();
        let mut submit = false;
        let mut cancel = false;
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("添加规则").strong().size(SZ_SECTION));
            ui.add_space(SPACE_XS);
            match rule_form(ui, self.dark, &mut self.new_rule, &upstreams) {
                FormResult::Confirm => submit = true,
                FormResult::Cancel => cancel = true,
                FormResult::Idle => {}
            }
        });
        if submit {
            self.submit_new_rule();
        }
        if cancel {
            self.show_add_rule = false;
            self.new_rule = RuleEdit::blank();
        }
    }

    fn submit_new_rule(&mut self) {
        match self.new_rule.to_rule(&self.cfg) {
            Ok(rule) => {
                self.cfg.routes.insert(0, rule);
                self.rule_edit = None;
                self.dirty = true;
                self.show_add_rule = false;
                self.new_rule = RuleEdit::blank();
            }
            Err(msg) => self.new_rule.error = Some(msg),
        }
    }

    fn confirm_rule_edit(&mut self) {
        let Some(edit) = self.rule_edit.take() else {
            return;
        };
        match edit.to_rule(&self.cfg) {
            Ok(rule) => {
                if let Some(i) = edit.idx.filter(|i| *i < self.cfg.routes.len()) {
                    self.cfg.routes[i] = rule;
                } else {
                    self.cfg.routes.insert(0, rule);
                }
                self.dirty = true;
            }
            Err(msg) => {
                let mut again = edit;
                again.error = Some(msg);
                self.rule_edit = Some(again);
            }
        }
    }

    /// 移动规则：顺序语义敏感，移动即关闭草稿避免索引漂移。
    fn move_rule(&mut self, i: usize, up: bool) {
        self.rule_edit = None;
        let len = self.cfg.routes.len();
        if up && i > 0 {
            self.cfg.routes.swap(i, i - 1);
            self.dirty = true;
        } else if !up && i + 1 < len {
            self.cfg.routes.swap(i, i + 1);
            self.dirty = true;
        }
    }

    fn delete_rule(&mut self, i: usize) {
        self.rule_edit = None;
        if i < self.cfg.routes.len() {
            self.confirm_action = Some(super::ConfirmAction::DeleteRule(i));
        }
    }

    fn toggle_rule(&mut self, i: usize) {
        if let Some(rule) = self.cfg.routes.get_mut(i) {
            rule.enabled = !rule.enabled;
            self.dirty = true;
        }
    }
}

/// 编辑草稿：`idx=None` 为新增；确认时统一走 [`RuleEdit::to_rule`] 校验。
pub(crate) struct RuleEdit {
    pub(crate) idx: Option<usize>,
    pub(crate) host: String,
    pub(crate) port: String,
    pub(crate) action: RouteAction,
    /// `None` 表示继承 `[cf_pool] strategy`。
    pub(crate) strategy: Option<RouteStrategy>,
    pub(crate) candidates: String,
    pub(crate) test_path: String,
    pub(crate) upstream: String,
    pub(crate) enabled: bool,
    pub(crate) error: Option<String>,
}

impl RuleEdit {
    pub(crate) fn blank() -> Self {
        RuleEdit {
            idx: None,
            host: String::new(),
            port: String::new(),
            action: RouteAction::Proxy,
            strategy: None,
            candidates: String::new(),
            test_path: "/".into(),
            upstream: String::new(),
            enabled: true,
            error: None,
        }
    }

    pub(crate) fn from_rule(idx: usize, rule: &RouteRule) -> Self {
        RuleEdit {
            idx: Some(idx),
            host: rule.host.clone(),
            port: rule.port.map(|p| p.to_string()).unwrap_or_default(),
            action: rule.action,
            strategy: rule.strategy,
            candidates: rule.candidates.join(", "),
            test_path: rule.test_path.clone(),
            upstream: rule.upstream.clone(),
            enabled: rule.enabled,
            error: None,
        }
    }

    /// 校验并构造配置值；错误信息用于行内展示，不写盘。
    pub(crate) fn to_rule(&self, cfg: &config::Config) -> Result<RouteRule, String> {
        let host = self.host.trim().to_ascii_lowercase();
        if host.is_empty() {
            return Err("host 必填".into());
        }
        if host.contains('/') || host.contains(':') || host.contains(char::is_whitespace) {
            return Err("host 不能包含路径、端口或空格".into());
        }
        let port_text = self.port.trim();
        let port = if port_text.is_empty() {
            None
        } else {
            let port: u16 = port_text
                .parse()
                .map_err(|_| "端口必须是 1–65535 的整数".to_string())?;
            if port == 0 {
                return Err("端口必须是 1–65535 的整数".into());
            }
            Some(port)
        };
        let action = match self.action {
            RouteAction::Unknown => RouteAction::Proxy,
            a => a,
        };
        if action == RouteAction::Cf && host.contains('*') {
            return Err("CF 优选规则需要具体域名，不能使用通配符 *".into());
        }
        let strategy = match self.strategy {
            Some(RouteStrategy::Unknown) => None,
            s => s,
        };
        let upstream = self.upstream.trim().to_string();
        if action == RouteAction::Proxy
            && !upstream.is_empty()
            && !cfg.upstreams.iter().any(|u| u.name == upstream)
        {
            return Err(format!("上游 [{upstream}] 不存在"));
        }
        let mut candidates = Vec::new();
        for raw in self
            .candidates
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let ip: std::net::IpAddr = raw
                .parse()
                .map_err(|_| format!("候选 [{raw}] 不是合法 IP"))?;
            let text = ip.to_string();
            if !candidates.contains(&text) {
                candidates.push(text);
            }
        }
        let test_path = {
            let p = self.test_path.trim();
            if p.is_empty() {
                "/".to_string()
            } else if p.starts_with('/') {
                p.to_string()
            } else {
                return Err("测试路径必须以 / 开头".into());
            }
        };
        Ok(RouteRule {
            host,
            port,
            action,
            strategy,
            candidates,
            test_path,
            upstream,
            enabled: self.enabled,
            legacy_use_pool: None,
        })
    }
}

enum FormResult {
    Idle,
    Confirm,
    Cancel,
}

/// 规则字段表单（编辑与新增共用）；返回确认/取消意图。
fn rule_form(
    ui: &mut egui::Ui,
    dark: bool,
    edit: &mut RuleEdit,
    upstreams: &[String],
) -> FormResult {
    let p = palette(dark);
    let mut result = FormResult::Idle;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("host")
                .size(SZ_SMALL)
                .color(p.text_muted),
        );
        text_input(ui, &mut edit.host, 150.0, "", true);
        ui.label(
            egui::RichText::new("端口")
                .size(SZ_SMALL)
                .color(p.text_muted),
        );
        text_input(ui, &mut edit.port, 44.0, "任意", true);
        select_input(
            ui,
            format!("rule-action-{:?}", edit.idx),
            edit.action.label(),
            80.0,
            |ui| {
                for a in [RouteAction::Proxy, RouteAction::Direct, RouteAction::Cf] {
                    ui.selectable_value(&mut edit.action, a, a.label());
                }
            },
        );
        let mut enabled = edit.enabled;
        if ui.checkbox(&mut enabled, "启用").changed() {
            edit.enabled = enabled;
        }
    });
    ui.add_space(SPACE_XS);
    if matches!(edit.action, RouteAction::Proxy | RouteAction::Cf) {
        egui::CollapsingHeader::new("更多选项")
            .id_salt(format!("rule-advanced-{:?}", edit.idx))
            .open(if edit.error.is_some() {
                Some(true)
            } else {
                None
            })
            .show(ui, |ui| match edit.action {
                RouteAction::Proxy => {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("上游")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                        let upstream_text = if edit.upstream.trim().is_empty() {
                            "（优先级链）".to_string()
                        } else {
                            edit.upstream.clone()
                        };
                        select_input(
                            ui,
                            format!("rule-upstream-{:?}", edit.idx),
                            &upstream_text,
                            120.0,
                            |ui| {
                                ui.selectable_value(
                                    &mut edit.upstream,
                                    String::new(),
                                    "（优先级链）",
                                );
                                for name in upstreams {
                                    ui.selectable_value(&mut edit.upstream, name.clone(), name);
                                }
                            },
                        );
                        ui.label(
                            egui::RichText::new("指定上游不可用时按优先级链回退")
                                .size(SZ_CAPTION)
                                .color(p.text_muted),
                        );
                    });
                }
                RouteAction::Cf => {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("策略")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                        let strategy_text = edit
                            .strategy
                            .map(RouteStrategy::label)
                            .unwrap_or("继承全局");
                        select_input(
                            ui,
                            format!("rule-strategy-{:?}", edit.idx),
                            strategy_text,
                            96.0,
                            |ui| {
                                ui.selectable_value(&mut edit.strategy, None, "继承全局");
                                for s in [RouteStrategy::Latency, RouteStrategy::Throughput] {
                                    ui.selectable_value(&mut edit.strategy, Some(s), s.label());
                                }
                            },
                        );
                        ui.label(
                            egui::RichText::new("路径")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                        text_input(ui, &mut edit.test_path, 120.0, "", true);
                    });
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("候选")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                        let avail = (ui.available_width() - 90.0).max(80.0);
                        text_input(
                            ui,
                            &mut edit.candidates,
                            avail,
                            "手写 IP，逗号分隔；优先于池",
                            true,
                        );
                    });
                    ui.label(
                        egui::RichText::new("留空即自动优选；路径用于校验目标站点真实可达")
                            .size(SZ_CAPTION)
                            .color(p.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(
                            "域名需托管在 Cloudflare 且开启橙云代理（用于 SNI 证书校验），\
                             否则池内验证会全部失败",
                        )
                        .size(SZ_CAPTION)
                        .color(p.tone(Tone::Warning).fg),
                    );
                }
                RouteAction::Direct | RouteAction::Unknown => {}
            });
    } else {
        ui.label(
            egui::RichText::new("系统 DNS 直连（不依赖上游与优选池）")
                .size(SZ_CAPTION)
                .color(p.text_muted),
        );
    }
    if let Some(err) = &edit.error {
        ui.label(egui::RichText::new(err).size(SZ_SMALL).color(p.danger));
    }
    ui.add_space(SPACE_XS);
    ui.horizontal(|ui| {
        if styled_button_sm(ui, "确认", ButtonVariant::Primary, dark).clicked() {
            result = FormResult::Confirm;
        }
        if styled_button_sm(ui, "取消", ButtonVariant::Tertiary, dark).clicked() {
            result = FormResult::Cancel;
        }
    });
    result
}

fn action_color(action: RouteAction) -> Tone {
    match action {
        RouteAction::Proxy => Tone::Accent,
        RouteAction::Direct => Tone::Neutral,
        RouteAction::Cf => Tone::Warning,
        RouteAction::Unknown => Tone::Neutral,
    }
}

fn rule_detail(rule: &RouteRule, default_strategy: RouteStrategy) -> String {
    match rule.action {
        RouteAction::Direct => "系统 DNS 直连".into(),
        RouteAction::Proxy => {
            if rule.upstream.trim().is_empty() {
                "按优先级链".into()
            } else {
                format!("经 [{}]", rule.upstream.trim())
            }
        }
        RouteAction::Cf => {
            let strategy = rule.strategy.unwrap_or(default_strategy);
            let source = if rule.candidates.is_empty() {
                "自动池"
            } else {
                "手写优先 + 池兜底"
            };
            let mut s = format!(
                "{} · {} · 候选 {}",
                strategy.label(),
                source,
                rule.candidates.len()
            );
            if rule.test_path != "/" {
                s.push_str(&format!(" · {}", rule.test_path));
            }
            s
        }
        RouteAction::Unknown => "按优先级链".into(),
    }
}

/// 在池状态里查找与规则对应的 host 条目（key 与 `HostKey::from_rule` 一致）。
fn pool_host_status(snap: &Snapshot, rule: &RouteRule) -> Option<PoolHostRef> {
    let host = rule.host.trim().to_ascii_lowercase();
    let port = rule.port.unwrap_or(443);
    let path = {
        let p = rule.test_path.trim();
        if p.starts_with('/') {
            p.to_string()
        } else {
            format!("/{p}")
        }
    };
    snap.pool
        .hosts
        .iter()
        .find(|h| h.host == host && h.port == port && h.path == path)
        .map(|h| PoolHostRef {
            alive: h.alive,
            candidates: h.candidates,
            best_ms: h.best_ms,
        })
}

/// 池 host 条目的最小展示视图（避免在 UI 层依赖 engine 内部类型名）。
struct PoolHostRef {
    alive: usize,
    candidates: usize,
    best_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> config::Config {
        config::Config::default()
    }

    #[test]
    fn blank_rule_defaults_to_proxy_chain() {
        let e = RuleEdit::blank();
        assert_eq!(e.action, RouteAction::Proxy);
        assert_eq!(e.strategy, None);
        assert_eq!(e.test_path, "/");
    }

    #[test]
    fn to_rule_rejects_empty_host() {
        let e = RuleEdit::blank();
        assert!(e.to_rule(&cfg()).unwrap_err().contains("host"));
    }

    #[test]
    fn to_rule_parses_port_path_and_candidates() {
        let mut e = RuleEdit::blank();
        e.host = "  OpenCode.AI  ".into();
        e.port = "8443".into();
        e.action = RouteAction::Cf;
        e.candidates = "104.18.33.45, 104.18.33.45; bad".into();
        assert!(e.to_rule(&cfg()).unwrap_err().contains("bad"));
        e.candidates = "104.18.33.45, 104.18.33.45".into();
        e.test_path = "experimental".into();
        assert!(e.to_rule(&cfg()).unwrap_err().contains("/"));
        e.test_path = "/models".into();
        let r = e.to_rule(&cfg()).unwrap();
        assert_eq!(r.host, "opencode.ai");
        assert_eq!(r.port, Some(8443));
        assert_eq!(r.candidates, vec!["104.18.33.45"]);
    }

    #[test]
    fn to_rule_cf_without_candidates_uses_auto_pool() {
        let mut e = RuleEdit::blank();
        e.host = "a.com".into();
        e.action = RouteAction::Cf;
        let r = e.to_rule(&cfg()).unwrap();
        assert!(r.candidates.is_empty());
        assert_eq!(r.strategy, None);
    }

    #[test]
    fn to_rule_rejects_cf_wildcard() {
        let mut e = RuleEdit::blank();
        e.host = "*.example.com".into();
        e.action = RouteAction::Cf;
        assert!(e.to_rule(&cfg()).unwrap_err().contains("通配符"));
        e.host = "example.com".into();
        assert!(e.to_rule(&cfg()).is_ok());
    }

    #[test]
    fn to_rule_rejects_unknown_upstream() {
        let mut e = RuleEdit::blank();
        e.host = "a.com".into();
        e.upstream = "nope".into();
        assert!(e.to_rule(&cfg()).unwrap_err().contains("nope"));
        e.upstream = "clash".into();
        assert!(e.to_rule(&cfg()).is_ok());
    }
}
