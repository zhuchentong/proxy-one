//! 统一 SVG 图标源（Lucide 风格，取自 iconify）。
//!
//! 所有图标以白色描边/填充嵌入二进制，由 `egui_extras` 的 SVG loader
//! 光栅化后再经 `Image::tint` 乘法着色；新增图标必须通过纯白栅格测试。

use eframe::egui;

macro_rules! icon_fn {
    ($name:ident, $file:literal) => {
        #[allow(dead_code)]
        pub(crate) fn $name() -> egui::ImageSource<'static> {
            egui::include_image!(concat!("../../../../assets/icons/", $file))
        }
    };
}

icon_fn!(pencil, "pencil.svg");
icon_fn!(trash, "trash-2.svg");
icon_fn!(arrow_up, "arrow-up.svg");
icon_fn!(arrow_down, "arrow-down.svg");
icon_fn!(play, "play.svg");
icon_fn!(square, "square.svg");
icon_fn!(refresh, "refresh-cw.svg");
icon_fn!(copy, "copy.svg");
icon_fn!(x, "x.svg");
icon_fn!(check, "check.svg");
icon_fn!(plus, "plus.svg");
icon_fn!(chevron_right, "chevron-right.svg");
icon_fn!(chevron_down, "chevron-down.svg");
icon_fn!(folder, "folder.svg");
icon_fn!(info, "info.svg");
icon_fn!(alert, "alert-triangle.svg");
icon_fn!(brand, "brand.svg");

#[cfg(test)]
mod tests {
    /// 纹理必须纯白：`Image::tint` 是乘法混合，`白 × tint = tint`；
    /// 若 SVG 用 `currentColor`（usvg 按 SVG 规范解析为黑），`黑 × tint = 黑`，染色失效。
    #[test]
    fn all_icons_rasterize_to_white_for_tinting() {
        let svgs: [(&str, &[u8]); 26] = [
            (
                "alert-triangle",
                include_bytes!("../../../../assets/icons/alert-triangle.svg"),
            ),
            (
                "arrow-down",
                include_bytes!("../../../../assets/icons/arrow-down.svg"),
            ),
            (
                "arrow-up",
                include_bytes!("../../../../assets/icons/arrow-up.svg"),
            ),
            (
                "brand",
                include_bytes!("../../../../assets/icons/brand.svg"),
            ),
            (
                "chart-column",
                include_bytes!("../../../../assets/icons/chart-column.svg"),
            ),
            (
                "check",
                include_bytes!("../../../../assets/icons/check.svg"),
            ),
            (
                "chevron-down",
                include_bytes!("../../../../assets/icons/chevron-down.svg"),
            ),
            (
                "chevron-right",
                include_bytes!("../../../../assets/icons/chevron-right.svg"),
            ),
            (
                "cloud",
                include_bytes!("../../../../assets/icons/cloud.svg"),
            ),
            ("copy", include_bytes!("../../../../assets/icons/copy.svg")),
            (
                "file-text",
                include_bytes!("../../../../assets/icons/file-text.svg"),
            ),
            (
                "folder",
                include_bytes!("../../../../assets/icons/folder.svg"),
            ),
            (
                "house",
                include_bytes!("../../../../assets/icons/house.svg"),
            ),
            ("info", include_bytes!("../../../../assets/icons/info.svg")),
            (
                "pencil",
                include_bytes!("../../../../assets/icons/pencil.svg"),
            ),
            ("play", include_bytes!("../../../../assets/icons/play.svg")),
            ("plus", include_bytes!("../../../../assets/icons/plus.svg")),
            (
                "refresh-cw",
                include_bytes!("../../../../assets/icons/refresh-cw.svg"),
            ),
            (
                "route",
                include_bytes!("../../../../assets/icons/route.svg"),
            ),
            (
                "settings",
                include_bytes!("../../../../assets/icons/settings.svg"),
            ),
            (
                "shield",
                include_bytes!("../../../../assets/icons/shield.svg"),
            ),
            (
                "split",
                include_bytes!("../../../../assets/icons/split.svg"),
            ),
            (
                "square",
                include_bytes!("../../../../assets/icons/square.svg"),
            ),
            (
                "sun-moon",
                include_bytes!("../../../../assets/icons/sun-moon.svg"),
            ),
            (
                "trash-2",
                include_bytes!("../../../../assets/icons/trash-2.svg"),
            ),
            ("x", include_bytes!("../../../../assets/icons/x.svg")),
        ];
        for (name, svg) in svgs {
            let img = egui_extras::image::load_svg_bytes(svg, &Default::default())
                .unwrap_or_else(|e| panic!("图标 {name} 光栅化失败: {e}"));
            let solid: Vec<_> = img.pixels.iter().filter(|c| c.a() == 255).collect();
            assert!(!solid.is_empty(), "图标 {name} 无实心像素");
            assert!(
                solid
                    .iter()
                    .all(|c| c.r() == 255 && c.g() == 255 && c.b() == 255),
                "图标 {name} 实心像素必须纯白（tint 乘法染色依赖）"
            );
        }
    }
}
