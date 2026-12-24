//! 独立设置页：通用、健康检查、「TUN 模式」与「关于与更新」卡片。
//!
//! 已移除旧「排除名单」编辑入口：直连目标统一在转发规则页配置，
//! 旧 `bypass_hosts` 仍由配置加载层自动迁移为 direct 规则。

use eframe::egui;

use super::App;
use super::theme::{SPACE_MD, SPACE_SM, SPACE_XS, SZ_CAPTION, SZ_SMALL, Tone, palette};
use super::update_flow::UpdateUi;
use super::widgets::{
    ButtonVariant, CardVariant, card, form_row, number_input, page_header, page_scroll,
    section_header, styled_button, styled_button_sm, switch_row, text_input,
};
use proxyone_core::util::fmt_bytes;

impl App {
    pub(crate) fn settings_view(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.page = super::Page::Main;
        }

        page_header(ui, self.dark, "设置", None, |_| {});
        ui.add_space(SPACE_SM);
        self.error_banner(ui);
        page_scroll(ui, "settings", true, 120.0, |ui| {
            self.general_card(ui, &p);
            ui.add_space(SPACE_MD);
            self.health_card(ui, &p);
            if proxyone_core::platform::tun_auth::supported() {
                ui.add_space(SPACE_MD);
                self.tun_card(ui, &p);
            }
            ui.add_space(SPACE_MD);
            self.about_card(ui, &p);
            ui.add_space(SPACE_MD);
            ui.label(
                egui::RichText::new("修改后需通过底部保存按钮应用。")
                    .size(SZ_CAPTION)
                    .color(p.text_muted),
            );
        });
    }

    fn general_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(ui, self.dark, "通用", None, |_| {});
            ui.add_space(SPACE_SM);
            form_row(ui, "监听地址", |ui| {
                ui.vertical(|ui| {
                    let w = ui.available_width().max(120.0);
                    if text_input(ui, &mut self.cfg.general.listen, w, "127.0.0.1:8888", true)
                        .changed()
                    {
                        self.dirty = true;
                    }
                    ui.label(
                        egui::RichText::new("格式 host:port；无效地址会在保存时被拦下")
                            .size(SZ_CAPTION)
                            .color(p.text_muted),
                    );
                });
            });
            ui.add_space(SPACE_SM);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("直连目标请在「转发规则」中配置")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                if styled_button_sm(ui, "前往转发规则", ButtonVariant::Secondary, self.dark)
                    .clicked()
                {
                    self.page = super::Page::Rules;
                }
            });
            ui.add_space(SPACE_SM);
            let mut on = self.dark;
            if switch_row(ui, self.dark, "深色主题", "浅色 / 深色即时切换", &mut on) {
                self.toggle_theme(ui.ctx());
            }
            ui.add_space(SPACE_XS);
            form_row(ui, "最大连接数", |ui| {
                if number_input(
                    ui,
                    &mut self.cfg.general.max_connections,
                    72.0,
                    0..=65536,
                    "",
                )
                .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "握手超时", |ui| {
                if number_input(
                    ui,
                    &mut self.cfg.general.handshake_timeout_secs,
                    72.0,
                    1..=60,
                    "s",
                )
                .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            let mut fwd = self.cfg.general.forward_log;
            if switch_row(
                ui,
                self.dark,
                "转发日志",
                "记录每次连接的转发走向",
                &mut fwd,
            ) {
                self.cfg.general.forward_log = fwd;
                self.dirty = true;
            }
            ui.add_space(SPACE_XS);
            let mut on = self.sysproxy_on;
            if switch_row(
                ui,
                self.dark,
                "系统代理",
                "引擎运行时把系统代理指向本网关",
                &mut on,
            ) {
                self.set_sysproxy(on);
            }
            ui.add_space(SPACE_XS);
            let mut on = self.autostart;
            if switch_row(
                ui,
                self.dark,
                "开机启动",
                "登录时自动启动并隐藏到托盘",
                &mut on,
            ) {
                self.set_autostart(!self.autostart);
            }
            ui.add_space(SPACE_XS);
            let mut auto_upd = self.cfg.update.auto_check;
            if switch_row(
                ui,
                self.dark,
                "自动检查更新",
                "启动时静默检查 GitHub 新版本（每 24h 至多一次）",
                &mut auto_upd,
            ) {
                self.cfg.update.auto_check = auto_upd;
                self.dirty = true;
            }
            ui.add_space(SPACE_SM);
            ui.horizontal_wrapped(|ui| {
                if styled_button_sm(ui, "打开日志目录", ButtonVariant::Secondary, self.dark)
                    .clicked()
                {
                    match proxyone_core::config::logs_dir() {
                        Some(d) => {
                            let _ = std::fs::create_dir_all(&d);
                            let _ = proxyone_core::platform::desktop::open_path(&d);
                        }
                        None => {
                            self.notify(("日志目录不可用".into(), p.tone(Tone::Warning).fg));
                        }
                    }
                }
                if styled_button_sm(ui, "打开配置所在目录", ButtonVariant::Secondary, self.dark)
                    .clicked()
                {
                    if self.cfg_path.parent().is_some() {
                        let _ = proxyone_core::platform::desktop::reveal_path(&self.cfg_path);
                    } else {
                        self.notify(("配置路径不可用".into(), p.tone(Tone::Warning).fg));
                    }
                }
            });
            if self.engine.is_remote() {
                ui.add_space(SPACE_SM);
                let path_text = proxyone_client::control_socket_path().display().to_string();
                form_row(ui, "控制通道地址", |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&path_text).size(SZ_SMALL).color(p.text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                            if styled_button_sm(ui, "复制", ButtonVariant::Secondary, self.dark)
                                .on_hover_text("复制控制通道地址")
                                .clicked()
                            {
                                ui.ctx().copy_text(path_text.clone());
                                self.notify((
                                    "已复制控制通道地址".into(),
                                    p.tone(Tone::Success).fg,
                                ));
                            }
                        });
                        ui.label(
                            egui::RichText::new("Chrome 插件「连接设置（高级）」可填写此地址")
                                .size(SZ_CAPTION)
                                .color(p.text_muted),
                        );
                    });
                });
            }
        });
    }

    fn health_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(ui, self.dark, "健康检查", None, |_| {});
            ui.add_space(SPACE_SM);
            form_row(ui, "检查间隔", |ui| {
                if number_input(ui, &mut self.cfg.health.interval_secs, 72.0, 1..=3600, "s")
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "超时", |ui| {
                if number_input(ui, &mut self.cfg.health.timeout_secs, 72.0, 1..=60, "s").changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "连续失败→下线", |ui| {
                if number_input(ui, &mut self.cfg.health.fail_threshold, 48.0, 1..=10, "").changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "连续成功→恢复", |ui| {
                if number_input(ui, &mut self.cfg.health.success_threshold, 48.0, 1..=10, "")
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "测试 URL", |ui| {
                let w = ui.available_width().max(120.0);
                if text_input(ui, &mut self.cfg.health.test_url, w, "", true).changed() {
                    self.dirty = true;
                }
            });
        });
    }

    fn tun_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(ui, self.dark, "TUN 模式与权限", None, |_| {});
            ui.add_space(SPACE_SM);
            let mut tun_on = self.cfg.tun.enabled;
            if switch_row(
                ui,
                self.dark,
                "启用 TUN 模式",
                "全局接管本机流量；与「系统代理」互斥，开启其一会自动关闭另一个",
                &mut tun_on,
            ) {
                self.set_tun(tun_on);
            }
            ui.add_space(SPACE_XS);
            form_row(ui, "会话上限", |ui| {
                if number_input(ui, &mut self.cfg.tun.max_sessions, 72.0, 1..=4096, "").changed() {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "TCP 空闲超时", |ui| {
                if number_input(
                    ui,
                    &mut self.cfg.tun.tcp_timeout_secs,
                    72.0,
                    30..=86_400,
                    "s",
                )
                .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            form_row(ui, "UDP 空闲超时", |ui| {
                if number_input(ui, &mut self.cfg.tun.udp_timeout, 72.0, 3..=300, "s").changed() {
                    self.dirty = true;
                }
            });
            ui.add_space(SPACE_XS);
            let remote = self.engine.is_remote();
            if self.tun_cap {
                ui.label(
                    egui::RichText::new(if remote {
                        "后台服务已具备 cap_net_admin，可启用 TUN 模式"
                    } else {
                        "当前进程已具备 cap_net_admin，可启用 TUN 模式"
                    })
                    .size(SZ_SMALL)
                    .color(p.tone(Tone::Success).fg),
                );
            } else if self.tun_cap_disk {
                ui.label(
                    egui::RichText::new(if remote {
                        "已授予 cap_net_admin，重启后台服务后生效"
                    } else {
                        "已授予 cap_net_admin，重启 proxyone 后生效"
                    })
                    .size(SZ_SMALL)
                    .color(p.tone(Tone::Warning).fg),
                );
                if remote {
                    ui.add_space(SPACE_XS);
                    if styled_button_sm(ui, "重启后台服务", ButtonVariant::Primary, self.dark)
                        .clicked()
                    {
                        match self.engine.restart_daemon() {
                            Ok(()) => {
                                self.notify((
                                    "正在重启后台服务以应用 TUN 权限…".into(),
                                    p.tone(Tone::Success).fg,
                                ));
                            }
                            Err(e) => {
                                self.notify((
                                    format!("重启后台服务失败: {e}"),
                                    p.tone(Tone::Danger).fg,
                                ));
                            }
                        }
                    }
                }
            } else {
                ui.label(
                    egui::RichText::new("尚未授予 TUN 能力，TUN 模式不可用")
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                );
                ui.add_space(SPACE_XS);
                #[cfg(windows)]
                {
                    // Windows 没有 setcap 等价物：数据面随 daemon 进程运行，
                    // 权限只能来自管理员令牌——提供一条可操作的提权路径。
                    ui.label(
                        egui::RichText::new(
                            "Windows 下启用 TUN 需要后台服务以管理员运行（数据面随后台服务进程）",
                        )
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Danger).fg),
                    );
                    ui.add_space(SPACE_XS);
                    if styled_button_sm(
                        ui,
                        "以管理员启动后台服务（UAC）",
                        ButtonVariant::Primary,
                        self.dark,
                    )
                    .clicked()
                    {
                        let _ = self.engine.stop_daemon();
                        std::thread::sleep(std::time::Duration::from_millis(700));
                        match proxyone_core::platform::daemon_launch::spawn_daemon_elevated(&[]) {
                            Ok(()) => self.notify((
                                "已请求以管理员启动后台服务（UAC），等待连接…".into(),
                                p.tone(Tone::Accent).fg,
                            )),
                            Err(e) => {
                                self.notify((format!("提权启动失败: {e}"), p.tone(Tone::Danger).fg))
                            }
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    if styled_button_sm(ui, "授权 TUN 权限", ButtonVariant::Primary, self.dark)
                        .clicked()
                    {
                        let exe = self.exe_path.clone();
                        match proxyone_core::platform::tun_auth::grant_tun_cap_at(&exe) {
                            Ok(()) => {
                                self.tun_cap_disk =
                                    proxyone_core::platform::tun_auth::file_has_tun_cap(&exe);
                                if self.engine.is_remote() {
                                    self.notify((
                                        "已授予 cap_net_admin，正在重启后台服务以生效…".into(),
                                        p.tone(Tone::Success).fg,
                                    ));
                                    if let Err(e) = self.engine.restart_daemon() {
                                        self.notify((
                                            format!(
                                                "授权成功，但重启后台服务失败: {e}；请手动重启后台代理服务（{}）",
                                                proxyone_core::platform::daemon_launch::SERVICE_HINT
                                            ),
                                            p.tone(Tone::Warning).fg,
                                        ));
                                    }
                                } else {
                                    self.tun_cap =
                                        proxyone_core::platform::tun_embed::has_cap_net_admin();
                                    self.notify((
                                        "已授予 cap_net_admin，重启 proxyone 后生效".into(),
                                        p.tone(Tone::Success).fg,
                                    ));
                                }
                            }
                            Err(e) => {
                                self.notify((format!("授权失败: {e}"), p.tone(Tone::Danger).fg));
                            }
                        }
                    }
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new(format!(
                            "手动授权命令: {}",
                            proxyone_core::platform::tun_auth::grant_hint()
                        ))
                        .size(SZ_CAPTION)
                        .color(p.text_muted),
                    );
                }
            }
            ui.add_space(SPACE_XS);
            #[cfg(not(windows))]
            ui.label(
                egui::RichText::new(
                    "TUN 需要可执行文件带 cap_net_admin；自动更新会替换可执行文件，更新后需重新授权（或在重启后回此页点击授权）",
                )
                .size(SZ_CAPTION)
                .color(p.text_muted),
            );
        });
    }

    fn about_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(ui, self.dark, "关于与更新", None, |ui| {
                match self.update_ui {
                    UpdateUi::Idle => {
                        if self.pending_update_tag().is_some() {
                            if styled_button(ui, "下载并更新", ButtonVariant::Primary, self.dark)
                                .clicked()
                            {
                                self.start_download();
                            }
                        } else if styled_button_sm(
                            ui,
                            "检查更新",
                            ButtonVariant::Secondary,
                            self.dark,
                        )
                        .clicked()
                        {
                            self.check_updates(true);
                        }
                    }
                    UpdateUi::Checking => {
                        ui.add(egui::Spinner::new().color(p.text));
                        ui.label(
                            egui::RichText::new("检查中")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                    }
                    UpdateUi::Downloading => {
                        ui.label(
                            egui::RichText::new("下载中")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                    }
                    UpdateUi::Ready => {
                        if styled_button(ui, "重启并完成更新", ButtonVariant::Primary, self.dark)
                            .clicked()
                        {
                            let ctx = ui.ctx().clone();
                            self.finish_update(&ctx);
                        }
                    }
                }
            });
            ui.add_space(SPACE_XS);
            ui.label(
                egui::RichText::new(format!(
                    "当前版本 v{}",
                    proxyone_core::update::CURRENT_VERSION
                ))
                .size(SZ_SMALL)
                .color(p.text_muted),
            );
            match self.update_ui {
                UpdateUi::Downloading => {
                    let (dl, total) = self.update_downloaded_total();
                    ui.add_space(SPACE_XS);
                    if total > 0 {
                        ui.add(
                            egui::ProgressBar::new((dl as f32 / total as f32).clamp(0.0, 1.0))
                                .show_percentage()
                                .desired_width(ui.available_width()),
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "{} / {} · 优先经本网关下载（享受上游故障切换）",
                                fmt_bytes(dl),
                                fmt_bytes(total)
                            ))
                            .size(SZ_CAPTION)
                            .color(p.text_muted),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("准备下载…")
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                    }
                }
                UpdateUi::Ready => {
                    let tag = self.pending_update_tag().unwrap_or_default();
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new(format!("{tag} 已就绪，点击「重启并完成更新」生效"))
                            .size(SZ_SMALL)
                            .color(p.tone(Tone::Success).fg),
                    );
                }
                UpdateUi::Idle if self.pending_update_tag().is_some() => {
                    let tag = self.pending_update_tag().unwrap_or_default();
                    ui.add_space(SPACE_XS);
                    ui.label(
                        egui::RichText::new(format!("发现新版本 {tag}"))
                            .size(SZ_SMALL)
                            .color(p.tone(Tone::Success).fg),
                    );
                }
                _ => {}
            }
        });
    }
}
