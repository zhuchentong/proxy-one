//! 主界面各视图与卡片：状态、上游列表、添加表单与页脚。

use eframe::egui;

use super::App;
use super::icons;
use super::stats::samples;
use super::theme::{
    SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, SZ_NUM, SZ_SECTION, SZ_SMALL, SZ_TITLE,
    Tone, palette,
};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, badge, banner, button_with_icon, card, checkbox,
    icon_button_svg, latency_color, phase_indicator, select_input, status_dot, status_indicator,
    status_tone, styled_button, styled_button_sm, text_input, text_input_secret,
};
use proxyone_core::config::{self, UpstreamConfig, UpstreamKind};
use proxyone_core::engine::{HealthStatus, Phase, Snapshot};
use proxyone_core::util::fmt_bytes;

impl App {
    pub(crate) fn status_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let (tone, label) = phase_indicator(snap.phase);
        let running = matches!(
            snap.phase,
            Phase::Running | Phase::Starting | Phase::Stopping
        );
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                status_indicator(ui, tone, label, self.dark, SZ_TITLE);
                if let Some(e) = &snap.error {
                    ui.colored_label(p.danger, egui::RichText::new(e).size(SZ_SMALL));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if running {
                        if button_with_icon(
                            ui,
                            icons::square(),
                            "停止",
                            ButtonVariant::Danger,
                            ButtonSize::Md,
                            self.dark,
                        )
                        .clicked()
                        {
                            self.engine.stop();
                        }
                    } else if button_with_icon(
                        ui,
                        icons::play(),
                        "启动",
                        ButtonVariant::Primary,
                        ButtonSize::Md,
                        self.dark,
                    )
                    .clicked()
                    {
                        let cfg = self.cfg.clone();
                        self.engine.start(cfg);
                    }
                });
            });
            let (tot_up, tot_down, tot_conns, tot_rup, tot_rdown) = snap.traffic_totals();
            ui.add_space(SPACE_MD);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("实时上传")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(format!("{}/s", fmt_bytes(tot_rup)))
                            .monospace()
                            .size(SZ_NUM),
                    );
                });
                ui.add_space(SPACE_LG);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("实时下载")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(format!("{}/s", fmt_bytes(tot_rdown)))
                            .monospace()
                            .size(SZ_NUM),
                    );
                });
                let w = (ui.available_width() - SPACE_XS).clamp(40.0, 160.0);
                draw_sparkline(
                    ui,
                    &self.rate_history,
                    egui::vec2(w, 26.0),
                    p.accent,
                    p.field,
                );
            });
            ui.add_space(SPACE_SM);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(format!("监听 {}", snap.listen))
                        .monospace()
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                ui.add_space(SPACE_SM);
                ui.label(
                    egui::RichText::new("当前上游")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                badge(
                    ui,
                    snap.active.as_deref().unwrap_or("—"),
                    Tone::Accent,
                    self.dark,
                );
            });
            if tot_conns > 0 || tot_up > 0 || tot_down > 0 {
                ui.add_space(SPACE_XS);
                ui.label(
                    egui::RichText::new(format!(
                        "累计上传 {}   累计下载 {}   连接 {}",
                        fmt_bytes(tot_up),
                        fmt_bytes(tot_down),
                        tot_conns
                    ))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
            }
        });
    }

    pub(crate) fn error_banner(&mut self, ui: &mut egui::Ui) {
        if let Some(msg) = self.version_error.clone() {
            banner(
                ui,
                &format!("后台服务版本不兼容（已限制写操作，请重启界面）：{msg}"),
                Tone::Danger,
                self.dark,
            );
            ui.add_space(SPACE_SM);
        }
    }

    pub(crate) fn section_row(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let title = format!("上游 · {}", snap.upstreams.len());
        super::widgets::section_header(ui, self.dark, &title, None, |ui| {
            if button_with_icon(
                ui,
                icons::plus(),
                "添加",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                self.dark,
            )
            .clicked()
            {
                self.show_add = !self.show_add;
                if self.show_add {
                    self.new_user.clear();
                    self.new_pass.clear();
                }
            }
            if button_with_icon(
                ui,
                icons::refresh(),
                "测试全部",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                self.dark,
            )
            .on_hover_text("并发测试所有上游连通性")
            .clicked()
            {
                if self.engine.is_running() {
                    self.engine.test_all();
                } else {
                    self.notify((
                        "引擎未运行，无法测试上游".into(),
                        palette(self.dark).tone(Tone::Warning).fg,
                    ));
                }
            }
        });
    }

    pub(crate) fn upstream_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot, i: usize) {
        let p = palette(self.dark);
        let st = snap.upstreams.get(i);
        let is_active = st
            .map(|u| Some(u.name.as_str()) == snap.active.as_deref())
            .unwrap_or(false);
        let testing = st.is_some_and(|u| u.testing);
        let accent = row_accent(st.map(|u| u.status), testing);
        let variant = if is_active {
            CardVariant::Active
        } else {
            CardVariant::Default
        };
        let editing = self.row_edit.as_ref().is_some_and(|e| e.idx == i);
        let pending = self.upstream_pending(i);

        let mut begin = false;
        let mut confirm = false;
        let mut cancel = false;
        let resp = card(ui, &p, variant, |ui| {
            ui.set_min_width(ui.available_width());
            if editing {
                let Some(edit) = &mut self.row_edit else {
                    return;
                };
                let pri = self.cfg.upstreams[i].priority;
                ui.horizontal_wrapped(|ui| {
                    badge(ui, &format!("P{pri}"), Tone::Accent, self.dark);
                    text_input(ui, &mut edit.draft_mut().name, 110.0, "名称", false);
                    select_input(
                        ui,
                        format!("edit-kind{i}"),
                        edit.draft().kind.label(),
                        76.0,
                        |ui| {
                            for k in [UpstreamKind::Auto, UpstreamKind::Http, UpstreamKind::Socks5]
                            {
                                ui.selectable_value(&mut edit.draft_mut().kind, k, k.label());
                            }
                        },
                    );
                });
                ui.add_space(SPACE_XS);
                let addr_w = ui.available_width().max(120.0);
                text_input(
                    ui,
                    &mut edit.draft_mut().addr,
                    addr_w,
                    "地址 host:port",
                    true,
                );
                ui.add_space(SPACE_XS);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("凭据")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    text_input(
                        ui,
                        edit.draft_mut().username.get_or_insert_default(),
                        110.0,
                        "用户名（可选）",
                        false,
                    );
                    text_input_secret(
                        ui,
                        edit.draft_mut().password.get_or_insert_default(),
                        110.0,
                        "密码（可选）",
                    );
                    ui.label(
                        egui::RichText::new("留空即不使用，保存后生效")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                });
                ui.add_space(SPACE_XS);
                ui.horizontal(|ui| {
                    if styled_button_sm(ui, "保存", ButtonVariant::Primary, self.dark).clicked() {
                        confirm = true;
                    }
                    if styled_button_sm(ui, "取消", ButtonVariant::Tertiary, self.dark).clicked()
                    {
                        cancel = true;
                    }
                });
            } else {
                let pri = self.cfg.upstreams[i].priority;
                let name = self.cfg.upstreams[i].name.clone();
                let kind_label = self.cfg.upstreams[i].kind.label();
                ui.horizontal(|ui| {
                    badge(ui, &format!("P{pri}"), Tone::Accent, self.dark);
                    ui.add(
                        egui::Label::new(egui::RichText::new(&name).strong().size(SZ_SECTION))
                            .truncate(),
                    );
                    if pending {
                        badge(ui, "待保存", Tone::Warning, self.dark);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if testing {
                            ui.add(egui::Spinner::new().color(p.text));
                            ui.label(
                                egui::RichText::new("测试中")
                                    .size(SZ_SMALL)
                                    .color(p.text_muted),
                            );
                        } else {
                            match st.and_then(|u| u.latency_ms) {
                                Some(ms) => {
                                    let c = latency_color(ms, self.dark);
                                    ui.label(
                                        egui::RichText::new(format!("{ms} ms"))
                                            .monospace()
                                            .size(SZ_SMALL)
                                            .color(c),
                                    );
                                }
                                None => {
                                    ui.label(
                                        egui::RichText::new("— ms")
                                            .monospace()
                                            .size(SZ_SMALL)
                                            .color(p.text_muted),
                                    );
                                }
                            }
                        }
                        match st {
                            Some(u) => {
                                let tone = status_tone(u.status);
                                status_indicator(ui, tone, u.status.label(), self.dark, SZ_SMALL);
                            }
                            None => {
                                status_indicator(ui, Tone::Neutral, "未知", self.dark, SZ_SMALL);
                            }
                        }
                    });
                });
                ui.add_space(SPACE_XXS);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&self.cfg.upstreams[i].addr)
                            .monospace()
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(kind_label)
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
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
                            self.pending_action = Some(RowAction::Del(i));
                        }
                        if icon_button_svg(
                            ui,
                            icons::arrow_down(),
                            "下移",
                            Tone::Neutral,
                            self.dark,
                        )
                        .clicked()
                        {
                            self.pending_action = Some(RowAction::Down(i));
                        }
                        if icon_button_svg(ui, icons::arrow_up(), "上移", Tone::Neutral, self.dark)
                            .clicked()
                        {
                            self.pending_action = Some(RowAction::Up(i));
                        }
                        if icon_button_svg(
                            ui,
                            icons::pencil(),
                            "编辑名称/地址/类型",
                            Tone::Neutral,
                            self.dark,
                        )
                        .clicked()
                        {
                            begin = true;
                        }
                    });
                });
            }
            if let Some(u) = st.filter(|u| u.conns > 0 || u.rate_up > 0 || u.rate_down > 0) {
                ui.add_space(SPACE_XS);
                let rate = if u.rate_up > 0 || u.rate_down > 0 {
                    format!(
                        "↑ {}/s  ↓ {}/s    ",
                        fmt_bytes(u.rate_up),
                        fmt_bytes(u.rate_down)
                    )
                } else {
                    String::new()
                };
                ui.label(
                    egui::RichText::new(format!(
                        "{rate}累计 ↑ {}  ↓ {}    连接 {}",
                        fmt_bytes(u.bytes_up),
                        fmt_bytes(u.bytes_down),
                        u.conns
                    ))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
            }
        });
        // 左侧状态色条：贴卡片左缘、避开圆角的竖条
        let r = resp.response.rect;
        let bar = egui::Rect::from_min_max(
            r.left_top() + egui::vec2(0.0, 7.0),
            r.left_bottom() + egui::vec2(3.0, -7.0),
        );
        ui.painter_at(r).rect_filled(bar, 1.0, p.tone(accent).fg);

        if begin {
            self.begin_row_edit(i);
        }
        if confirm {
            self.confirm_row_edit();
        }
        if cancel {
            self.cancel_row_edit();
        }
    }

    pub(crate) fn add_card(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("添加上游").strong().size(SZ_SECTION));
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("名称")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.new_name, 110.0, "", false);
                ui.label(
                    egui::RichText::new("地址")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.new_addr, 180.0, "", true);
                ui.label(
                    egui::RichText::new("类型")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                select_input(ui, "new-kind", self.new_kind.label(), 72.0, |ui| {
                    for k in [UpstreamKind::Auto, UpstreamKind::Http, UpstreamKind::Socks5] {
                        ui.selectable_value(&mut self.new_kind, k, k.label());
                    }
                });
            });
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("凭据")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.new_user, 120.0, "用户名（可选）", false);
                text_input_secret(ui, &mut self.new_pass, 120.0, "密码（可选）");
                ui.label(
                    egui::RichText::new("留空即不使用")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                checkbox(ui, &mut self.new_top, "置顶", self.dark);
            });
            ui.add_space(SPACE_SM);
            ui.horizontal(|ui| {
                if button_with_icon(
                    ui,
                    icons::plus(),
                    "添加",
                    ButtonVariant::Primary,
                    ButtonSize::Sm,
                    self.dark,
                )
                .clicked()
                {
                    self.submit_new_upstream();
                }
                if styled_button_sm(ui, "取消", ButtonVariant::Tertiary, self.dark).clicked() {
                    self.show_add = false;
                }
            });
        });
    }

    /// 页脚：未保存标记 + 「保存并应用」。自带底部留白，
    /// 调用方的预算应预留 [`App::FOOTER_H`] 高度。
    pub(crate) fn footer(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        let can_save = self.dirty;
        let running = self.engine.is_running();
        let label = if running {
            "保存并应用"
        } else {
            "保存配置"
        };
        let hint = if running {
            "保存后将重启引擎，现有连接会断开"
        } else {
            "保存配置（引擎未运行，不会重启）"
        };
        ui.horizontal(|ui| {
            if self.dirty {
                status_dot(ui, Tone::Warning, self.dark);
                ui.label(
                    egui::RichText::new("有未保存修改")
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                );
            } else {
                ui.label(
                    egui::RichText::new("无未保存修改")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clicked = ui
                    .add_enabled_ui(can_save, |ui| {
                        styled_button(ui, label, ButtonVariant::Primary, self.dark)
                            .on_hover_text(hint)
                            .clicked()
                    })
                    .inner;
                if clicked {
                    self.save_and_apply();
                }
            });
        });
        ui.add_space(SPACE_MD);
    }

    /// 进入行编辑：快照该行原值为草稿（同刻关闭其它行的编辑）。
    pub(crate) fn begin_row_edit(&mut self, i: usize) {
        if let Some(u) = self.cfg.upstreams.get(i) {
            self.row_edit = Some(RowEdit::begin(i, u));
        }
    }

    /// 确认编辑：草稿写回配置并标记未保存；行号失效时静默丢弃。
    pub(crate) fn confirm_row_edit(&mut self) {
        if let Some(e) = self.row_edit.take() {
            let (i, mut draft) = e.confirm();
            normalize_creds(&mut draft.username);
            normalize_creds(&mut draft.password);
            if let Some(slot) = self.cfg.upstreams.get_mut(i) {
                *slot = draft;
                self.dirty = true;
            }
        }
    }

    /// 取消编辑：直接丢弃草稿。
    pub(crate) fn cancel_row_edit(&mut self) {
        self.row_edit = None;
    }

    fn submit_new_upstream(&mut self) {
        let name = self.new_name.trim().to_string();
        let addr = self.new_addr.trim().to_string();
        if name.is_empty() || addr.is_empty() || !addr.contains(':') {
            self.notify((
                "添加失败：名称与地址必填，地址需为 host:port".into(),
                palette(self.dark).tone(Tone::Danger).fg,
            ));
            return;
        }
        let priority = if self.new_top {
            0
        } else {
            self.cfg.upstreams.len() as i32 + 1
        };
        let mut username = Some(std::mem::take(&mut self.new_user));
        let mut password = Some(std::mem::take(&mut self.new_pass));
        normalize_creds(&mut username);
        normalize_creds(&mut password);
        self.cfg.upstreams.push(config::UpstreamConfig {
            name,
            addr,
            kind: self.new_kind,
            priority,
            username,
            password,
        });
        crate::ui::renumber_priorities(&mut self.cfg.upstreams);
        self.new_name.clear();
        self.new_addr.clear();
        self.show_add = false;
        self.dirty = true;
    }
}

/// 空凭据归一为 `None`：写盘干净，语义与引擎侧「空串视为未配置」一致。
fn normalize_creds(v: &mut Option<String>) {
    if v.as_deref().is_none_or(str::is_empty) {
        *v = None;
    }
}

/// Hero 迷你速率图：底部场色 + 品牌色折线（取最近 60 个每秒采样）。
fn draw_sparkline(
    ui: &mut egui::Ui,
    history: &std::collections::VecDeque<samples::Sample>,
    size: egui::Vec2,
    line: egui::Color32,
    bg: egui::Color32,
) {
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, bg);
    let pts = samples::sparkline_points(history, 60);
    if pts.len() >= 2 {
        let points: Vec<egui::Pos2> = pts
            .iter()
            .map(|(x, y)| {
                egui::pos2(
                    rect.left() + 2.0 + x * (rect.width() - 4.0),
                    rect.top() + 2.0 + y * (rect.height() - 4.0),
                )
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, line)));
    }
}

/// 上游行编辑状态：进入时快照原值为草稿，编辑只改草稿；
/// 确认时消费自身返回 `(行号, 草稿)` 供写回，取消直接丢弃。
pub(crate) struct RowEdit {
    pub(crate) idx: usize,
    draft: UpstreamConfig,
}

impl RowEdit {
    pub(crate) fn begin(idx: usize, original: &UpstreamConfig) -> Self {
        RowEdit {
            idx,
            draft: original.clone(),
        }
    }

    pub(crate) fn draft(&self) -> &UpstreamConfig {
        &self.draft
    }

    pub(crate) fn draft_mut(&mut self) -> &mut UpstreamConfig {
        &mut self.draft
    }

    pub(crate) fn confirm(self) -> (usize, UpstreamConfig) {
        (self.idx, self.draft)
    }
}

/// 行首状态色条语义：绿=健康、红=故障、中性=未知/无数据，测试中一律警告色。
fn row_accent(status: Option<HealthStatus>, testing: bool) -> Tone {
    if testing {
        return Tone::Warning;
    }
    match status {
        Some(HealthStatus::Up) => Tone::Success,
        Some(HealthStatus::Down) => Tone::Danger,
        Some(HealthStatus::Unknown) | None => Tone::Neutral,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RowAction {
    Up(usize),
    Down(usize),
    Del(usize),
}

#[cfg(test)]
mod tests {
    use super::super::theme::Tone;
    use super::{RowEdit, normalize_creds, row_accent};
    use proxyone_core::config::UpstreamConfig;
    use proxyone_core::engine::HealthStatus;

    fn sample() -> UpstreamConfig {
        UpstreamConfig {
            name: "a".into(),
            addr: "host:1".into(),
            kind: Default::default(),
            priority: 1,
            username: None,
            password: None,
        }
    }

    #[test]
    fn draft_edits_do_not_touch_original_until_confirm() {
        let original = sample();
        let mut edit = RowEdit::begin(0, &original);
        edit.draft_mut().name = "b".into();
        assert_eq!(original.name, "a");
        let (idx, draft) = edit.confirm();
        assert_eq!(idx, 0);
        assert_eq!(draft.name, "b");
        assert_eq!(draft.addr, "host:1");
    }

    #[test]
    fn accent_follows_status_with_testing_highest_priority() {
        assert_eq!(row_accent(Some(HealthStatus::Up), false), Tone::Success);
        assert_eq!(row_accent(Some(HealthStatus::Down), false), Tone::Danger);
        assert_eq!(
            row_accent(Some(HealthStatus::Unknown), false),
            Tone::Neutral
        );
        assert_eq!(row_accent(None, false), Tone::Neutral);
        assert_eq!(row_accent(Some(HealthStatus::Up), true), Tone::Warning);
        assert_eq!(row_accent(Some(HealthStatus::Down), true), Tone::Warning);
    }

    #[test]
    fn normalize_creds_turns_empty_into_none_and_keeps_values() {
        let mut none: Option<String> = None;
        normalize_creds(&mut none);
        assert_eq!(none, None);

        let mut empty = Some(String::new());
        normalize_creds(&mut empty);
        assert_eq!(empty, None);

        let mut value = Some("user".into());
        normalize_creds(&mut value);
        assert_eq!(value.as_deref(), Some("user"));
    }
}
