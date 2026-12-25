//! 可复用的 UI 组件：卡片、徽章、按钮、输入行、开关、弹层与页面骨架。
//!
//! 页面只组合这里的组件与 `theme` 的 token，不直接写颜色、字号、圆角与魔法间距。

use std::hash::Hash;

use eframe::egui;

use super::icons;
use super::theme::{
    CARD_PADDING, COMPACT_BREAKPOINT, CTRL_MD, CTRL_SM, FOCUS_RING_W, FORM_LABEL_W, ICON_MD,
    ICON_SM, MODAL_PADDING, RADIUS_LG, RADIUS_MD, RADIUS_SM, RADIUS_XS, SPACE_LG, SPACE_MD,
    SPACE_SM, SPACE_XS, SPACE_XXL, SPACE_XXS, SWITCH_H, SWITCH_W, SZ_BODY, SZ_CONTROL, SZ_SECTION,
    SZ_SMALL, SZ_TITLE, Tone, palette,
};
use proxyone_core::engine::{HealthStatus, LogEntry, LogLevel, Phase};

/// 卡片语义变体。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardVariant {
    Default,
    Active,
    Warning,
    Danger,
    Muted,
}

/// 圆角卡片容器；`Active` 用品牌色描边，`Warning/Danger` 用语义色描边。
pub(crate) fn card<R>(
    ui: &mut egui::Ui,
    p: &super::theme::Palette,
    variant: CardVariant,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let (fill, stroke) = match variant {
        CardVariant::Default => (p.surface, p.border),
        CardVariant::Active => (p.surface, p.accent),
        CardVariant::Warning => (p.surface, p.warning),
        CardVariant::Danger => (p.surface, p.danger),
        CardVariant::Muted => (p.surface_raised, p.border),
    };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(RADIUS_MD))
        .stroke(egui::Stroke::new(1.0, stroke))
        .inner_margin(egui::Margin::same(CARD_PADDING))
        .show(ui, add)
}

/// 语义胶囊徽章：前景与浅底由 [`Palette::tone`] 统一配对，保证对比度。
pub(crate) fn badge(ui: &mut egui::Ui, text: &str, tone: Tone, dark: bool) -> egui::Response {
    let t = palette(dark).tone(tone);
    egui::Frame::new()
        .fill(t.soft_bg)
        .stroke(egui::Stroke::new(1.0, t.border))
        .corner_radius(egui::CornerRadius::same(RADIUS_XS))
        .inner_margin(egui::Margin::symmetric(SPACE_SM as i8, SPACE_XXS as i8))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(SZ_SMALL).color(t.fg));
        })
        .response
}

/// 语义提示条（配置错误、池错误等）。
pub(crate) fn banner(ui: &mut egui::Ui, text: &str, tone: Tone, dark: bool) {
    let p = palette(dark);
    let t = p.tone(tone);
    egui::Frame::new()
        .fill(t.soft_bg)
        .stroke(egui::Stroke::new(1.0, t.border))
        .corner_radius(egui::CornerRadius::same(RADIUS_SM))
        .inner_margin(egui::Margin::same(SPACE_MD as i8))
        .show(ui, |ui| {
            ui.add(egui::Label::new(egui::RichText::new(text).size(SZ_SMALL).color(t.fg)).wrap());
        });
}

/// 状态圆点。
pub(crate) fn status_dot(ui: &mut egui::Ui, tone: Tone, dark: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), 4.5, palette(dark).tone(tone).fg);
    resp
}

/// 「圆点 + 文案」状态指示：全站唯一状态点表达，替代 RichText 字形圆点。
pub(crate) fn status_indicator(
    ui: &mut egui::Ui,
    tone: Tone,
    label: &str,
    dark: bool,
    size: f32,
) -> egui::Response {
    let p = palette(dark);
    ui.horizontal(|ui| {
        status_dot(ui, tone, dark);
        ui.label(egui::RichText::new(label).size(size).color(p.tone(tone).fg));
    })
    .response
}

/// 结构化元数据行：键值项可换行排列，替代 ` · ` 长串拼接。
pub(crate) fn meta_row(ui: &mut egui::Ui, dark: bool, items: &[(&str, String)]) {
    let p = palette(dark);
    ui.horizontal_wrapped(|ui| {
        for (idx, (label, value)) in items.iter().enumerate() {
            if value.is_empty() {
                continue;
            }
            if idx > 0 {
                ui.add_space(SPACE_SM);
            }
            ui.label(
                egui::RichText::new(*label)
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
            ui.label(egui::RichText::new(value).size(SZ_SMALL).color(p.text));
        }
    });
}

/// 按钮语义分级：Primary=主操作、Secondary=次操作（有边框）、
/// Tertiary=无边框文字操作、Danger=破坏性、DangerGhost=低权重破坏性操作。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ButtonVariant {
    Primary,
    Secondary,
    Tertiary,
    Danger,
    DangerGhost,
}

/// 按钮尺寸：Sm=24 行内/图标同行，Md=28 页脚/表单主操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ButtonSize {
    Sm,
    Md,
}

impl ButtonSize {
    fn height(self) -> f32 {
        match self {
            ButtonSize::Sm => CTRL_SM,
            ButtonSize::Md => CTRL_MD,
        }
    }
}

/// 按钮返回值：保留 `.clicked()` 与 `.on_hover_text()` 链式调用，同时支持键盘激活。
pub(crate) struct ButtonResponse {
    clicked: bool,
    resp: egui::Response,
}

impl ButtonResponse {
    pub(crate) fn clicked(&self) -> bool {
        self.clicked
    }

    pub(crate) fn on_hover_text(self, text: impl Into<egui::WidgetText>) -> Self {
        Self {
            clicked: self.clicked,
            resp: self.resp.on_hover_text(text),
        }
    }

    pub(crate) fn request_focus(&self) {
        self.resp.request_focus();
    }
}

pub(crate) fn button(
    ui: &mut egui::Ui,
    text: &str,
    variant: ButtonVariant,
    size: ButtonSize,
    dark: bool,
) -> ButtonResponse {
    button_impl(ui, text, None, variant, size, dark)
}

/// 带前置 SVG 图标的按钮：用于「添加」「测试全部」等需要强化识别的次操作。
pub(crate) fn button_with_icon(
    ui: &mut egui::Ui,
    icon: egui::ImageSource<'static>,
    text: &str,
    variant: ButtonVariant,
    size: ButtonSize,
    dark: bool,
) -> ButtonResponse {
    button_impl(ui, text, Some(icon), variant, size, dark)
}

fn button_impl(
    ui: &mut egui::Ui,
    text: &str,
    icon: Option<egui::ImageSource<'static>>,
    variant: ButtonVariant,
    size: ButtonSize,
    dark: bool,
) -> ButtonResponse {
    let p = palette(dark);
    let enabled = ui.is_enabled();
    let height = size.height();
    let font_id = egui::FontId::proportional(SZ_CONTROL);
    let text_color = if !enabled {
        p.text_muted
    } else {
        match variant {
            ButtonVariant::Primary => p.accent_fg,
            ButtonVariant::Danger => p.danger,
            ButtonVariant::DangerGhost => p.danger,
            _ => p.text,
        }
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font_id.clone(), text_color);
    let icon_w = if icon.is_some() {
        ICON_SM + SPACE_SM
    } else {
        0.0
    };
    let width = galley.size().x + icon_w + SPACE_LG * 2.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let hovered = enabled && resp.hovered();
    let active = enabled && resp.is_pointer_button_down_on();
    let (fill, stroke) = if !enabled {
        (p.hover, egui::Stroke::new(1.0, p.border))
    } else {
        match variant {
            ButtonVariant::Primary => {
                let fill = if active {
                    p.accent.gamma_multiply(0.9)
                } else {
                    p.accent
                };
                let stroke = if hovered {
                    egui::Stroke::new(1.5, p.accent_fg)
                } else {
                    egui::Stroke::NONE
                };
                (fill, stroke)
            }
            ButtonVariant::Secondary => (
                if hovered || active {
                    p.hover
                } else {
                    p.surface_raised
                },
                egui::Stroke::new(1.0, if hovered { p.border_strong } else { p.border }),
            ),
            ButtonVariant::Tertiary => (
                if hovered || active {
                    p.hover
                } else {
                    egui::Color32::TRANSPARENT
                },
                egui::Stroke::NONE,
            ),
            ButtonVariant::Danger => (
                p.danger_soft,
                egui::Stroke::new(
                    if hovered { 1.5 } else { 1.0 },
                    if hovered {
                        p.danger
                    } else {
                        p.danger.gamma_multiply(0.55)
                    },
                ),
            ),
            ButtonVariant::DangerGhost => (
                if hovered || active {
                    p.danger_soft
                } else {
                    egui::Color32::TRANSPARENT
                },
                egui::Stroke::NONE,
            ),
        }
    };
    let corner = egui::CornerRadius::same(RADIUS_SM);
    let painter = ui.painter_at(rect.expand(3.0));
    painter.rect_filled(rect, corner, fill);
    if stroke != egui::Stroke::NONE {
        painter.rect_stroke(rect, corner, stroke, egui::StrokeKind::Inside);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect.expand(FOCUS_RING_W),
            corner,
            egui::Stroke::new(FOCUS_RING_W, p.accent),
            egui::StrokeKind::Outside,
        );
    }
    let text_center = if icon.is_some() {
        rect.center() + egui::vec2(icon_w / 2.0, 0.0)
    } else {
        rect.center()
    };
    painter.text(
        text_center,
        egui::Align2::CENTER_CENTER,
        text,
        font_id,
        text_color,
    );
    if let Some(icon) = icon {
        let content_w = galley.size().x + icon_w;
        let left = rect.center().x - content_w / 2.0;
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(left + ICON_SM / 2.0, rect.center().y),
            egui::vec2(ICON_SM, ICON_SM),
        );
        egui::Image::new(icon)
            .tint(text_color)
            .paint_at(ui, icon_rect);
    }
    let mut clicked = enabled && resp.clicked();
    if enabled && resp.has_focus() {
        let key = ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
        });
        if key {
            clicked = true;
        }
    }
    ButtonResponse { clicked, resp }
}

/// 默认尺寸按钮（Md 28）。
pub(crate) fn styled_button(
    ui: &mut egui::Ui,
    text: &str,
    variant: ButtonVariant,
    dark: bool,
) -> ButtonResponse {
    button(ui, text, variant, ButtonSize::Md, dark)
}

/// 小尺寸按钮（Sm 24）。
pub(crate) fn styled_button_sm(
    ui: &mut egui::Ui,
    text: &str,
    variant: ButtonVariant,
    dark: bool,
) -> ButtonResponse {
    button(ui, text, variant, ButtonSize::Sm, dark)
}

/// SVG 图标按钮：28×28 命中区、tooltip、焦点环与键盘激活。
pub(crate) fn icon_button_svg(
    ui: &mut egui::Ui,
    icon: egui::ImageSource<'static>,
    tooltip: &str,
    tone: Tone,
    dark: bool,
) -> ButtonResponse {
    icon_button_shell(ui, tooltip, tone, dark, |ui, rect, fg| {
        egui::Image::new(icon).tint(fg).paint_at(
            ui,
            egui::Rect::from_center_size(rect.center(), egui::vec2(ICON_MD, ICON_MD)),
        );
    })
}

fn icon_button_shell(
    ui: &mut egui::Ui,
    tooltip: &str,
    tone: Tone,
    dark: bool,
    paint: impl FnOnce(&mut egui::Ui, egui::Rect, egui::Color32),
) -> ButtonResponse {
    let p = palette(dark);
    let enabled = ui.is_enabled();
    let size = egui::vec2(CTRL_MD, CTRL_MD);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let hovered = enabled && resp.hovered();
    let active = enabled && resp.is_pointer_button_down_on();
    let fg = if !enabled {
        p.text_muted
    } else {
        p.tone(tone).fg
    };
    let corner = egui::CornerRadius::same(RADIUS_XS);
    if hovered || active {
        ui.painter().rect_filled(rect, corner, p.hover);
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(FOCUS_RING_W),
            corner,
            egui::Stroke::new(FOCUS_RING_W, p.accent),
            egui::StrokeKind::Outside,
        );
    }
    paint(ui, rect, fg);
    let mut clicked = enabled && resp.clicked();
    if enabled && resp.has_focus() {
        let key = ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
        });
        if key {
            clicked = true;
        }
    }
    let resp = if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    };
    ButtonResponse { clicked, resp }
}

/// 自绘复选框：accent 填充 + 对勾图形，支持焦点环、禁用态与键盘切换。
pub(crate) fn checkbox(
    ui: &mut egui::Ui,
    checked: &mut bool,
    label: &str,
    dark: bool,
) -> egui::Response {
    let p = palette(dark);
    let enabled = ui.is_enabled();
    let font_id = egui::FontId::proportional(SZ_SMALL);
    let label_galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font_id,
        if enabled { p.text } else { p.text_muted },
    );
    let box_size = 16.0;
    let label_w = if label.is_empty() {
        0.0
    } else {
        SPACE_SM + label_galley.size().x
    };
    let size = egui::vec2(box_size + label_w, 20.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(size, sense);
    let pointer_clicked = enabled && resp.clicked();
    let key_clicked = enabled
        && resp.has_focus()
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
        });
    if pointer_clicked || key_clicked {
        *checked = !*checked;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + box_size / 2.0, rect.center().y),
            egui::vec2(box_size, box_size),
        );
        let corner = egui::CornerRadius::same(RADIUS_XS);
        let (fill, stroke) = if !enabled {
            (p.hover, p.border)
        } else if *checked {
            (p.accent, p.accent)
        } else if resp.hovered() {
            (p.hover, p.border_strong)
        } else {
            (p.field, p.border_strong)
        };
        ui.painter().rect_filled(box_rect, corner, fill);
        ui.painter().rect_stroke(
            box_rect,
            corner,
            egui::Stroke::new(1.0, stroke),
            egui::StrokeKind::Inside,
        );
        if *checked {
            let c = box_rect.center();
            let stroke = egui::Stroke::new(2.0, p.accent_fg);
            ui.painter().line_segment(
                [egui::pos2(c.x - 4.0, c.y), egui::pos2(c.x - 1.0, c.y + 3.0)],
                stroke,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(c.x - 1.0, c.y + 3.0),
                    egui::pos2(c.x + 4.5, c.y - 3.5),
                ],
                stroke,
            );
        }
        if resp.has_focus() {
            ui.painter().rect_stroke(
                box_rect.expand(FOCUS_RING_W),
                corner,
                egui::Stroke::new(FOCUS_RING_W, p.accent),
                egui::StrokeKind::Outside,
            );
        }
        if !label.is_empty() {
            ui.painter_at(rect).galley(
                egui::pos2(
                    box_rect.right() + SPACE_SM,
                    rect.center().y - label_galley.size().y / 2.0,
                ),
                label_galley,
                if enabled { p.text } else { p.text_muted },
            );
        }
    }
    resp
}

/// 极简拨动开关：聚焦时可读，支持 Enter/Space 切换。
pub(crate) fn toggle_switch(ui: &mut egui::Ui, on: &mut bool, dark: bool) -> egui::Response {
    let p = palette(dark);
    let enabled = ui.is_enabled();
    let size = egui::vec2(SWITCH_W, SWITCH_H);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(size, sense);
    let pointer_clicked = enabled && resp.clicked();
    let key_clicked = enabled
        && resp.has_focus()
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
        });
    if pointer_clicked || key_clicked {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect.expand(3.0));
        let off = if enabled { p.border_strong } else { p.border };
        let fill = if *on {
            if enabled { p.accent } else { p.border_strong }
        } else {
            off
        };
        let corner = egui::CornerRadius::same(RADIUS_MD);
        painter.rect_filled(rect, corner, fill);
        if resp.has_focus() {
            painter.rect_stroke(
                rect.expand(FOCUS_RING_W),
                corner,
                egui::Stroke::new(FOCUS_RING_W, p.accent),
                egui::StrokeKind::Outside,
            );
        }
        let knob_color = if enabled { p.surface } else { p.text_muted };
        let kx = if *on {
            rect.right() - 10.0
        } else {
            rect.left() + 10.0
        };
        painter.circle_filled(egui::pos2(kx, rect.center().y), 7.0, knob_color);
    }
    resp
}

/// 统一设置项行：标签列固定宽度、控件对齐，hint 置于控件下方；紧凑宽度下控件右对齐。
pub(crate) fn settings_row<R>(
    ui: &mut egui::Ui,
    dark: bool,
    label: &str,
    hint: &str,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let p = palette(dark);
    let label_color = p.text_muted;
    if ui.available_width() < COMPACT_BREAKPOINT {
        let r = ui
            .horizontal(|ui| {
                ui.label(egui::RichText::new(label).size(SZ_SMALL).color(label_color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add)
                    .inner
            })
            .inner;
        if !hint.is_empty() {
            ui.label(egui::RichText::new(hint).size(SZ_SMALL).color(label_color));
        }
        r
    } else {
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(FORM_LABEL_W, CTRL_MD),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(egui::RichText::new(label).size(SZ_SMALL).color(label_color));
                },
            );
            ui.vertical(|ui| {
                let r = ui.horizontal(|ui| add(ui)).inner;
                if !hint.is_empty() {
                    ui.label(egui::RichText::new(hint).size(SZ_SMALL).color(label_color));
                }
                r
            })
            .inner
        })
        .inner
    }
}

/// 设置项开关行：标题 + 右对齐开关，hint 置于控件下方。返回开关是否被切换。
pub(crate) fn switch_row(
    ui: &mut egui::Ui,
    dark: bool,
    title: &str,
    hint: &str,
    on: &mut bool,
) -> bool {
    settings_row(ui, dark, title, hint, |ui| {
        toggle_switch(ui, on, dark).changed()
    })
}

/// 可折叠区：统一 chevron SVG 与焦点样式，替代 egui 默认 CollapsingHeader。
pub(crate) fn disclosure(
    ui: &mut egui::Ui,
    dark: bool,
    id_salt: impl Hash + std::fmt::Debug,
    label: &str,
    default_open: bool,
    add: impl FnOnce(&mut egui::Ui),
) {
    let p = palette(dark);
    let id = ui.make_persistent_id(id_salt);
    let mut open = ui.data_mut(|d| *d.get_temp_mut_or_insert_with(id, || default_open));
    let enabled = ui.is_enabled();
    let font_id = egui::FontId::proportional(SZ_SMALL);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font_id,
        if enabled { p.text } else { p.text_muted },
    );
    let height = CTRL_SM;
    let width = ICON_SM + SPACE_XS + galley.size().x;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let clicked = enabled && resp.clicked();
    let key = enabled
        && resp.has_focus()
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
        });
    if clicked || key {
        open = !open;
        resp.mark_changed();
    }
    ui.data_mut(|d| d.insert_temp(id, open));
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(FOCUS_RING_W),
            egui::CornerRadius::same(RADIUS_XS),
            egui::Stroke::new(FOCUS_RING_W, p.accent),
            egui::StrokeKind::Outside,
        );
    }
    let icon = if open {
        icons::chevron_down()
    } else {
        icons::chevron_right()
    };
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + ICON_SM / 2.0, rect.center().y),
        egui::vec2(ICON_SM, ICON_SM),
    );
    let image = egui::Image::new(icon).tint(p.text_muted);
    image.paint_at(ui, icon_rect);
    ui.painter_at(rect).galley(
        egui::pos2(
            icon_rect.right() + SPACE_XS,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        if enabled { p.text } else { p.text_muted },
    );
    if open {
        ui.add_space(SPACE_XS);
        add(ui);
    }
}

/// 日志级别配色。
pub(crate) fn level_color(level: LogLevel, dark: bool) -> egui::Color32 {
    let p = palette(dark);
    match level {
        LogLevel::Info => p.tone(Tone::Neutral).fg,
        LogLevel::Ok => p.tone(Tone::Success).fg,
        LogLevel::Warn => p.tone(Tone::Warning).fg,
        LogLevel::Error => p.tone(Tone::Danger).fg,
    }
}

/// 阶段指示（语义角色 + 文案），状态卡与统计页汇总卡共用。
pub(crate) fn phase_indicator(phase: Phase) -> (Tone, &'static str) {
    match phase {
        Phase::Running => (Tone::Success, "运行中"),
        Phase::Starting | Phase::Stopping => (Tone::Warning, "启动中…"),
        Phase::BindFailed => (Tone::Danger, "端口绑定失败"),
        Phase::Stopped => (Tone::Neutral, "已停止"),
    }
}

/// 健康状态对应的语义角色（供 [`status_indicator`] 使用）。
pub(crate) fn status_tone(status: HealthStatus) -> Tone {
    match status {
        HealthStatus::Up => Tone::Success,
        HealthStatus::Down => Tone::Danger,
        HealthStatus::Unknown => Tone::Neutral,
    }
}

/// 延迟着色：<800ms success、<3000ms warning、其余 danger。
pub(crate) fn latency_color(ms: u64, dark: bool) -> egui::Color32 {
    let p = palette(dark);
    if ms < 800 {
        p.tone(Tone::Success).fg
    } else if ms < 3000 {
        p.tone(Tone::Warning).fg
    } else {
        p.tone(Tone::Danger).fg
    }
}

/// 单条日志行（等宽、级别着色、可选中），日志卡与日志页共用。
pub(crate) fn log_line(ui: &mut egui::Ui, e: &LogEntry, dark: bool) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(e.line())
                .monospace()
                .size(SZ_SMALL)
                .color(level_color(e.level, dark)),
        )
        .selectable(true),
    );
}

/// 自绘圆角细进度条（高 6px、圆角 3）：`frac ∈ [0,1]`，超出按满格处理。
pub(crate) fn rate_bar(ui: &mut egui::Ui, frac: f32, fg: egui::Color32, bg: egui::Color32) {
    let height = 6.0;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    ui.painter().rect_filled(rect, 3.0, bg);
    let frac = frac.clamp(0.0, 1.0);
    if frac > 0.0 {
        let mut fill = rect;
        fill.set_width(rect.width() * frac);
        ui.painter().rect_filled(fill, 3.0, fg);
    }
}

/// 页面标题区：窄窗时动作换行，标题/副标题/动作保持同一节奏。
pub(crate) fn page_header(
    ui: &mut egui::Ui,
    dark: bool,
    title: &str,
    subtitle: Option<&str>,
    actions: impl FnOnce(&mut egui::Ui),
) {
    let muted = palette(dark).text_muted;
    let narrow = ui.available_width() < COMPACT_BREAKPOINT;
    if narrow {
        ui.label(egui::RichText::new(title).size(SZ_TITLE).strong());
        if let Some(s) = subtitle {
            ui.label(egui::RichText::new(s).size(SZ_SMALL).color(muted));
        }
        ui.horizontal_wrapped(|ui| actions(ui));
    } else {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(title).size(SZ_TITLE).strong());
            if let Some(s) = subtitle {
                ui.add_space(SPACE_MD);
                ui.label(egui::RichText::new(s).size(SZ_SMALL).color(muted));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                actions(ui);
            });
        });
    }
}

/// 卡片内分节标题行（标题 + 副标题 + 右侧动作）：窄窗改为纵向堆叠，
/// 避免长标题/副标题与右侧动作重叠（与 [`page_header`] 的窄窗策略一致）。
pub(crate) fn section_header(
    ui: &mut egui::Ui,
    dark: bool,
    title: &str,
    subtitle: Option<&str>,
    actions: impl FnOnce(&mut egui::Ui),
) {
    let muted = palette(dark).text_muted;
    if ui.available_width() < COMPACT_BREAKPOINT {
        ui.label(egui::RichText::new(title).size(SZ_SECTION).strong());
        if let Some(s) = subtitle {
            ui.label(egui::RichText::new(s).size(SZ_SMALL).color(muted));
        }
        ui.horizontal_wrapped(|ui| {
            actions(ui);
        });
    } else {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(title).size(SZ_SECTION).strong());
            if let Some(s) = subtitle {
                ui.add_space(SPACE_SM);
                ui.label(egui::RichText::new(s).size(SZ_SMALL).color(muted));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                actions(ui);
            });
        });
    }
}

/// 页面滚动区：统一预算页脚高度与最小高度。
pub(crate) fn page_scroll(
    ui: &mut egui::Ui,
    id_salt: &str,
    footer: bool,
    min_h: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    let reserved = if footer {
        super::theme::FOOTER_H + SPACE_SM
    } else {
        0.0
    };
    let h = (ui.available_height() - reserved).max(min_h);
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink(false)
        .max_height(h)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add(ui);
        });
}

/// 空状态：标题 + 说明 + 可选动作。
pub(crate) fn empty_state(
    ui: &mut egui::Ui,
    dark: bool,
    title: &str,
    hint: Option<&str>,
    action: impl FnOnce(&mut egui::Ui),
) {
    let p = palette(dark);
    ui.add_space(SPACE_XXL);
    ui.vertical_centered(|ui| {
        ui.label(egui::RichText::new(title).size(SZ_BODY).color(p.text));
        if let Some(h) = hint {
            ui.add_space(SPACE_XS);
            ui.label(egui::RichText::new(h).size(SZ_SMALL).color(p.text_muted));
        }
        ui.add_space(SPACE_MD);
        action(ui);
    });
}

/// 表单行：宽屏为「标签 + 控件」横排，窄窗自动改为纵向。
/// 横排用 `horizontal_wrapped`：内容超出剩余宽度时自动换行（换行内容自容纳区左缘起排），
/// 不再向右溢出裁剪。
pub(crate) fn form_row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    let dark = ui.visuals().dark_mode;
    let muted = palette(dark).text_muted;
    if ui.available_width() < COMPACT_BREAKPOINT {
        ui.label(egui::RichText::new(label).size(SZ_SMALL).color(muted));
        add(ui);
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(FORM_LABEL_W, CTRL_MD),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(egui::RichText::new(label).size(SZ_SMALL).color(muted));
                },
            );
            add(ui);
        });
    }
}

/// 文本输入框：统一高度与字体。
pub(crate) fn text_input(
    ui: &mut egui::Ui,
    value: &mut String,
    width: f32,
    hint: &str,
    monospace: bool,
) -> egui::Response {
    let w = if width > 0.0 {
        width
    } else {
        ui.available_width()
    };
    let font = if monospace {
        egui::TextStyle::Monospace
    } else {
        egui::TextStyle::Body
    };
    ui.add_sized(
        [w, CTRL_MD],
        egui::TextEdit::singleline(value)
            .desired_width(w)
            .hint_text(hint)
            .font(font),
    )
}

/// 密码输入框：字符以 ● 遮蔽，其余样式与 [`text_input`] 一致。
pub(crate) fn text_input_secret(
    ui: &mut egui::Ui,
    value: &mut String,
    width: f32,
    hint: &str,
) -> egui::Response {
    let w = if width > 0.0 {
        width
    } else {
        ui.available_width()
    };
    ui.add_sized(
        [w, CTRL_MD],
        egui::TextEdit::singleline(value)
            .desired_width(w)
            .hint_text(hint)
            .password(true),
    )
}

/// 数值输入框：统一高度。
pub(crate) fn number_input<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    value: &mut T,
    width: f32,
    range: std::ops::RangeInclusive<T>,
    suffix: &str,
) -> egui::Response {
    ui.add_sized(
        [width, CTRL_MD],
        egui::DragValue::new(value).range(range).suffix(suffix),
    )
}

/// 下拉选择框包装。
pub(crate) fn select_input(
    ui: &mut egui::Ui,
    id_salt: impl Hash + std::fmt::Debug,
    selected: &str,
    width: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected)
        .width(width)
        .show_ui(ui, add);
}

/// 统一弹层 frame：surface 底、border 描边、LG 圆角、MODAL_PADDING 内边距。
pub(crate) fn modal_frame(dark: bool) -> egui::Frame {
    let p = palette(dark);
    egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0, p.border))
        .corner_radius(egui::CornerRadius::same(RADIUS_LG))
        .inner_margin(egui::Margin::same(MODAL_PADDING))
}
