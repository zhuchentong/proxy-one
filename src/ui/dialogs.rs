//! 全局浮层：toast、配置修正详情、覆盖确认与关闭确认。
//!
//! 这些弹层不隶属于某个页面，统一在 [`super::App::ui`] 的最后绘制，
//! 保证统计页/日志页也能看到操作反馈，并避免被页脚或滚动区裁切。

use eframe::egui;

use super::theme::{GREEN, ORANGE, RED, SZ_SMALL, SZ_TINY, palette};
use super::widgets::{ButtonVariant, styled_button, styled_button_ex};
use super::{App, ClosePrompt};

impl App {
    /// 右下角全局 toast：有页脚时抬高到页脚上方，避免遮挡保存按钮。
    pub(crate) fn global_toast(&self, ctx: &egui::Context) {
        let Some((msg, color)) = &self.msg else {
            return;
        };
        let p = palette(self.dark);
        let bottom = if self.page.shows_footer() {
            Self::FOOTER_H + 16.0
        } else {
            16.0
        };
        egui::Area::new(egui::Id::new("global-toast"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -bottom))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.0, p.card_stroke))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(9))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.add(
                            egui::Label::new(egui::RichText::new(msg).size(SZ_SMALL).color(*color))
                                .wrap(),
                        );
                    });
            });
    }

    /// 启动期配置修正告警详情：非空时自动弹出一次。
    pub(crate) fn warnings_window(&mut self, ctx: &egui::Context) {
        if !self.show_warnings {
            return;
        }
        let mut open = self.show_warnings;
        let mut copy = false;
        egui::Window::new("配置修正详情")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "启动时对配置做了 {} 项修正：",
                        self.load_warnings.len()
                    ))
                    .size(SZ_SMALL),
                );
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for w in &self.load_warnings {
                            ui.label(egui::RichText::new(format!("• {w}")).size(SZ_SMALL));
                        }
                    });
                ui.add_space(6.0);
                if styled_button_ex(ui, "复制全部", ButtonVariant::Ghost, self.dark, 24.0).clicked()
                {
                    copy = true;
                }
            });
        if copy {
            ctx.copy_text(self.load_warnings.join("\n"));
            self.notify(("已复制配置修正详情".into(), GREEN));
        }
        self.show_warnings = open;
    }

    /// 配置解析失败后的覆盖确认：先备份，再写盘。
    pub(crate) fn overwrite_window(&mut self, ctx: &egui::Context) {
        if !self.confirm_overwrite {
            return;
        }
        let mut open = true;
        let mut proceed = false;
        let mut cancel = false;
        let backup = self
            .parse_backup
            .clone()
            .unwrap_or_else(|| crate::config::backup_path(&self.cfg_path));
        let is_parse = self
            .parse_error
            .as_ref()
            .is_some_and(|e| e.kind == crate::config::LoadErrorKind::Parse);
        egui::Window::new("配置无法加载")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(500.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(
                        self.parse_error
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_else(|| "配置读取失败".into()),
                    )
                    .size(SZ_SMALL)
                    .color(RED),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(if is_parse {
                        "保存将覆盖原文件；覆盖前会先创建备份。"
                    } else {
                        "保存将覆盖原文件；当前错误类型不生成备份。"
                    })
                    .size(SZ_SMALL),
                );
                if is_parse {
                    ui.label(
                        egui::RichText::new(format!("备份路径：{}", backup.display()))
                            .size(SZ_TINY)
                            .color(palette(self.dark).weak),
                    );
                }
                ui.add_space(8.0);
                let confirm_label = if is_parse {
                    "备份并覆盖"
                } else {
                    "覆盖并保存"
                };
                ui.horizontal(|ui| {
                    if styled_button(ui, "取消", ButtonVariant::Ghost, self.dark).clicked() {
                        cancel = true;
                    }
                    if styled_button(ui, confirm_label, ButtonVariant::Primary, self.dark).clicked()
                    {
                        proceed = true;
                    }
                });
            });
        if cancel || !open {
            self.confirm_overwrite = false;
        } else if proceed {
            self.confirm_overwrite = true;
            self.save_and_apply();
        }
    }

    /// 关闭确认：首次托盘提示 / 未保存修改。
    pub(crate) fn close_window(&mut self, ctx: &egui::Context) {
        match self.close_prompt {
            ClosePrompt::None => {}
            ClosePrompt::FirstHint => self.first_close_window(ctx),
            ClosePrompt::Dirty { quit } => self.dirty_close_window(ctx, quit),
        }
    }

    fn first_close_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let mut minimize = false;
        let mut quit = false;
        let mut cancel = false;
        egui::Window::new("最小化到托盘")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(430.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(
                        "关闭窗口后 proxyone 会继续驻留系统托盘，代理与健康检查保持运行。",
                    )
                    .size(SZ_SMALL),
                );
                ui.label(
                    egui::RichText::new("可点击托盘图标重新打开窗口。")
                        .size(SZ_SMALL)
                        .color(palette(self.dark).weak),
                );
                ui.add_space(6.0);
                ui.checkbox(&mut self.close_hint_dont_show, "不再提示");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if styled_button(ui, "取消", ButtonVariant::Ghost, self.dark).clicked() {
                        cancel = true;
                    }
                    if styled_button(ui, "退出应用", ButtonVariant::Danger, self.dark).clicked()
                    {
                        quit = true;
                    }
                    if styled_button(ui, "最小化到托盘", ButtonVariant::Primary, self.dark)
                        .clicked()
                    {
                        minimize = true;
                    }
                });
            });
        if cancel || !open {
            self.close_prompt = ClosePrompt::None;
            return;
        }
        if self.close_hint_dont_show {
            self.cfg.general.close_hint_shown = true;
            self.persist_incidental(|c| c.general.close_hint_shown = true);
        }
        if quit {
            self.exit_app(ctx);
            return;
        }
        if minimize {
            self.hide_window(ctx);
        }
    }

    fn dirty_close_window(&mut self, ctx: &egui::Context, quit: bool) {
        let mut open = true;
        let mut save = false;
        let mut discard = false;
        let mut cancel = false;
        let action = if quit { "退出" } else { "隐藏到托盘" };
        egui::Window::new("未保存的修改")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "当前有未保存的配置修改，直接{action}会丢失这些修改。"
                    ))
                    .size(SZ_SMALL)
                    .color(ORANGE),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if styled_button(ui, "取消", ButtonVariant::Ghost, self.dark).clicked() {
                        cancel = true;
                    }
                    if styled_button(ui, "放弃修改", ButtonVariant::Danger, self.dark).clicked()
                    {
                        discard = true;
                    }
                    if styled_button(ui, "保存后继续", ButtonVariant::Primary, self.dark).clicked()
                    {
                        save = true;
                    }
                });
            });
        if cancel || !open {
            self.close_prompt = ClosePrompt::None;
            return;
        }
        if discard {
            if quit {
                self.exit_app(ctx);
            } else {
                self.hide_window(ctx);
            }
            return;
        }
        if save {
            // 隐藏到托盘时重启引擎以立即应用配置；退出时只落盘，下次启动生效。
            let saved = if quit {
                self.save_config()
            } else {
                self.save_and_apply()
            };
            if saved {
                if quit {
                    self.exit_app(ctx);
                } else {
                    self.hide_window(ctx);
                }
            } else if self.confirm_overwrite {
                // 覆盖确认窗口会接管；关闭确认先收起，保存成功后用户可再次关闭。
                self.close_prompt = ClosePrompt::None;
            }
        }
    }
}
