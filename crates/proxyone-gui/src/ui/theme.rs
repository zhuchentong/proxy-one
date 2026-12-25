//! 主题：明暗两套语义色板、字体/间距/圆角 token、egui Visuals 定制与中文字体加载。
//!
//! 除本文件与 `widgets.rs`（组件实现）外，页面代码不得直接书写颜色值、字号、
//! 圆角或魔法间距——统一经 [`Palette`]、[`Tone`] 与下方 token 常量消费。

use std::sync::Arc;

use eframe::egui;

/// 语义色角色：页面只表达「这是什么语义」，具体色值由 [`Palette::tone`] 决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
    Info,
}

/// 单个语义角色的前景色、浅底色与描边色。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ToneColors {
    pub fg: egui::Color32,
    pub soft_bg: egui::Color32,
    pub border: egui::Color32,
}

/// 字号刻度：全 UI 只使用这几档，保证节奏一致。
pub(crate) const SZ_SMALL: f32 = 12.0;
pub(crate) const SZ_BODY: f32 = 13.0;
pub(crate) const SZ_SECTION: f32 = 13.5;
pub(crate) const SZ_TITLE: f32 = 16.0;
/// 统计页大数字专用档。
pub(crate) const SZ_NUM: f32 = 20.0;
/// 连接失败页等空状态大标题。
pub(crate) const SZ_HERO: f32 = 22.0;
/// 按钮/控件文字专用档。
pub(crate) const SZ_CONTROL: f32 = 12.5;

/// 间距刻度（px）。
pub(crate) const SPACE_XXS: f32 = 2.0;
pub(crate) const SPACE_XS: f32 = 4.0;
pub(crate) const SPACE_SM: f32 = 6.0;
pub(crate) const SPACE_MD: f32 = 8.0;
pub(crate) const SPACE_LG: f32 = 12.0;
pub(crate) const SPACE_XL: f32 = 16.0;
pub(crate) const SPACE_XXL: f32 = 24.0;

/// 圆角刻度（px）：控件内元素 → 输入/按钮 → 卡片 → 弹层。
pub(crate) const RADIUS_XS: u8 = 6;
pub(crate) const RADIUS_SM: u8 = 8;
pub(crate) const RADIUS_MD: u8 = 10;
pub(crate) const RADIUS_LG: u8 = 12;

/// 控件高度刻度（px）：与图标钮同行用 Sm，表单/主操作默认用 Md。
pub(crate) const CTRL_SM: f32 = 24.0;
pub(crate) const CTRL_MD: f32 = 28.0;

/// 卡片内边距（px）。
pub(crate) const CARD_PADDING: i8 = 10;
/// 页面内容区外边距（px）。
pub(crate) const PAGE_PADDING: i8 = 10;
/// 弹层内边距（px）。
pub(crate) const MODAL_PADDING: i8 = 16;
/// 内容区最大宽度（px）。
pub(crate) const CONTENT_MAX: f32 = 820.0;
/// 页脚预算高度：按钮 Md 28 + 底部留白 8 + 富余 2。
pub(crate) const FOOTER_H: f32 = 38.0;
/// 弹层宽度档（px）。
pub(crate) const DIALOG_SM: f32 = 440.0;
pub(crate) const DIALOG_MD: f32 = 520.0;
/// 响应式断点：低于此宽度表单改为纵向、头部动作换行。
pub(crate) const COMPACT_BREAKPOINT: f32 = 460.0;
/// 统计指标 4 列阈值：低于此宽度时 2×2 排列。
pub(crate) const STAT_4COL_MIN: f32 = 560.0;

/// 图标尺寸（px）。
pub(crate) const ICON_SM: f32 = 14.0;
pub(crate) const ICON_MD: f32 = 18.0;
/// 表单标签列宽（px）。
pub(crate) const FORM_LABEL_W: f32 = 96.0;
/// 拨动开关尺寸（px）。
pub(crate) const SWITCH_W: f32 = 36.0;
pub(crate) const SWITCH_H: f32 = 20.0;
/// 键盘焦点环宽度（px）。
pub(crate) const FOCUS_RING_W: f32 = 2.0;

/// 明暗两套语义色板。
pub(crate) struct Palette {
    pub bg: egui::Color32,
    /// 侧边导航栏底色：与内容区形成一档层次
    pub rail: egui::Color32,
    pub surface: egui::Color32,
    pub surface_raised: egui::Color32,
    pub border: egui::Color32,
    pub border_strong: egui::Color32,
    pub field: egui::Color32,
    pub text: egui::Color32,
    pub text_muted: egui::Color32,
    pub accent: egui::Color32,
    pub accent_fg: egui::Color32,
    pub accent_soft: egui::Color32,
    pub success: egui::Color32,
    pub warning: egui::Color32,
    pub danger: egui::Color32,
    pub info: egui::Color32,
    pub success_soft: egui::Color32,
    pub warning_soft: egui::Color32,
    pub danger_soft: egui::Color32,
    pub info_soft: egui::Color32,
    pub neutral_soft: egui::Color32,
    pub hover: egui::Color32,
    pub overlay: egui::Color32,
}

impl Palette {
    pub(crate) fn tone(&self, tone: Tone) -> ToneColors {
        let (fg, soft_bg) = match tone {
            Tone::Neutral => (self.text_muted, self.neutral_soft),
            Tone::Accent => (self.accent, self.accent_soft),
            Tone::Success => (self.success, self.success_soft),
            Tone::Warning => (self.warning, self.warning_soft),
            Tone::Danger => (self.danger, self.danger_soft),
            Tone::Info => (self.info, self.info_soft),
        };
        ToneColors {
            fg,
            soft_bg,
            border: fg.gamma_multiply(0.55),
        }
    }
}

/// 明暗色板定义：所有裸色值只允许出现在本文件。
pub(crate) fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: egui::Color32::from_rgb(0x15, 0x16, 0x1a),
            rail: egui::Color32::from_rgb(0x10, 0x11, 0x14),
            surface: egui::Color32::from_rgb(0x1f, 0x21, 0x26),
            surface_raised: egui::Color32::from_rgb(0x26, 0x29, 0x30),
            border: egui::Color32::from_rgb(0x2c, 0x2f, 0x36),
            border_strong: egui::Color32::from_rgb(0x3d, 0x42, 0x4c),
            field: egui::Color32::from_rgb(0x17, 0x18, 0x1d),
            text: egui::Color32::from_rgb(0xe8, 0xea, 0xed),
            text_muted: egui::Color32::from_rgb(0xa0, 0xa7, 0xb2),
            accent: egui::Color32::from_rgb(0x4a, 0xde, 0x80),
            accent_fg: egui::Color32::from_rgb(0x05, 0x2e, 0x16),
            accent_soft: egui::Color32::from_rgb(0x14, 0x33, 0x22),
            success: egui::Color32::from_rgb(0x4a, 0xde, 0x80),
            warning: egui::Color32::from_rgb(0xfb, 0xbf, 0x24),
            danger: egui::Color32::from_rgb(0xf8, 0x71, 0x71),
            info: egui::Color32::from_rgb(0x60, 0xa5, 0xfa),
            success_soft: egui::Color32::from_rgb(0x14, 0x33, 0x22),
            warning_soft: egui::Color32::from_rgb(0x3a, 0x2c, 0x10),
            danger_soft: egui::Color32::from_rgb(0x3a, 0x1b, 0x1b),
            info_soft: egui::Color32::from_rgb(0x18, 0x2b, 0x44),
            neutral_soft: egui::Color32::from_rgb(0x2a, 0x2d, 0x34),
            hover: egui::Color32::from_rgb(0x2a, 0x2d, 0x34),
            overlay: egui::Color32::from_black_alpha(150),
        }
    } else {
        Palette {
            bg: egui::Color32::from_rgb(0xf2, 0xf4, 0xf7),
            rail: egui::Color32::from_rgb(0xe9, 0xed, 0xf2),
            surface: egui::Color32::WHITE,
            surface_raised: egui::Color32::from_rgb(0xf8, 0xfa, 0xfc),
            border: egui::Color32::from_rgb(0xe2, 0xe6, 0xeb),
            border_strong: egui::Color32::from_rgb(0xc5, 0xcc, 0xd6),
            field: egui::Color32::from_rgb(0xf6, 0xf7, 0xf9),
            text: egui::Color32::from_rgb(0x1b, 0x1f, 0x24),
            text_muted: egui::Color32::from_rgb(0x5b, 0x64, 0x72),
            accent: egui::Color32::from_rgb(0x15, 0x80, 0x3d),
            accent_fg: egui::Color32::WHITE,
            accent_soft: egui::Color32::from_rgb(0xdc, 0xfc, 0xe7),
            success: egui::Color32::from_rgb(0x15, 0x80, 0x3d),
            warning: egui::Color32::from_rgb(0xb4, 0x53, 0x09),
            danger: egui::Color32::from_rgb(0xb9, 0x1c, 0x1c),
            info: egui::Color32::from_rgb(0x1d, 0x4e, 0xd8),
            success_soft: egui::Color32::from_rgb(0xdc, 0xfc, 0xe7),
            warning_soft: egui::Color32::from_rgb(0xfe, 0xf3, 0xc7),
            danger_soft: egui::Color32::from_rgb(0xfe, 0xe2, 0xe2),
            info_soft: egui::Color32::from_rgb(0xdb, 0xea, 0xfe),
            neutral_soft: egui::Color32::from_rgb(0xe8, 0xed, 0xf3),
            hover: egui::Color32::from_rgb(0xec, 0xf0, 0xf5),
            overlay: egui::Color32::from_black_alpha(90),
        }
    }
}

/// 热力图 5 档蓝色阶：`[底格, L1, L2, L3, L4]`。
///
/// 历史格颜色以当前参考峰值每帧重算：峰值创新高时整图颜色平滑重缩放，
/// 不做入样时定格。
pub(crate) fn heat_scale(dark: bool) -> [egui::Color32; 5] {
    if dark {
        [
            egui::Color32::from_rgb(0x23, 0x26, 0x2c),
            egui::Color32::from_rgb(0x1e, 0x3a, 0x5f),
            egui::Color32::from_rgb(0x2f, 0x6b, 0xab),
            egui::Color32::from_rgb(0x4a, 0x9c, 0xe8),
            egui::Color32::from_rgb(0x7c, 0xc4, 0xff),
        ]
    } else {
        [
            egui::Color32::from_rgb(0xee, 0xf0, 0xf3),
            egui::Color32::from_rgb(0xcf, 0xe3, 0xf7),
            egui::Color32::from_rgb(0x9c, 0xc7, 0xef),
            egui::Color32::from_rgb(0x5d, 0xa4, 0xe4),
            egui::Color32::from_rgb(0x2f, 0x7f, 0xd1),
        ]
    }
}

/// 应用明/暗主题（基于 egui 内置 Visuals 微调背景、文本与选中色）。
pub fn apply_theme(ctx: &egui::Context, dark: bool) {
    let p = palette(dark);
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = egui::Stroke::new(1.0, p.border);
    v.extreme_bg_color = p.field;
    v.text_edit_bg_color = Some(p.field);
    v.code_bg_color = p.field;
    // 表格斑马纹（TableBuilder striped）与外层卡片一致的浅底
    v.faint_bg_color = p.surface_raised;
    v.override_text_color = Some(p.text);
    v.widgets.noninteractive.bg_fill = p.surface;
    v.widgets.noninteractive.weak_bg_fill = p.surface;
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text);
    v.widgets.inactive.weak_bg_fill = p.hover;
    v.widgets.inactive.bg_fill = p.hover;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.border);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, p.text);
    v.widgets.hovered.weak_bg_fill = p.hover;
    v.widgets.hovered.bg_fill = p.surface_raised;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.border_strong);
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, p.text);
    v.widgets.active.weak_bg_fill = p.hover;
    v.widgets.active.bg_fill = p.surface_raised;
    v.widgets.active.bg_stroke = egui::Stroke::new(1.0, p.accent);
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0, p.text);
    v.selection.bg_fill = p.accent_soft;
    v.selection.stroke = egui::Stroke::new(1.0, p.accent);
    // 统一控件圆角与细滚动条
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(RADIUS_XS);
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(RADIUS_XS);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(RADIUS_XS);
    v.widgets.active.corner_radius = egui::CornerRadius::same(RADIUS_XS);
    ctx.set_visuals(v);
    ctx.all_styles_mut(|style| {
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(SZ_BODY));
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::proportional(SZ_CONTROL),
        );
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(SZ_SMALL));
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::proportional(SZ_TITLE),
        );
        style.text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace(SZ_CONTROL),
        );
        style.spacing.item_spacing = egui::vec2(SPACE_MD, SPACE_SM);
        style.spacing.button_padding = egui::vec2(SPACE_LG, SPACE_SM);
        style.spacing.scroll.bar_width = 6.0;
        style.spacing.scroll.bar_inner_margin = 4.0;
        style.spacing.scroll.bar_outer_margin = 2.0;
    });
}

/// 加载中文字体（按平台探测常见 CJK 字体路径），避免默认字体下的豆腐块。
///
/// ttc 集合需指定「简体 SC face」索引：解析器默认只读 ttc 的第一个
/// face，而 NotoSansCJK-*.ttc 的 face 0 是日文 JP 变体（0=JP, 1=KR,
/// 2=SC），日式字形会让部分汉字显示异常（如「复」明显偏窄）。
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates: [(&str, u32); 6] = [
        (r"C:\Windows\Fonts\msyh.ttc", 0),
        (r"C:\Windows\Fonts\simhei.ttf", 0),
        (r"C:\Windows\Fonts\simsun.ttc", 0),
        ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
        ("/usr/share/fonts/noto-cjk/NotoSansCJKsc-Regular.otf", 0),
        (
            "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
            0,
        ),
    ];
    for (path, index) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut font_data = egui::FontData::from_owned(bytes);
            font_data.index = index;
            fonts
                .font_data
                .insert("cjk".to_owned(), Arc::new(font_data));
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("cjk".to_owned());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(v: u8) -> f32 {
        let c = v as f32 / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance(c: egui::Color32) -> f32 {
        0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
    }

    fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
        let (l1, l2) = (luminance(a), luminance(b));
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    #[test]
    fn accent_and_tone_contrast_are_accessible() {
        for dark in [true, false] {
            let p = palette(dark);
            assert!(
                contrast(p.accent, p.accent_fg) >= 4.5,
                "theme dark={dark} primary button contrast {}",
                contrast(p.accent, p.accent_fg)
            );
            for bg in [p.bg, p.surface] {
                assert!(
                    contrast(p.accent, bg) >= 3.0,
                    "theme dark={dark} focus ring contrast {}",
                    contrast(p.accent, bg)
                );
            }
            for tone in [
                Tone::Neutral,
                Tone::Accent,
                Tone::Success,
                Tone::Warning,
                Tone::Danger,
                Tone::Info,
            ] {
                let t = p.tone(tone);
                assert!(
                    contrast(t.fg, t.soft_bg) >= 4.5,
                    "theme dark={dark} tone={tone:?} contrast {}",
                    contrast(t.fg, t.soft_bg)
                );
            }
        }
    }

    #[test]
    fn palette_exposes_distinct_surfaces() {
        for dark in [true, false] {
            let p = palette(dark);
            assert_ne!(p.bg, p.surface);
            assert_ne!(p.surface, p.surface_raised);
            assert_ne!(p.text, p.text_muted);
        }
    }
}
