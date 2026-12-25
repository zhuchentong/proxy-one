//! 全局浮层：toast、配置修正详情、覆盖确认与关闭确认。
//!
//! 所有弹层使用统一的 `egui::Modal`（遮罩 + 居中 + 自定义 frame），
//! 并区分「可 Esc/点遮罩关闭」与「只能显式操作」两类关闭策略。

use eframe::egui;

use super::icons;
use super::theme::{
    DIALOG_MD, DIALOG_SM, ICON_SM, MODAL_PADDING, SPACE_MD, SPACE_SM, SPACE_XL, SPACE_XS, SZ_SMALL,
    Tone, palette,
};
use super::widgets::{ButtonVariant, checkbox, modal_frame, styled_button, styled_button_sm};
use super::{App, ClosePrompt, ConfirmAction, renumber_priorities};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DismissPolicy {
    /// 仅 Esc 映射取消；遮罩点击忽略（确认类弹层）。
    ExplicitOnly,
    /// Esc 与遮罩点击均可关闭（只读详情类弹层）。
    EscAndBackdrop,
}

/// 统一弹层包装：返回是否被 Esc / 遮罩关闭。
///
/// 首次打开的帧回调 `just_opened=true`，供调用方把焦点放到主按钮；
/// 关闭时（按钮、Esc 或遮罩）恢复打开前的焦点。
fn show_modal(
    ctx: &egui::Context,
    id: &str,
    dark: bool,
    width: f32,
    policy: DismissPolicy,
    add: impl FnOnce(&mut egui::Ui, bool),
) -> bool {
    let p = palette(dark);
    let outer = width.min((ctx.content_rect().width() - 2.0 * SPACE_MD).max(220.0));
    let w = (outer - 2.0 * MODAL_PADDING as f32).max(160.0);
    let open_key = egui::Id::new(("modal-open", id));
    let prev_key = egui::Id::new(("modal-prev-focus", id));
    let was_open = ctx.data_mut(|d| d.get_temp::<bool>(open_key).unwrap_or(false));
    let just_opened = !was_open;
    if just_opened {
        let prev = ctx.memory(|m| m.focused()).unwrap_or(egui::Id::NULL);
        ctx.data_mut(|d| {
            d.insert_temp(open_key, true);
            d.insert_temp(prev_key, prev);
        });
    }
    let modal = egui::Modal::new(egui::Id::new(id))
        .frame(modal_frame(dark))
        .backdrop_color(p.overlay)
        .show(ctx, |ui| {
            ui.set_width(w);
            add(ui, just_opened);
        });
    let esc = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let backdrop =
        matches!(policy, DismissPolicy::EscAndBackdrop) && modal.backdrop_response.clicked();
    let dismissed = esc || backdrop;
    if dismissed {
        close_modal_focus(ctx, id);
    }
    dismissed
}

fn close_modal_focus(ctx: &egui::Context, id: &str) {
    let open_key = egui::Id::new(("modal-open", id));
    let prev_key = egui::Id::new(("modal-prev-focus", id));
    let was_open = ctx.data_mut(|d| d.get_temp::<bool>(open_key).unwrap_or(false));
    if !was_open {
        return;
    }
    let prev = ctx.data_mut(|d| d.get_temp::<egui::Id>(prev_key).unwrap_or(egui::Id::NULL));
    ctx.data_mut(|d| d.insert_temp(open_key, false));
    if prev != egui::Id::NULL {
        ctx.memory_mut(|m| m.request_focus(prev));
    } else if let Some(cur) = ctx.memory(|m| m.focused()) {
        ctx.memory_mut(|m| m.surrender_focus(cur));
    }
}

/// 弹层底部按钮栏：左侧取消，右侧主操作。
fn modal_actions(
    ui: &mut egui::Ui,
    dark: bool,
    cancel_label: &str,
    confirm_label: &str,
    confirm_variant: ButtonVariant,
    focus_confirm: bool,
) -> (bool, bool) {
    let mut cancel = false;
    let mut confirm = false;
    ui.add_space(SPACE_MD);
    ui.horizontal(|ui| {
        if styled_button(ui, cancel_label, ButtonVariant::Secondary, dark).clicked() {
            cancel = true;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let resp = styled_button(ui, confirm_label, confirm_variant, dark);
            if focus_confirm {
                resp.request_focus();
            }
            if resp.clicked() {
                confirm = true;
            }
        });
    });
    (cancel, confirm)
}

impl App {
    /// 右下角全局 toast：有页脚时抬高到页脚上方，避免遮挡保存按钮。
    pub(crate) fn global_toast(&self, ctx: &egui::Context) {
        let Some((msg, color)) = &self.msg else {
            return;
        };
        let p = palette(self.dark);
        let bottom = if self.page.shows_footer() {
            super::theme::FOOTER_H + super::theme::SPACE_XL
        } else {
            super::theme::SPACE_XL
        };
        egui::Area::new(egui::Id::new("global-toast"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-SPACE_XL, -bottom))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(p.surface)
                    .stroke(egui::Stroke::new(1.0, p.border))
                    .corner_radius(egui::CornerRadius::same(super::theme::RADIUS_MD))
                    .inner_margin(egui::Margin::same(SPACE_MD as i8 + 2))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        let tone = [
                            Tone::Success,
                            Tone::Warning,
                            Tone::Danger,
                            Tone::Info,
                            Tone::Accent,
                        ]
                        .into_iter()
                        .find(|t| p.tone(*t).fg == *color)
                        .unwrap_or(Tone::Info);
                        let icon = match tone {
                            Tone::Success => icons::check(),
                            Tone::Warning | Tone::Danger => icons::alert(),
                            _ => icons::info(),
                        };
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Image::new(icon)
                                    .tint(*color)
                                    .fit_to_exact_size(egui::vec2(ICON_SM, ICON_SM)),
                            );
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(msg).size(SZ_SMALL).color(*color),
                                )
                                .wrap(),
                            );
                        });
                    });
            });
    }

    /// 启动期配置修正告警详情：非空时自动弹出一次。
    pub(crate) fn warnings_window(&mut self, ctx: &egui::Context) {
        if !self.show_warnings {
            return;
        }
        let dark = self.dark;
        let p = palette(dark);
        let mut copy = false;
        let mut close = false;
        let dismissed = show_modal(
            ctx,
            "warnings-modal",
            dark,
            DIALOG_MD,
            DismissPolicy::EscAndBackdrop,
            |ui, just_opened| {
                ui.label(egui::RichText::new("配置修正详情").size(SZ_SMALL).strong());
                ui.add_space(SPACE_XS);
                ui.label(
                    egui::RichText::new(format!(
                        "启动时对配置做了 {} 项修正：",
                        self.load_warnings.len()
                    ))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
                ui.add_space(SPACE_SM);
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for w in &self.load_warnings {
                            ui.label(egui::RichText::new(format!("• {w}")).size(SZ_SMALL));
                        }
                    });
                ui.add_space(SPACE_MD);
                ui.horizontal(|ui| {
                    if styled_button_sm(ui, "复制全部", ButtonVariant::Secondary, dark).clicked()
                    {
                        copy = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let resp = styled_button_sm(ui, "关闭", ButtonVariant::Tertiary, dark);
                        if just_opened {
                            resp.request_focus();
                        }
                        if resp.clicked() {
                            close = true;
                        }
                    });
                });
            },
        );
        if copy {
            ctx.copy_text(self.load_warnings.join("\n"));
            self.notify((
                "已复制配置修正详情".into(),
                palette(self.dark).tone(Tone::Success).fg,
            ));
        }
        if dismissed || close {
            close_modal_focus(ctx, "warnings-modal");
            self.show_warnings = false;
        }
    }

    /// 后台留着待展示的提示（配置迁移的结果、降级期间旧文件被改过等）。
    /// 看过并确认后才从后台清除，所以有提示时每次打开界面都会出现。
    pub(crate) fn notices_window(&mut self, ctx: &egui::Context) {
        if self.notices.is_empty() {
            return;
        }
        let dark = self.dark;
        let mut ack = false;
        let dismissed = show_modal(
            ctx,
            "notices-modal",
            dark,
            DIALOG_MD,
            DismissPolicy::ExplicitOnly,
            |ui, just_opened| {
                ui.label(egui::RichText::new("配置提示").size(SZ_SMALL).strong());
                ui.add_space(SPACE_SM);
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for n in &self.notices {
                            ui.label(egui::RichText::new(format!("• {}", n.text)).size(SZ_SMALL));
                        }
                    });
                ui.add_space(SPACE_MD);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let resp = styled_button_sm(ui, "知道了", ButtonVariant::Primary, dark);
                    if just_opened {
                        resp.request_focus();
                    }
                    if resp.clicked() {
                        ack = true;
                    }
                });
            },
        );
        if dismissed {
            close_modal_focus(ctx, "notices-modal");
            return;
        }
        if ack {
            let ids: Vec<i64> = self.notices.iter().map(|n| n.id).collect();
            match self.engine.notice_ack(&ids) {
                Ok(()) => {
                    close_modal_focus(ctx, "notices-modal");
                    self.notices.clear();
                    self.notify((
                        "已确认全部提示".into(),
                        palette(self.dark).tone(Tone::Success).fg,
                    ));
                }
                Err(e) => {
                    self.notify((
                        format!("确认提示失败: {e}"),
                        palette(self.dark).tone(Tone::Danger).fg,
                    ));
                }
            }
        }
    }

    /// 配置保存冲突：重新加载后台配置或保留草稿覆盖保存。
    pub(crate) fn config_conflict_window(&mut self, ctx: &egui::Context) {
        let Some(msg) = self.config_conflict.clone() else {
            return;
        };
        let dark = self.dark;
        let p = palette(dark);
        let mut reload = false;
        let mut overwrite = false;
        let mut cancel = false;
        let dismissed = show_modal(
            ctx,
            "config-conflict-modal",
            dark,
            DIALOG_MD,
            DismissPolicy::ExplicitOnly,
            |ui, just_opened| {
                ui.label(egui::RichText::new("配置保存冲突").size(SZ_SMALL).strong());
                ui.add_space(SPACE_SM);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("保存基线已过期：{msg}"))
                            .size(SZ_SMALL)
                            .color(p.warning),
                    )
                    .wrap(),
                );
                ui.add_space(SPACE_XS);
                ui.label(
                    egui::RichText::new(
                        "可放弃本地草稿并重新加载后台配置，或用当前草稿覆盖后台配置。",
                    )
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
                ui.add_space(SPACE_MD);
                ui.horizontal(|ui| {
                    if styled_button(ui, "取消", ButtonVariant::Secondary, dark).clicked() {
                        cancel = true;
                    }
                    let reload_btn =
                        styled_button(ui, "重新加载后台配置", ButtonVariant::Secondary, dark);
                    if just_opened {
                        reload_btn.request_focus();
                    }
                    if reload_btn.clicked() {
                        reload = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if styled_button(ui, "覆盖保存草稿", ButtonVariant::Primary, dark).clicked()
                        {
                            overwrite = true;
                        }
                    });
                });
            },
        );
        if cancel || dismissed {
            close_modal_focus(ctx, "config-conflict-modal");
            self.config_conflict = None;
            return;
        }
        if reload {
            close_modal_focus(ctx, "config-conflict-modal");
            self.config_conflict = None;
            match self.engine.reload_config() {
                Ok(info) => {
                    self.apply_reload_info(ctx, info, true);
                    self.notify((
                        "已重新加载后台配置".into(),
                        palette(self.dark).tone(Tone::Success).fg,
                    ));
                }
                Err(e) => {
                    self.notify((
                        format!("重新加载配置失败: {e}"),
                        palette(self.dark).tone(Tone::Danger).fg,
                    ));
                }
            }
            return;
        }
        if overwrite {
            close_modal_focus(ctx, "config-conflict-modal");
            match self.engine.reload_config() {
                Ok(info) => {
                    // 只刷新基线与后台快照，保留本地草稿，再以最新 revision 覆盖保存
                    self.apply_reload_info(ctx, info, false);
                    self.dirty = true;
                    if self.save_and_apply() {
                        self.config_conflict = None;
                    }
                }
                Err(e) => {
                    self.notify((
                        format!("获取后台最新配置失败: {e}"),
                        palette(self.dark).tone(Tone::Danger).fg,
                    ));
                }
            }
        }
    }

    fn apply_reload_info(
        &mut self,
        ctx: &egui::Context,
        info: proxyone_client::ReloadInfo,
        replace_draft: bool,
    ) {
        let old_persisted = self.persisted_cfg.clone();
        let old_revision = self.config_revision;
        let loaded = info.config;
        self.persisted_cfg = loaded.clone();
        if replace_draft {
            self.cfg = loaded;
            self.dirty = false;
            self.apply_wait = None;
        }
        self.config_revision = info.revision;
        let new_persisted = self.persisted_cfg.clone();
        self.clear_lookup_on_config_change(
            &old_persisted,
            &new_persisted,
            old_revision,
            info.revision,
        );
        let status = self.engine.split_status();
        self.sync_split_status(status);
        self.load_warnings = info.warnings;
        if !self.load_warnings.is_empty() {
            self.show_warnings = true;
        }
        let dark = self.cfg.general.theme != "light";
        if dark != self.dark {
            self.dark = dark;
            super::theme::apply_theme(ctx, dark);
        }
        self.version_error = self.engine.version_mismatch();
    }

    /// 后台服务更新/重启后的界面重启提示。
    pub(crate) fn daemon_prompt_window(&mut self, ctx: &egui::Context) {
        let Some(msg) = self.daemon_prompt.clone() else {
            return;
        };
        let dark = self.dark;
        let p = palette(dark);
        let mut restart = false;
        let mut later = false;
        let dismissed = show_modal(
            ctx,
            "daemon-prompt-modal",
            dark,
            DIALOG_MD,
            DismissPolicy::ExplicitOnly,
            |ui, just_opened| {
                ui.label(
                    egui::RichText::new("后台服务已更新/重启")
                        .size(SZ_SMALL)
                        .strong(),
                );
                ui.add_space(SPACE_SM);
                ui.add(egui::Label::new(egui::RichText::new(&msg).size(SZ_SMALL)).wrap());
                ui.add_space(SPACE_MD);
                let (c, ok) = modal_actions(
                    ui,
                    dark,
                    "稍后",
                    "重启界面",
                    ButtonVariant::Primary,
                    just_opened,
                );
                later = c;
                restart = ok;
            },
        );
        if later || dismissed {
            close_modal_focus(ctx, "daemon-prompt-modal");
            self.daemon_prompt = None;
            return;
        }
        if restart {
            close_modal_focus(ctx, "daemon-prompt-modal");
            self.daemon_prompt = None;
            self.restart_gui(ctx);
            self.notify(("正在重启界面以加载新版本…".into(), p.tone(Tone::Accent).fg));
        }
    }

    /// 关闭确认：首次托盘提示 / 未保存修改。
    /// 破坏性操作确认：删除上游/规则、清空日志、清零统计。
    pub(crate) fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(action) = self.confirm_action else {
            return;
        };
        let dark = self.dark;
        let p = palette(dark);
        let (title, message, confirm_label): (String, String, &str) = match action {
            ConfirmAction::DeleteUpstream(i) => {
                let name = self
                    .cfg
                    .upstreams
                    .get(i)
                    .map(|u| u.name.clone())
                    .unwrap_or_else(|| format!("#{}", i + 1));
                (
                    "删除上游".to_string(),
                    format!(
                        "将从上游列表移除「{name}」。保存并应用后生效，当前引擎配置不会立即变化。"
                    ),
                    "删除",
                )
            }
            ConfirmAction::DeleteRule(i) => {
                let host = self
                    .cfg
                    .routes
                    .get(i)
                    .map(|r| r.host.clone())
                    .unwrap_or_else(|| format!("#{}", i + 1));
                (
                    "删除转发规则".to_string(),
                    format!(
                        "将删除转发规则 #{}（{host}）。保存并应用后生效，当前引擎配置不会立即变化。",
                        i + 1
                    ),
                    "删除",
                )
            }
            ConfirmAction::ClearLogs => (
                "清空日志".to_string(),
                "将清空内存中的全部日志；磁盘日志文件中的历史记录不受影响。".to_string(),
                "清空",
            ),
            ConfirmAction::ResetStats => (
                "清零统计".to_string(),
                "将清空累计流量、速率、峰值与健康检查计数，且不可恢复。".to_string(),
                "清零",
            ),
        };

        let mut cancel = false;
        let mut confirm = false;
        let dismissed = show_modal(
            ctx,
            "confirm-modal",
            dark,
            DIALOG_SM,
            DismissPolicy::ExplicitOnly,
            |ui, just_opened| {
                ui.label(egui::RichText::new(&title).size(SZ_SMALL).strong());
                ui.add_space(SPACE_SM);
                ui.add(egui::Label::new(egui::RichText::new(&message).size(SZ_SMALL)).wrap());
                let (c, ok) = modal_actions(
                    ui,
                    dark,
                    "取消",
                    confirm_label,
                    ButtonVariant::Danger,
                    just_opened,
                );
                cancel = c;
                confirm = ok;
            },
        );

        if cancel || dismissed {
            close_modal_focus(ctx, "confirm-modal");
            self.confirm_action = None;
            return;
        }
        if !confirm {
            return;
        }

        close_modal_focus(ctx, "confirm-modal");
        self.confirm_action = None;
        match action {
            ConfirmAction::DeleteUpstream(i) => {
                if i < self.cfg.upstreams.len() {
                    self.cfg.upstreams.remove(i);
                    renumber_priorities(&mut self.cfg.upstreams);
                    self.dirty = true;
                    self.row_edit = None;
                }
            }
            ConfirmAction::DeleteRule(i) => {
                if i < self.cfg.routes.len() {
                    self.cfg.routes.remove(i);
                    self.dirty = true;
                    self.rule_edit = None;
                }
            }
            ConfirmAction::ClearLogs => {
                self.engine.clear_logs();
                self.notify(("日志已清空".into(), p.tone(Tone::Success).fg));
            }
            ConfirmAction::ResetStats => {
                self.engine.reset_stats();
                self.rate_history.clear();
                self.last_sample = None;
                self.last_totals = (0, 0);
                self.notify(("统计已清零".into(), p.tone(Tone::Success).fg));
            }
        }
    }

    pub(crate) fn close_window(&mut self, ctx: &egui::Context) {
        match self.close_prompt {
            ClosePrompt::None => {}
            ClosePrompt::FirstHint => self.first_close_window(ctx),
            ClosePrompt::Dirty { quit } => self.dirty_close_window(ctx, quit),
        }
    }

    fn first_close_window(&mut self, ctx: &egui::Context) {
        let dark = self.dark;
        let p = palette(dark);
        let remote = self.engine.is_remote();
        let mut minimize = false;
        let mut quit = false;
        let mut cancel = false;
        let dismissed = show_modal(
            ctx,
            "first-hint-modal",
            dark,
            DIALOG_SM,
            DismissPolicy::ExplicitOnly,
            |ui, just_opened| {
                ui.label(egui::RichText::new("最小化到托盘").size(SZ_SMALL).strong());
                ui.add_space(SPACE_SM);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(if remote {
                            "关闭窗口后 proxyone 界面会驻留系统托盘；后台代理服务继续运行。"
                        } else {
                            "关闭窗口后 proxyone 会继续驻留系统托盘，代理与健康检查保持运行。"
                        })
                        .size(SZ_SMALL),
                    )
                    .wrap(),
                );
                ui.label(
                    egui::RichText::new("可点击托盘图标重新打开窗口。")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                ui.add_space(SPACE_MD);
                checkbox(ui, &mut self.close_hint_dont_show, "不再提示", dark);
                ui.add_space(SPACE_MD);
                ui.horizontal(|ui| {
                    if styled_button(ui, "取消", ButtonVariant::Secondary, dark).clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let minimize_btn =
                            styled_button(ui, "最小化到托盘", ButtonVariant::Primary, dark);
                        if just_opened {
                            minimize_btn.request_focus();
                        }
                        if minimize_btn.clicked() {
                            minimize = true;
                        }
                        let quit_btn = styled_button(
                            ui,
                            if remote {
                                "退出界面"
                            } else {
                                "退出应用"
                            },
                            ButtonVariant::DangerGhost,
                            dark,
                        );
                        if quit_btn.clicked() {
                            quit = true;
                        }
                    });
                });
            },
        );
        if cancel || dismissed {
            close_modal_focus(ctx, "first-hint-modal");
            self.close_prompt = ClosePrompt::None;
            return;
        }
        close_modal_focus(ctx, "first-hint-modal");
        if self.close_hint_dont_show {
            self.cfg.general.close_hint_shown = true;
            self.persist_incidental(proxyone_client::IncidentalChange::CloseHintShown(true));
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
        let dark = self.dark;
        let p = palette(dark);
        let mut save = false;
        let mut discard = false;
        let mut cancel = false;
        let action = if quit {
            if self.engine.is_remote() {
                "退出界面"
            } else {
                "退出"
            }
        } else {
            "隐藏到托盘"
        };
        let dismissed = show_modal(
            ctx,
            "dirty-close-modal",
            dark,
            DIALOG_SM,
            DismissPolicy::ExplicitOnly,
            |ui, just_opened| {
                ui.label(egui::RichText::new("未保存的修改").size(SZ_SMALL).strong());
                ui.add_space(SPACE_SM);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "当前有未保存的配置修改，直接{action}会丢失这些修改。"
                        ))
                        .size(SZ_SMALL)
                        .color(p.warning),
                    )
                    .wrap(),
                );
                ui.add_space(SPACE_MD);
                ui.horizontal(|ui| {
                    if styled_button(ui, "取消", ButtonVariant::Secondary, dark).clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_btn =
                            styled_button(ui, "保存后继续", ButtonVariant::Primary, dark);
                        if just_opened {
                            save_btn.request_focus();
                        }
                        if save_btn.clicked() {
                            save = true;
                        }
                        let discard_btn =
                            styled_button(ui, "放弃修改", ButtonVariant::DangerGhost, dark);
                        if discard_btn.clicked() {
                            discard = true;
                        }
                    });
                });
            },
        );
        if cancel || dismissed {
            close_modal_focus(ctx, "dirty-close-modal");
            self.close_prompt = ClosePrompt::None;
            return;
        }
        close_modal_focus(ctx, "dirty-close-modal");
        if discard {
            if quit {
                self.exit_app(ctx);
            } else {
                self.hide_window(ctx);
            }
            return;
        }
        if save {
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
            }
        }
    }
}
