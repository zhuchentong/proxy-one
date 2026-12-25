//! 侧边导航栏：页面切换、主题切换与 SVG 矢量图标（Lucide 风格，取自 iconify）。
//!
//! 图标以 SVG 源码嵌入二进制（`include_image!`），由 `egui_extras` 的
//! `SvgImage` loader 按显示尺寸光栅化，高分屏清晰；`Image::tint` 乘法混合
//! 完成主题着色（Lucide 源为 `stroke="currentColor"` → 黑色 → 染任意色）。

use eframe::egui;

use super::theme::{FOCUS_RING_W, ICON_MD, RADIUS_SM, SPACE_LG, palette};
use super::{App, Page, icons};

/// 52px 窄条侧栏：品牌点 + 导航 + 底部主题切换。
pub(crate) fn side_panel(app: &mut App, ui: &mut egui::Ui) {
    let p = palette(app.dark);
    egui::Panel::left("nav")
        .exact_size(52.0)
        .resizable(false)
        .frame(egui::Frame::new().fill(p.rail))
        .show(ui, |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                ui.add_space(SPACE_LG);
                // 品牌标记（SVG 标记，tint 品牌色）
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(36.0, 22.0), egui::Sense::hover());
                let brand = egui::Image::new(icons::brand()).tint(p.accent);
                brand.paint_at(
                    ui,
                    egui::Rect::from_center_size(rect.center(), egui::vec2(20.0, 20.0)),
                );
                ui.add_space(SPACE_LG);
                for (page, tip) in Page::NAV {
                    if nav_button(ui, app.page == page, tip, app.dark, page_icon(page)) {
                        app.page = page;
                    }
                }
                // 底部主题切换：bottom_up 布局吃掉剩余空间，把按钮推到底
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    ui.add_space(SPACE_LG);
                    let tip = if app.dark {
                        "切换到浅色主题"
                    } else {
                        "切换到深色主题"
                    };
                    if nav_button(ui, false, tip, app.dark, theme_icon()) {
                        app.toggle_theme(ui.ctx());
                    }
                });
            });
        });
}

/// 页面导航图标（Lucide 线性风格，编译期嵌入二进制）。
fn page_icon(page: Page) -> egui::ImageSource<'static> {
    match page {
        Page::Main => egui::include_image!("../../../../assets/icons/house.svg"),
        Page::Rules => egui::include_image!("../../../../assets/icons/route.svg"),
        Page::Split => egui::include_image!("../../../../assets/icons/split.svg"),
        Page::Tun => egui::include_image!("../../../../assets/icons/shield.svg"),
        Page::CfPool => egui::include_image!("../../../../assets/icons/cloud.svg"),
        Page::Stats => egui::include_image!("../../../../assets/icons/chart-column.svg"),
        Page::Logs => egui::include_image!("../../../../assets/icons/file-text.svg"),
        Page::Settings => egui::include_image!("../../../../assets/icons/settings.svg"),
    }
}

/// 主题切换图标：半日半月的合成图标。
fn theme_icon() -> egui::ImageSource<'static> {
    egui::include_image!("../../../../assets/icons/sun-moon.svg")
}

/// 方形导航钮：36×36 命中区域，选中/悬停有圆角底，图标按状态着色；
/// 支持焦点环与 Enter/Space 激活。
fn nav_button(
    ui: &mut egui::Ui,
    selected: bool,
    tooltip: &str,
    dark: bool,
    icon: egui::ImageSource,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::click());
    let p = palette(dark);
    let corner = egui::CornerRadius::same(RADIUS_SM);
    if selected {
        ui.painter().rect_filled(rect, corner, p.accent_soft);
        // 左侧选中指示条
        let bar = egui::Rect::from_min_size(
            rect.left_top() + egui::vec2(0.0, 8.0),
            egui::vec2(3.0, rect.height() - 16.0),
        );
        ui.painter().rect_filled(bar, 1.5, p.accent);
    } else if resp.hovered() {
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
    let color = if selected {
        p.accent
    } else if resp.hovered() {
        p.text
    } else {
        p.text_muted
    };
    let image = egui::Image::new(icon).tint(color);
    image.paint_at(
        ui,
        egui::Rect::from_center_size(rect.center(), egui::vec2(ICON_MD, ICON_MD)),
    );
    let key = resp.has_focus()
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
        });
    let clicked = resp.clicked() || key;
    if !tooltip.is_empty() {
        resp.on_hover_text(tooltip);
    }
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 纹理必须纯白：`Image::tint` 是乘法混合，`白 × tint = tint`；
    /// 若 SVG 用 `currentColor`（usvg 按 SVG 规范解析为黑），`黑 × tint = 黑`，染色失效。
    #[test]
    fn icons_rasterize_to_white_for_tinting() {
        let svgs: [&[u8]; 9] = [
            include_bytes!("../../../../assets/icons/house.svg"),
            include_bytes!("../../../../assets/icons/route.svg"),
            include_bytes!("../../../../assets/icons/split.svg"),
            include_bytes!("../../../../assets/icons/shield.svg"),
            include_bytes!("../../../../assets/icons/cloud.svg"),
            include_bytes!("../../../../assets/icons/chart-column.svg"),
            include_bytes!("../../../../assets/icons/file-text.svg"),
            include_bytes!("../../../../assets/icons/settings.svg"),
            include_bytes!("../../../../assets/icons/sun-moon.svg"),
        ];
        for (i, svg) in svgs.iter().enumerate() {
            let img = egui_extras::image::load_svg_bytes(svg, &Default::default())
                .unwrap_or_else(|e| panic!("图标 {i} 光栅化失败: {e}"));
            let solid: Vec<_> = img.pixels.iter().filter(|c| c.a() == 255).collect();
            assert!(!solid.is_empty(), "图标 {i} 无实心像素");
            assert!(
                solid
                    .iter()
                    .all(|c| c.r() == 255 && c.g() == 255 && c.b() == 255),
                "图标 {i} 实心像素必须纯白（tint 乘法染色依赖）"
            );
        }
    }

    /// 每个页面都能解析出一个图标源（路径资源存在性在编译期已保证）。
    #[test]
    fn every_page_has_an_icon_source() {
        for (page, _) in Page::NAV {
            match page_icon(page) {
                egui::ImageSource::Bytes { .. } => {}
                _ => panic!("页面图标应为嵌入字节源"),
            }
        }
        assert!(matches!(theme_icon(), egui::ImageSource::Bytes { .. }));
    }
}
