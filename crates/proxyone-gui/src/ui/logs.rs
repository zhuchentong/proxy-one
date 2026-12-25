//! 独立日志页：整页日志浏览，支持关键字与级别筛选。
//!
//! 由侧栏进入，`Esc` 回到主界面。数据仍是引擎的内存环形缓冲
//! （完整历史在日志文件里），筛选只作用于显示与复制。

use eframe::egui;

use super::App;
use super::icons;
use super::theme::{
    COMPACT_BREAKPOINT, CTRL_SM, RADIUS_MD, RADIUS_XS, SPACE_MD, SPACE_SM, SPACE_XS, SZ_SMALL,
    Tone, palette,
};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, button_with_icon, card, checkbox, empty_state,
    log_line, page_header, styled_button_sm, text_input,
};
use proxyone_core::engine::{LogLevel, Snapshot};

/// 级别筛选：四档独立开关，默认全部点亮。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LevelFilter {
    pub(crate) info: bool,
    pub(crate) ok: bool,
    pub(crate) warn: bool,
    pub(crate) error: bool,
}

impl Default for LevelFilter {
    fn default() -> Self {
        Self {
            info: true,
            ok: true,
            warn: true,
            error: true,
        }
    }
}

impl LevelFilter {
    fn allows(self, level: LogLevel) -> bool {
        match level {
            LogLevel::Info => self.info,
            LogLevel::Ok => self.ok,
            LogLevel::Warn => self.warn,
            LogLevel::Error => self.error,
        }
    }

    fn all_on(self) -> bool {
        self.info && self.ok && self.warn && self.error
    }
}

impl App {
    pub(crate) fn logs_view(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.page = super::Page::Main;
        }

        // 先算筛选结果：标题行的「复制」与筛选行的计数、日志体共用同一份
        let query = self.log_search.trim().to_lowercase();
        let query_matched: Vec<_> = snap
            .logs
            .iter()
            .filter(|e| {
                query.is_empty() || e.msg.to_lowercase().contains(&query) || e.time.contains(&query)
            })
            .collect();
        let counts = level_counts(&query_matched);
        let shown: Vec<_> = query_matched
            .iter()
            .filter(|e| self.log_levels.allows(e.level))
            .copied()
            .collect();
        let filtered = !query.is_empty() || !self.log_levels.all_on();

        let subtitle = format!("内存保留最近 {} 条 · 完整历史见日志文件", snap.logs.len());
        page_header(ui, self.dark, "日志", Some(&subtitle), |ui| {
            if button_with_icon(
                ui,
                icons::trash(),
                "清空",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                self.dark,
            )
            .on_hover_text("清空内存中的全部日志")
            .clicked()
            {
                self.confirm_action = Some(super::ConfirmAction::ClearLogs);
            }
            if button_with_icon(
                ui,
                icons::copy(),
                "复制",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                self.dark,
            )
            .on_hover_text("复制当前筛选结果")
            .clicked()
            {
                let text = shown
                    .iter()
                    .map(|e| e.line())
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.ctx().copy_text(text);
                self.notify((
                    format!("已复制 {} 条日志到剪贴板", shown.len()),
                    p.tone(Tone::Success).fg,
                ));
            }
        });
        ui.add_space(SPACE_SM);

        // 筛选卡：关键字 + 级别开关 + 命中计数
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let w = ui.available_width();
                text_input(ui, &mut self.log_search, w, "按关键字过滤消息内容…", true);
            });
            ui.add_space(SPACE_XS);
            let narrow = ui.available_width() < COMPACT_BREAKPOINT;
            ui.horizontal_wrapped(|ui| {
                level_toggle(
                    ui,
                    self.dark,
                    "INFO",
                    counts[0],
                    Tone::Info,
                    &mut self.log_levels.info,
                );
                level_toggle(
                    ui,
                    self.dark,
                    "OK",
                    counts[1],
                    Tone::Success,
                    &mut self.log_levels.ok,
                );
                level_toggle(
                    ui,
                    self.dark,
                    "WARN",
                    counts[2],
                    Tone::Warning,
                    &mut self.log_levels.warn,
                );
                level_toggle(
                    ui,
                    self.dark,
                    "ERR",
                    counts[3],
                    Tone::Danger,
                    &mut self.log_levels.error,
                );
                ui.add_space(SPACE_SM);
                let mut follow = self.log_follow;
                if checkbox(ui, &mut follow, "跟随最新", self.dark).changed() {
                    self.log_follow = follow;
                }
                if !self.log_follow
                    && styled_button_sm(ui, "跳到最新", ButtonVariant::Secondary, self.dark)
                        .clicked()
                {
                    self.log_follow = true;
                }
                if filtered
                    && styled_button_sm(ui, "重置", ButtonVariant::Secondary, self.dark)
                        .on_hover_text("恢复显示全部级别并清除关键字")
                        .clicked()
                {
                    self.log_search.clear();
                    self.log_levels = LevelFilter::default();
                }
                if !narrow {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "显示 {} / {} 条",
                                shown.len(),
                                snap.logs.len()
                            ))
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                        );
                    });
                }
            });
            if narrow {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "显示 {} / {} 条",
                                shown.len(),
                                snap.logs.len()
                            ))
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                        );
                    });
                });
            }
        });
        ui.add_space(SPACE_SM);

        // 日志体：控制台外框 + 填满页脚之上的全部余量（高度扣除 Frame 内边距与描边）
        let console_margin = SPACE_MD;
        let body_h = (ui.available_height() - 2.0 * console_margin - 2.0).max(60.0);
        egui::Frame::new()
            .fill(p.field)
            .stroke(egui::Stroke::new(1.0, p.border))
            .corner_radius(egui::CornerRadius::same(RADIUS_MD))
            .inner_margin(egui::Margin::same(console_margin as i8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .id_salt("logs-page")
                    .stick_to_bottom(self.log_follow)
                    .auto_shrink([false, false])
                    .max_height(body_h)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if shown.is_empty() {
                            empty_state(
                                ui,
                                self.dark,
                                "没有匹配的日志",
                                Some("试试调整关键字或点亮更多级别"),
                                |_| {},
                            );
                        }
                        for e in &shown {
                            log_line(ui, e, self.dark);
                        }
                    });
            });
    }
}

/// 统计当前关键字匹配结果中各日志级别的数量（忽略级别开关）。
fn level_counts(entries: &[&proxyone_core::engine::LogEntry]) -> [usize; 4] {
    let mut counts = [0usize; 4];
    for e in entries {
        let i = match e.level {
            LogLevel::Info => 0,
            LogLevel::Ok => 1,
            LogLevel::Warn => 2,
            LogLevel::Error => 3,
        };
        counts[i] += 1;
    }
    counts
}

/// 级别筛选开关：点亮 = 该级别参与显示，配色与日志行一致。
fn level_toggle(
    ui: &mut egui::Ui,
    dark: bool,
    label: &str,
    count: usize,
    tone: Tone,
    on: &mut bool,
) {
    let p = palette(dark);
    let t = p.tone(tone);
    let (fill, stroke, text) = if *on {
        (t.soft_bg, egui::Stroke::new(1.0, t.border), t.fg)
    } else {
        (p.surface, egui::Stroke::new(1.0, p.border), p.text_muted)
    };
    let resp = ui.add(
        egui::Button::new(
            egui::RichText::new(format!("{label} {count}"))
                .size(SZ_SMALL)
                .color(text),
        )
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(RADIUS_XS))
        .min_size(egui::vec2(62.0, CTRL_SM)),
    );
    if resp.clicked() {
        *on = !*on;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_counts_summarizes_each_level() {
        let mk = |level| proxyone_core::engine::LogEntry {
            time: "12:00:00".into(),
            level,
            msg: "x".into(),
        };
        let info = mk(LogLevel::Info);
        let ok = mk(LogLevel::Ok);
        let warn = mk(LogLevel::Warn);
        let err = mk(LogLevel::Error);
        let entries = [&info, &ok, &warn, &warn, &err];
        assert_eq!(level_counts(&entries), [1, 1, 2, 1]);
        assert_eq!(level_counts(&[]), [0, 0, 0, 0]);
    }

    #[test]
    fn level_filter_default_allows_everything() {
        let f = LevelFilter::default();
        for lv in [
            LogLevel::Info,
            LogLevel::Ok,
            LogLevel::Warn,
            LogLevel::Error,
        ] {
            assert!(f.allows(lv));
        }
        assert!(f.all_on());
    }

    #[test]
    fn level_filter_toggles_levels_independently() {
        let mut f = LevelFilter {
            error: false,
            ..LevelFilter::default()
        };
        assert!(!f.allows(LogLevel::Error));
        assert!(f.allows(LogLevel::Warn));
        assert!(!f.all_on());
        f.warn = false;
        assert!(!f.allows(LogLevel::Warn));
        f.error = true;
        assert!(f.allows(LogLevel::Error));
    }
}
