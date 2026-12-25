//! 独立「自动分流」页：启用开关、更新间隔、自定义数据源与数据状态。

use eframe::egui;

use super::App;
use super::icons;
use super::theme::{SPACE_MD, SPACE_SM, SPACE_XS, SZ_SMALL, Tone, palette};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, badge, banner, button_with_icon, card, disclosure,
    form_row, number_input, page_header, page_scroll, section_header, switch_row, text_input,
};
use proxyone_protocol::SplitStatusWire;

fn split_badge(status: &SplitStatusWire) -> (&'static str, Tone) {
    if status.updating {
        return ("更新中…", Tone::Accent);
    }
    if !status.enabled {
        return ("未启用", Tone::Neutral);
    }
    let loaded = [
        status.gfwlist_loaded,
        status.geosite_loaded,
        status.geoip_loaded,
    ]
    .into_iter()
    .filter(|v| *v)
    .count();
    match loaded {
        3 => ("已加载", Tone::Success),
        0 => ("缺少数据", Tone::Warning),
        _ => ("部分加载", Tone::Warning),
    }
}

fn format_unix_local(ts: u64) -> String {
    i64::try_from(ts)
        .ok()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| ts.to_string())
}

impl App {
    pub(crate) fn split_view(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.page = super::Page::Main;
        }

        page_header(
            ui,
            self.dark,
            "自动分流",
            Some("gfwlist + GeoData 自动判定国内直连、非国内代理"),
            |_| {},
        );
        ui.add_space(SPACE_SM);
        self.error_banner(ui);
        page_scroll(ui, "split", true, 120.0, |ui| {
            self.split_card(ui, &p);
            ui.add_space(SPACE_MD);
            ui.label(
                egui::RichText::new(
                    "判定顺序：转发规则 → 自动分流（启用时）→ 上游优先级链；修改后需通过底部保存按钮应用。",
                )
                .size(SZ_SMALL)
                .color(p.text_muted),
            );
        });
    }

    fn split_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        let read_only = !self.engine.is_remote();
        let pending = self.cfg.split_routing != self.persisted_cfg.split_routing;
        let status = self.split_status.clone().unwrap_or_default();
        let (badge_label, badge_tone) = split_badge(&status);
        let mut trigger_update = false;
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(
                ui,
                self.dark,
                "分流配置",
                Some("手动规则优先；数据缺失时跳过对应层"),
                |ui| {
                    badge(ui, badge_label, badge_tone, self.dark);
                    if pending {
                        badge(ui, "待保存", Tone::Warning, self.dark);
                    }
                },
            );
            ui.add_space(SPACE_SM);
            if read_only {
                banner(
                    ui,
                    "当前为本地回退模式，自动分流配置与数据更新需要后台服务模式；以下仅展示已加载状态。",
                    Tone::Warning,
                    self.dark,
                );
                ui.add_space(SPACE_SM);
            }
            if let Some(err) = self.split_error.clone() {
                banner(ui, &err, Tone::Danger, self.dark);
                ui.add_space(SPACE_SM);
            }
            ui.add_enabled_ui(!read_only, |ui| {
                let mut enabled = self.cfg.split_routing.enabled;
                if switch_row(
                    ui,
                    self.dark,
                    "启用自动分流",
                    "国内直连、非国内代理；手动规则优先",
                    &mut enabled,
                ) {
                    self.cfg.split_routing.enabled = enabled;
                    self.split_error = None;
                    self.dirty = true;
                }
                ui.add_space(SPACE_XS);
                let mut auto_update = self.cfg.split_routing.auto_update;
                if switch_row(
                    ui,
                    self.dark,
                    "自动更新数据",
                    "按间隔自动更新 gfwlist 与 GeoData",
                    &mut auto_update,
                ) {
                    self.cfg.split_routing.auto_update = auto_update;
                    self.split_error = None;
                    self.dirty = true;
                }
                ui.add_space(SPACE_XS);
                form_row(ui, "更新间隔", |ui| {
                    if number_input(
                        ui,
                        &mut self.cfg.split_routing.update_interval_hours,
                        72.0,
                        1..=720,
                        "小时",
                    )
                    .changed()
                    {
                        self.split_error = None;
                        self.dirty = true;
                    }
                });
                ui.add_space(SPACE_XS);
                disclosure(
                    ui,
                    self.dark,
                    "split-mirrors",
                    "自定义数据源",
                    false,
                    |ui| {
                        ui.label(
                            egui::RichText::new("留空使用内置源；仅接受 https:// 地址")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                        ui.add_space(SPACE_XS);
                        let w = ui.available_width().max(120.0);
                        let mut gfw = self
                            .cfg
                            .split_routing
                            .gfwlist_url
                            .clone()
                            .unwrap_or_default();
                        if text_input(
                            ui,
                            &mut gfw,
                            w,
                            "gfwlist 地址：https://...（留空使用内置源）",
                            true,
                        )
                        .changed()
                        {
                            self.cfg.split_routing.gfwlist_url = (!gfw.is_empty()).then_some(gfw);
                            self.split_error = None;
                            self.dirty = true;
                        }
                        let mut country = self
                            .cfg
                            .split_routing
                            .country_mmdb_url
                            .clone()
                            .unwrap_or_default();
                        if text_input(
                            ui,
                            &mut country,
                            w,
                            "Country.mmdb 地址：https://...（留空使用内置源）",
                            true,
                        )
                        .changed()
                        {
                            self.cfg.split_routing.country_mmdb_url =
                                (!country.is_empty()).then_some(country);
                            self.split_error = None;
                            self.dirty = true;
                        }
                        let mut geosite = self
                            .cfg
                            .split_routing
                            .geosite_url
                            .clone()
                            .unwrap_or_default();
                        if text_input(
                            ui,
                            &mut geosite,
                            w,
                            "geosite.dat 地址：https://...（留空使用内置源）",
                            true,
                        )
                        .changed()
                        {
                            self.cfg.split_routing.geosite_url =
                                (!geosite.is_empty()).then_some(geosite);
                            self.split_error = None;
                            self.dirty = true;
                        }
                    },
                );
            });
            ui.add_space(SPACE_MD);
            let loaded_count = [
                status.gfwlist_loaded,
                status.geosite_loaded,
                status.geoip_loaded,
            ]
            .into_iter()
            .filter(|v| *v)
            .count();
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("数据状态")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                if status.enabled && loaded_count == 3 {
                    badge(ui, "全部就绪", Tone::Success, self.dark);
                } else if status.enabled && loaded_count == 0 {
                    badge(ui, "等待数据", Tone::Warning, self.dark);
                }
            });
            ui.add_space(SPACE_XS);
            let data_line = |ui: &mut egui::Ui, label: &str, loaded: bool, detail: String| {
                ui.label(
                    egui::RichText::new(if loaded {
                        format!("{label}：已加载 {detail}")
                    } else {
                        format!("{label}：未加载")
                    })
                    .size(SZ_SMALL)
                    .color(if loaded {
                        p.tone(Tone::Success).fg
                    } else {
                        p.text_muted
                    }),
                );
            };
            data_line(
                ui,
                "gfwlist",
                status.gfwlist_loaded,
                format!("{} 条", status.gfwlist_entries),
            );
            data_line(
                ui,
                "GeoSite",
                status.geosite_loaded,
                format!("{} 条", status.geosite_entries),
            );
            data_line(ui, "GeoIP", status.geoip_loaded, String::new());
            ui.label(
                egui::RichText::new(match status.last_update {
                    Some(ts) => format!("最近更新：{}", format_unix_local(ts)),
                    None => "最近更新：尚未更新".into(),
                })
                .size(SZ_SMALL)
                .color(p.text_muted),
            );
            if let Some(err) = &status.last_error {
                ui.add_space(SPACE_XS);
                banner(ui, &format!("最近更新失败：{err}"), Tone::Danger, self.dark);
            }
            if pending {
                ui.label(
                    egui::RichText::new("以上为当前已保存配置的数据状态")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            }
            ui.add_space(SPACE_SM);
            let updating = self.split_update_pending || status.updating;
            let can_update = !read_only && !updating;
            ui.horizontal_wrapped(|ui| {
                let clicked = ui
                    .add_enabled_ui(can_update, |ui| {
                        button_with_icon(
                            ui,
                            icons::refresh(),
                            if updating {
                                "更新中…"
                            } else {
                                "立即更新数据"
                            },
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            self.dark,
                        )
                        .clicked()
                    })
                    .inner;
                if clicked {
                    trigger_update = true;
                }
                ui.label(
                    egui::RichText::new("立即更新使用已保存的配置与数据源")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            });
        });
        if trigger_update {
            self.trigger_split_update();
        }
    }

    fn trigger_split_update(&mut self) {
        let baseline = self
            .split_status
            .as_ref()
            .map(|s| (s.last_attempt, s.data_version));
        match self.engine.split_update() {
            Ok(()) => {
                self.split_update_pending = true;
                self.split_update_baseline = baseline;
                self.split_update_started = Some(std::time::Instant::now());
                self.notify((
                    "已开始更新自动分流数据".into(),
                    palette(self.dark).tone(Tone::Accent).fg,
                ));
            }
            Err(err) => {
                self.split_update_pending = false;
                self.split_update_baseline = None;
                self.split_update_started = None;
                self.notify((
                    format!("启动自动分流更新失败: {err}"),
                    palette(self.dark).tone(Tone::Danger).fg,
                ));
            }
        }
    }
}
