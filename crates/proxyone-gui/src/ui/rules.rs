//! 转发规则页：三态规则（代理 / 直连 / CF 优选）编辑。
//!
//! 规则按配置顺序 first-match，优先于上游链；
//! CF 优选池的管理入口收敛到独立的 CF 优选页，本页只保留只读摘要。
//! 保存统一走页脚 [`super::cards::App::footer`] → `save_and_apply` 重启引擎。

use eframe::egui;

use super::App;
use super::icons;
use super::theme::{
    COMPACT_BREAKPOINT, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, SZ_SECTION, SZ_SMALL, Tone,
    palette,
};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, badge, banner, button_with_icon, card, checkbox,
    disclosure, empty_state, icon_button_svg, meta_row, page_header, page_scroll, section_header,
    select_input, styled_button_sm, text_input, toggle_switch,
};
use proxyone_core::config::{self, RouteAction, RouteRule, RouteStrategy};
use proxyone_core::engine::{Phase, Snapshot};
use proxyone_protocol::RuleLookupWire;

#[derive(Debug, Clone)]
pub(crate) struct LookupResult {
    pub host: String,
    pub port: u16,
    pub wire: RuleLookupWire,
    pub split_data_version: u64,
    pub split_loaded: [bool; 3],
    pub split_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LookupQuery {
    pub host: String,
    pub port: u16,
}

/// 解析查询输入：URL 按协议取默认端口（http=80/https=443），显式端口优先；
/// 纯域名/IP 使用端口输入框当前值。
pub(crate) fn parse_lookup_input(raw_host: &str, port_text: &str) -> Result<LookupQuery, String> {
    let raw = raw_host.trim();
    if raw.is_empty() {
        return Err("请输入域名、IP 或 URL".into());
    }
    let (host_raw, explicit_port, protocol_default) =
        if let Some((scheme, rest)) = raw.split_once("://") {
            let scheme = scheme.to_ascii_lowercase();
            let default = match scheme.as_str() {
                "http" => 80u16,
                "https" => 443u16,
                _ => return Err("仅支持 http / https URL".into()),
            };
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            if authority.is_empty() {
                return Err("URL 缺少主机名".into());
            }
            let hostport = authority
                .rsplit_once('@')
                .map(|(_, h)| h)
                .unwrap_or(authority);
            let (host, port) = split_lookup_host_port(hostport)?;
            if host.is_empty() {
                return Err("URL 缺少主机名".into());
            }
            (host, port, Some(default))
        } else {
            let (host, port) = split_lookup_host_port(raw)?;
            if host.is_empty() {
                return Err("请输入域名、IP 或 URL".into());
            }
            (host, port, None)
        };
    let port = match explicit_port {
        Some(p) => p,
        None => match protocol_default {
            Some(p) => p,
            None => parse_lookup_port(port_text)?,
        },
    };
    let host = host_raw.trim().to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_string();
    if host.is_empty() {
        return Err("请输入域名、IP 或 URL".into());
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | '\\'))
    {
        return Err("域名或 IP 格式无效".into());
    }
    Ok(LookupQuery { host, port })
}

fn split_lookup_host_port(input: &str) -> Result<(String, Option<u16>), String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("URL 缺少主机名".into());
    }
    if let Some(after) = s.strip_prefix('[') {
        let Some(end) = after.find(']') else {
            return Err("IPv6 地址缺少 ]".into());
        };
        let host = &after[..end];
        if host.is_empty() {
            return Err("IP 地址为空".into());
        }
        let suffix = &after[end + 1..];
        if suffix.is_empty() {
            return Ok((host.to_string(), None));
        }
        let Some(port) = suffix.strip_prefix(':') else {
            return Err("主机名或端口非法".into());
        };
        return Ok((host.to_string(), Some(parse_lookup_port(port)?)));
    }
    if s.matches(':').count() == 1 {
        let (host, port) = s.split_once(':').unwrap();
        if host.is_empty() {
            return Err("主机名为空".into());
        }
        return Ok((host.to_string(), Some(parse_lookup_port(port)?)));
    }
    Ok((s.to_string(), None))
}

fn parse_lookup_port(text: &str) -> Result<u16, String> {
    let port: u16 = text
        .trim()
        .parse()
        .map_err(|_| "端口必须是 1–65535 的整数".to_string())?;
    if port == 0 {
        return Err("端口必须是 1–65535 的整数".into());
    }
    Ok(port)
}

fn source_label(source: Option<&str>) -> &'static str {
    match source {
        Some("manual") => "手动规则",
        Some("no_upstream") => "无上游",
        Some("gfwlist") => "gfwlist",
        Some("gfwlist_whitelist") => "gfwlist 例外",
        Some("geosite") => "GeoSite CN",
        Some("geoip") => "GeoIP CN",
        Some("geodata") => "GeoData",
        Some("default") => "默认线路",
        Some(_) => "其他来源",
        None => "未命中规则",
    }
}

fn source_tone(source: Option<&str>) -> Tone {
    matches!(
        source,
        Some("gfwlist" | "gfwlist_whitelist" | "geosite" | "geoip" | "geodata")
    )
    .then_some(Tone::Info)
    .unwrap_or(Tone::Neutral)
}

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
            self.lookup_card(ui, snap);
            ui.add_space(SPACE_MD);
            self.cf_summary(ui, snap);
            ui.add_space(SPACE_MD);
            let title = format!("规则 · {}", self.cfg.routes.len());
            section_header(
                ui,
                self.dark,
                &title,
                Some("自上而下 first-match，命中即停；新规则默认置顶"),
                |ui| {
                    if button_with_icon(
                        ui,
                        icons::plus(),
                        "添加规则",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        self.dark,
                    )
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
                    Some(
                        "添加规则后按从上到下 first-match 匹配；未命中时走自动分流（启用时：gfwlist / GeoData）→ 上游链。",
                    ),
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

    fn lookup_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let mut trigger = false;
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(
                ui,
                self.dark,
                "选路查询",
                Some("按当前已保存配置判断域名走向；自动分流启用时显示命中来源"),
                |_| {},
            );
            ui.add_space(SPACE_SM);
            let narrow = ui.available_width() < COMPACT_BREAKPOINT;
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("域名")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                let host_w = if narrow {
                    ui.available_width().max(120.0)
                } else {
                    260.0
                };
                let resp = text_input(
                    ui,
                    &mut self.lookup_host,
                    host_w,
                    "域名、IP 或 URL，例如 www.google.com",
                    false,
                );
                if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    trigger = true;
                }
                ui.label(
                    egui::RichText::new("端口")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.lookup_port, 64.0, "443", true);
                if styled_button_sm(ui, "查询", ButtonVariant::Primary, self.dark).clicked() {
                    trigger = true;
                }
            });
            if trigger {
                self.perform_lookup();
            }
            if let Some(err) = self.lookup_error.clone() {
                ui.add_space(SPACE_XS);
                banner(ui, &format!("查询失败：{err}"), Tone::Danger, self.dark);
            }
            if let Some(notice) = self.lookup_notice.clone() {
                ui.add_space(SPACE_XS);
                banner(ui, &notice, Tone::Info, self.dark);
            }
            if let Some(result) = self.lookup_result.clone() {
                ui.add_space(SPACE_SM);
                self.render_lookup_result(ui, snap, &result);
            }
        });
    }

    pub(crate) fn perform_lookup(&mut self) {
        self.lookup_error = None;
        self.lookup_notice = None;
        let query = match parse_lookup_input(&self.lookup_host, &self.lookup_port) {
            Ok(query) => query,
            Err(err) => {
                self.lookup_result = None;
                self.lookup_error = Some(err);
                return;
            }
        };
        self.lookup_host = query.host.clone();
        self.lookup_port = query.port.to_string();
        match self.engine.rule_lookup(&query.host, Some(query.port)) {
            Ok(wire) => {
                let status = self.split_status.clone().unwrap_or_default();
                self.lookup_result = Some(LookupResult {
                    host: query.host,
                    port: query.port,
                    wire,
                    split_data_version: status.data_version,
                    split_loaded: [
                        status.gfwlist_loaded,
                        status.geosite_loaded,
                        status.geoip_loaded,
                    ],
                    split_enabled: status.enabled,
                });
            }
            Err(err) => {
                self.lookup_result = None;
                self.lookup_error = Some(err);
            }
        }
    }

    fn render_lookup_result(&mut self, ui: &mut egui::Ui, snap: &Snapshot, result: &LookupResult) {
        let p = palette(self.dark);
        let wire = &result.wire;
        let rule_target = wire.rule.and_then(|idx| {
            self.persisted_cfg.routes.get(idx).map(|rule| {
                let mut host = rule.host.clone();
                if let Some(port) = rule.port {
                    host.push_str(&format!(":{port}"));
                }
                host
            })
        });
        let rule_missing = wire.rule.is_some() && rule_target.is_none();
        let target = rule_target.unwrap_or_else(|| format!("{}:{}", result.host, result.port));
        ui.horizontal_wrapped(|ui| {
            if let Some(idx) = wire.rule {
                badge(
                    ui,
                    &format!("命中规则 #{}", idx + 1),
                    Tone::Accent,
                    self.dark,
                );
            }
            badge(
                ui,
                wire.action.label(),
                action_color(wire.action),
                self.dark,
            );
            badge(
                ui,
                source_label(wire.source.as_deref()),
                source_tone(wire.source.as_deref()),
                self.dark,
            );
            ui.label(
                egui::RichText::new(target)
                    .strong()
                    .size(SZ_SECTION)
                    .color(p.text),
            );
        });
        if let Some(detail) = &wire.detail {
            ui.label(
                egui::RichText::new(format!("命中详情：{detail}"))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
        }
        if rule_missing {
            ui.add_space(SPACE_XS);
            banner(ui, "规则列表已变化，请重新查询", Tone::Warning, self.dark);
        }
        let lookup_dirty = self.cfg.routes != self.persisted_cfg.routes
            || self.cfg.upstreams != self.persisted_cfg.upstreams
            || self.cfg.split_routing != self.persisted_cfg.split_routing;
        if lookup_dirty {
            ui.label(
                egui::RichText::new("查询基于已保存配置，不包含未保存修改")
                    .size(SZ_SMALL)
                    .color(p.tone(Tone::Warning).fg),
            );
        }
        if !self.engine.is_remote() {
            ui.label(
                egui::RichText::new("本地回退模式，基于当前加载数据")
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
        }
        let split = self.split_status.clone().unwrap_or_default();
        if wire.rule.is_none()
            && !split.enabled
            && matches!(
                wire.source.as_deref(),
                Some("default") | Some("no_upstream") | None
            )
        {
            ui.label(
                egui::RichText::new("自动分流当前未启用")
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
        }
        if wire.rule.is_none() && split.enabled {
            let mut missing = Vec::new();
            if !split.gfwlist_loaded {
                missing.push("gfwlist");
            }
            if !split.geosite_loaded {
                missing.push("GeoSite");
            }
            if !split.geoip_loaded {
                missing.push("GeoIP");
            }
            if !missing.is_empty() {
                ui.add_space(SPACE_XS);
                let text = format!("自动分流数据未完整加载，缺少：{}", missing.join(" / "));
                banner(ui, &text, Tone::Warning, self.dark);
                if styled_button_sm(ui, "前往自动分流", ButtonVariant::Secondary, self.dark)
                    .clicked()
                {
                    self.page = super::Page::Split;
                }
            }
        }
        let running = matches!(snap.phase, Phase::Running | Phase::Starting);
        if !running {
            ui.add_space(SPACE_XS);
            banner(
                ui,
                "引擎未运行，以上为启动后的预计走向",
                Tone::Info,
                self.dark,
            );
        }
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
                let color = if rule.enabled { p.text } else { p.text_muted };
                let text = egui::RichText::new(host.clone())
                    .strong()
                    .size(SZ_SECTION)
                    .color(color);
                ui.add(egui::Label::new(text).truncate())
                    .on_hover_text(&host);
                if !rule.enabled {
                    badge(ui, "已停用", Tone::Neutral, self.dark);
                }
                if pending {
                    badge(ui, "待保存", Tone::Warning, self.dark);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut on = rule.enabled;
                    if toggle_switch(ui, &mut on, self.dark).changed() {
                        toggled = true;
                    }
                });
            });

            ui.add_space(SPACE_XS);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button_svg(
                        ui,
                        icons::trash(),
                        "删除（保存后生效）",
                        Tone::Danger,
                        self.dark,
                    )
                    .clicked()
                    {
                        delete = true;
                    }
                    if icon_button_svg(ui, icons::arrow_down(), "下移", Tone::Neutral, self.dark)
                        .clicked()
                    {
                        move_down = true;
                    }
                    if icon_button_svg(ui, icons::arrow_up(), "上移", Tone::Neutral, self.dark)
                        .clicked()
                    {
                        move_up = true;
                    }
                    if icon_button_svg(ui, icons::pencil(), "编辑规则", Tone::Neutral, self.dark)
                        .clicked()
                    {
                        begin = true;
                    }
                    // 单条测试仅在引擎运行时可用：按该规则的实际出站路径建连
                    let (can_test, dark) = (self.engine.is_running(), self.dark);
                    ui.add_enabled_ui(can_test, |ui| {
                        if icon_button_svg(
                            ui,
                            icons::refresh(),
                            "测试连通性：按规则出站路径建连，结果写日志并回显本卡片",
                            Tone::Neutral,
                            dark,
                        )
                        .clicked()
                        {
                            test = true;
                        }
                    });
                });
            });

            ui.add_space(SPACE_XXS);
            let mut items: Vec<(&str, String)> =
                vec![("详情", rule_detail(&rule, self.cfg.cf_pool.strategy))];
            if rule.action == RouteAction::Cf
                && let Some(h) = pool_host_status(snap, &rule)
            {
                items.push(("存活", format!("{}/{}", h.alive, h.candidates)));
                items.push((
                    "最快",
                    h.best_ms
                        .map(|ms| format!("{ms} ms"))
                        .unwrap_or_else(|| "—".into()),
                ));
            }
            if !pending && let Some(rt) = snap.rules.get(i) {
                if rt.hits > 0 {
                    items.push(("命中", rt.hits.to_string()));
                }
                if let Some(ip) = &rt.last_ip {
                    items.push(("最近 IP", ip.clone()));
                }
                if let Some(used) = &rt.last_used {
                    items.push(("最近", used.clone()));
                }
                if let Some(t) = &rt.last_test {
                    items.push(("测试", t.clone()));
                }
            }
            meta_row(ui, self.dark, &items);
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
        let port_text = self.port.trim();
        let port = if port_text.is_empty() {
            None
        } else {
            Some(
                port_text
                    .parse()
                    .map_err(|_| "端口必须是 1–65535 的整数".to_string())?,
            )
        };
        let action = match self.action {
            RouteAction::Unknown => RouteAction::Proxy,
            a => a,
        };
        let strategy = match self.strategy {
            Some(RouteStrategy::Unknown) => None,
            s => s,
        };
        let candidates: Vec<String> = self
            .candidates
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        // 表单文本已经拆成字段；其余校验与规范化（host、候选、测试路径、上游）
        // 与后台的规则操作共用同一份实现。
        config::normalize_rule(
            cfg,
            &RouteRule {
                host: self.host.clone(),
                port,
                action,
                strategy,
                candidates,
                test_path: self.test_path.clone(),
                upstream: self.upstream.clone(),
                enabled: self.enabled,
            },
        )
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
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("域名")
                .size(SZ_SMALL)
                .color(p.text_muted),
        );
        let host_w = if ui.available_width() < COMPACT_BREAKPOINT {
            ui.available_width().max(120.0)
        } else {
            160.0
        };
        text_input(ui, &mut edit.host, host_w, "example.com", true);
        ui.label(
            egui::RichText::new("端口")
                .size(SZ_SMALL)
                .color(p.text_muted),
        );
        text_input(ui, &mut edit.port, 56.0, "任意", true);
        select_input(
            ui,
            format!("rule-action-{:?}", edit.idx),
            edit.action.label(),
            84.0,
            |ui| {
                for a in [RouteAction::Proxy, RouteAction::Direct, RouteAction::Cf] {
                    ui.selectable_value(&mut edit.action, a, a.label());
                }
            },
        );
        checkbox(ui, &mut edit.enabled, "启用", dark);
    });
    ui.add_space(SPACE_XS);
    if matches!(edit.action, RouteAction::Proxy | RouteAction::Cf) {
        disclosure(
            ui,
            dark,
            format!("rule-advanced-{:?}-{}", edit.idx, edit.error.is_some()),
            "更多选项",
            edit.error.is_some(),
            |ui| match edit.action {
                RouteAction::Proxy => {
                    ui.horizontal_wrapped(|ui| {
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
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                    });
                }
                RouteAction::Cf => {
                    ui.horizontal_wrapped(|ui| {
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
                    ui.horizontal_wrapped(|ui| {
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
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(
                            "域名需托管在 Cloudflare 且开启橙云代理（用于 SNI 证书校验），\
                             否则池内验证会全部失败",
                        )
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                    );
                }
                RouteAction::Direct | RouteAction::Unknown => {}
            },
        );
    } else {
        ui.label(
            egui::RichText::new("系统 DNS 直连（不依赖上游与优选池）")
                .size(SZ_SMALL)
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
        RouteAction::Proxy => Tone::Info,
        RouteAction::Direct => Tone::Success,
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
    fn parse_lookup_input_uses_protocol_defaults_and_port_field() {
        let q = parse_lookup_input("  WWW.Google.COM. ", "8443").unwrap();
        assert_eq!(
            q,
            LookupQuery {
                host: "www.google.com".into(),
                port: 8443
            }
        );
        let q = parse_lookup_input("http://Example.COM/path?q=1", "8443").unwrap();
        assert_eq!(
            q,
            LookupQuery {
                host: "example.com".into(),
                port: 80
            }
        );
        let q = parse_lookup_input("https://example.com/path#frag", "8443").unwrap();
        assert_eq!(q.port, 443);
        let q = parse_lookup_input("https://example.com:9443/path", "443").unwrap();
        assert_eq!(q.port, 9443);
        let q = parse_lookup_input("[2001:db8::1]", "443").unwrap();
        assert_eq!(q.host, "2001:db8::1");
        assert_eq!(q.port, 443);
        let q = parse_lookup_input("https://[2001:db8::1]:8443/x", "443").unwrap();
        assert_eq!(q.host, "2001:db8::1");
        assert_eq!(q.port, 8443);
    }

    #[test]
    fn parse_lookup_input_rejects_bad_input() {
        assert!(parse_lookup_input("", "443").is_err());
        assert!(parse_lookup_input("ftp://example.com", "443").is_err());
        assert!(parse_lookup_input("https://", "443").is_err());
        assert!(parse_lookup_input("example.com", "0").is_err());
        assert!(parse_lookup_input("example.com", "99999").is_err());
        assert!(parse_lookup_input("exa mple.com", "443").is_err());
        assert!(parse_lookup_input("https://[::1", "443").is_err());
    }

    #[test]
    fn lookup_source_labels_cover_backend_keys() {
        assert_eq!(source_label(Some("manual")), "手动规则");
        assert_eq!(source_label(Some("no_upstream")), "无上游");
        assert_eq!(source_label(Some("gfwlist")), "gfwlist");
        assert_eq!(source_label(Some("gfwlist_whitelist")), "gfwlist 例外");
        assert_eq!(source_label(Some("geosite")), "GeoSite CN");
        assert_eq!(source_label(Some("geoip")), "GeoIP CN");
        assert_eq!(source_label(Some("geodata")), "GeoData");
        assert_eq!(source_label(Some("default")), "默认线路");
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
