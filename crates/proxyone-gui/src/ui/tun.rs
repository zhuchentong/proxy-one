//! 独立「TUN 模式」页：开关、权限、会话超时与绕过 TUN 地址。

use eframe::egui;

use super::App;
use super::icons;
use super::theme::{SPACE_MD, SPACE_SM, SPACE_XS, SZ_SMALL, Tone, palette};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, banner, button_with_icon, card, form_row,
    icon_button_svg, number_input, page_header, page_scroll, section_header, styled_button_sm,
    switch_row, text_input,
};

impl App {
    pub(crate) fn tun_view(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.page = super::Page::Main;
        }

        page_header(
            ui,
            self.dark,
            "TUN 模式",
            Some("虚拟网卡全局接管本机流量"),
            |_| {},
        );
        ui.add_space(SPACE_SM);
        self.error_banner(ui);
        if let Some(err) = self.tun_error.clone() {
            banner(ui, &err, Tone::Danger, self.dark);
            ui.add_space(SPACE_SM);
        }

        if !proxyone_core::platform::tun_auth::supported() {
            page_scroll(ui, "tun", true, 120.0, |ui| {
                banner(ui, "当前平台不支持 TUN 模式", Tone::Warning, self.dark);
            });
            return;
        }

        page_scroll(ui, "tun", true, 120.0, |ui| {
            self.tun_switch_card(ui, &p);
            ui.add_space(SPACE_MD);
            self.tun_timeout_card(ui, &p);
            ui.add_space(SPACE_MD);
            self.tun_bypass_card(ui, &p);
            ui.add_space(SPACE_MD);
            ui.label(
                egui::RichText::new("修改后需通过底部保存按钮应用。")
                    .size(SZ_SMALL)
                    .color(p.text_muted),
            );
        });
    }

    fn tun_switch_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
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
                        "已授予 TUN 权限，重启后台服务后生效"
                    } else {
                        "已授予 TUN 权限，重启 proxyone 后生效"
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
                                        "已授予 TUN 权限（cap_net_admin,cap_net_raw），正在重启后台服务以生效…".into(),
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
                                        "已授予 TUN 权限（cap_net_admin,cap_net_raw），重启 proxyone 后生效".into(),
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
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                    );
                }
            }
            ui.add_space(SPACE_XS);
            #[cfg(not(windows))]
            ui.label(
                egui::RichText::new(
                    "TUN 需要可执行文件带 cap_net_admin,cap_net_raw；自动更新会替换可执行文件，更新后需重新授权（或在重启后回此页点击授权）",
                )
                .size(SZ_SMALL)
                .color(p.text_muted),
            );
        });
    }

    fn tun_timeout_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(ui, self.dark, "会话与超时", None, |_| {});
            ui.add_space(SPACE_SM);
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
            ui.label(
                egui::RichText::new(
                    "WireGuard keepalive 通常为 25s，建议将 UDP 空闲超时设置为 60s 以上",
                )
                .size(SZ_SMALL)
                .color(p.text_muted),
            );
            ui.add_space(SPACE_SM);
            if cfg!(target_os = "linux") {
                let mut icmp_forward = self.cfg.tun.icmp_forward;
                if switch_row(
                    ui,
                    self.dark,
                    "ICMP 直连转发（Linux）",
                    "允许真实单播 IPv4 ping 直连；fake-IP/非单播目标始终本地合成应答；ICMP 不走代理与分流",
                    &mut icmp_forward,
                ) {
                    self.cfg.tun.icmp_forward = icmp_forward;
                    self.dirty = true;
                }
            } else {
                ui.label(
                    egui::RichText::new("当前平台仅支持合成 ICMP Echo Reply，不支持 ICMP 直连转发")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            }
        });
    }

    fn tun_bypass_card(&mut self, ui: &mut egui::Ui, p: &super::theme::Palette) {
        let linux = cfg!(target_os = "linux");
        card(ui, p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            section_header(ui, self.dark, "绕过 TUN 的地址", None, |_| {});
            ui.add_space(SPACE_SM);
            if linux {
                let mut auto = self.cfg.tun.auto_bypass_direct;
                if switch_row(
                    ui,
                    self.dark,
                    "自动绕过直连/子网路由（Linux）",
                    "把 main 表中非物理出口的路由（如 WireGuard 的 wg0 网段）自动同步到 TUN 旁路表；只增删本程序安装的项",
                    &mut auto,
                ) {
                    self.cfg.tun.auto_bypass_direct = auto;
                    self.dirty = true;
                    self.tun_error = None;
                }
                ui.add_space(SPACE_SM);
            } else {
                ui.label(
                    egui::RichText::new("自动同步直连/子网路由仅 Linux 生效；当前平台仍仅在 main 表添加 /32 绕过路由。")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                ui.add_space(SPACE_SM);
            }
            let mut remove_idx = None;
            for i in 0..self.cfg.tun.bypass_cidrs.len() {
                let mut value = self.cfg.tun.bypass_cidrs[i].clone();
                let mut changed = false;
                let mut remove = false;
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 40.0).max(120.0);
                    let placeholder = if linux {
                        "例如 39.107.90.188 或 10.66.0.0/24"
                    } else {
                        "例如 39.107.90.188"
                    };
                    changed = text_input(ui, &mut value, w, placeholder, true).changed();
                    remove =
                        icon_button_svg(ui, icons::trash(), "删除地址", Tone::Danger, self.dark)
                            .clicked();
                });
                if changed {
                    self.cfg.tun.bypass_cidrs[i] = value;
                    self.dirty = true;
                    self.tun_error = None;
                }
                if remove {
                    remove_idx = Some(i);
                }
                ui.add_space(SPACE_XS);
            }
            if let Some(idx) = remove_idx
                && idx < self.cfg.tun.bypass_cidrs.len()
            {
                self.cfg.tun.bypass_cidrs.remove(idx);
                self.dirty = true;
                self.tun_error = None;
            }
            if button_with_icon(
                ui,
                icons::plus(),
                "添加地址",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                self.dark,
            )
            .clicked()
            {
                self.cfg.tun.bypass_cidrs.push(String::new());
                self.dirty = true;
                self.tun_error = None;
            }
            ui.add_space(SPACE_XS);
            ui.label(
                egui::RichText::new(if linux {
                    "支持 IPv4 地址或 CIDR 网段（如 WireGuard 服务端 39.107.90.188 或对端网段 10.66.0.0/24）；保存时规范化网络地址并去重。若命中 main 表中更具体的路由会直接复制到旁路表，不覆盖系统路由。"
                } else {
                    "当前平台仅支持 IPv4 单地址（/32），例如 WireGuard 服务端 39.107.90.188；保存时自动规范化为 IP/32 并去重。"
                })
                .size(SZ_SMALL)
                .color(p.text_muted),
            );
        });
    }
}
