//! 可复用的 UI 组件：卡片、徽章、按钮、输入行、开关、弹层与页面骨架。
//!
//! 页面只组合这里的组件与 `theme` 的 token，不直接写颜色、字号、圆角与魔法间距。

use std::hash::Hash;

use eframe::egui;

use super::theme::{
    CARD_PADDING, CTRL_MD, CTRL_SM, MODAL_PADDING, NARROW_BREAKPOINT, RADIUS_LG, RADIUS_MD,
    RADIUS_SM, RADIUS_XS, SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXL, SPACE_XXS, SZ_BODY,
    SZ_CAPTION, SZ_SECTION, SZ_SMALL, SZ_TITLE, Tone, palette,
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
            ui.label(egui::RichText::new(text).size(SZ_CAPTION).color(t.fg));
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
    let p = palette(dark);
    let enabled = ui.is_enabled();
    let height = size.height();
    let font_id = egui::FontId::proportional(12.5);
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
    let width = galley.size().x + SPACE_LG * 2.0;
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
            rect.expand(2.0),
            corner,
            egui::Stroke::new(2.0, p.info),
            egui::StrokeKind::Outside,
        );
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        font_id,
        text_color,
    );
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

/// 图标/行内操作按钮：28×28 命中区域，悬停淡底，支持焦点环与键盘激活。
pub(crate) fn icon_button(
    ui: &mut egui::Ui,
    glyph: &str,
    tooltip: &str,
    tone: Tone,
    dark: bool,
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
    let painter = ui.painter_at(rect.expand(3.0));
    let corner = egui::CornerRadius::same(RADIUS_XS);
    if hovered || active {
        painter.rect_filled(rect, corner, p.hover);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect.expand(2.0),
            corner,
            egui::Stroke::new(2.0, p.info),
            egui::StrokeKind::Outside,
        );
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(14.0),
        fg,
    );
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

/// 极简拨动开关：聚焦时可读，支持 Enter/Space 切换。
pub(crate) fn toggle_switch(ui: &mut egui::Ui, on: &mut bool, dark: bool) -> egui::Response {
    let p = palette(dark);
    let enabled = ui.is_enabled();
    let size = egui::vec2(36.0, 20.0);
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
                rect.expand(2.0),
                corner,
                egui::Stroke::new(2.0, p.info),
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

/// 设置项开关行：标题 + 拨动开关 + 弱化说明。返回开关是否被切换。
pub(crate) fn switch_row(
    ui: &mut egui::Ui,
    dark: bool,
    title: &str,
    hint: &str,
    on: &mut bool,
) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(title).size(SZ_BODY));
        let r = toggle_switch(ui, on, dark);
        changed = r.changed();
        ui.label(
            egui::RichText::new(hint)
                .size(SZ_CAPTION)
                .color(palette(dark).text_muted),
        );
    });
    changed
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

/// 健康状态指示（圆点字形 + 语义角色），上游卡与统计页共用。
pub(crate) fn status_glyph(status: HealthStatus) -> (&'static str, Tone) {
    match status {
        HealthStatus::Up => ("●", Tone::Success),
        HealthStatus::Down => ("●", Tone::Danger),
        HealthStatus::Unknown => ("○", Tone::Neutral),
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
                .size(SZ_CAPTION)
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
    let narrow = ui.available_width() < NARROW_BREAKPOINT;
    if narrow {
        ui.label(egui::RichText::new(title).size(SZ_TITLE).strong());
        if let Some(s) = subtitle {
            ui.label(egui::RichText::new(s).size(SZ_CAPTION).color(muted));
        }
        ui.horizontal_wrapped(|ui| actions(ui));
    } else {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(title).size(SZ_TITLE).strong());
            if let Some(s) = subtitle {
                ui.add_space(SPACE_MD);
                ui.label(egui::RichText::new(s).size(SZ_CAPTION).color(muted));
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
    if ui.available_width() < NARROW_BREAKPOINT {
        ui.label(egui::RichText::new(title).size(SZ_SECTION).strong());
        if let Some(s) = subtitle {
            ui.label(egui::RichText::new(s).size(SZ_CAPTION).color(muted));
        }
        ui.horizontal_wrapped(|ui| {
            actions(ui);
        });
    } else {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(title).size(SZ_SECTION).strong());
            if let Some(s) = subtitle {
                ui.add_space(SPACE_SM);
                ui.label(egui::RichText::new(s).size(SZ_CAPTION).color(muted));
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
    if ui.available_width() < NARROW_BREAKPOINT {
        ui.label(egui::RichText::new(label).size(SZ_SMALL).color(muted));
        add(ui);
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(96.0, CTRL_MD),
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
