//! 主界面各视图与卡片：状态、上游列表、添加表单与页脚。

use eframe::egui;

use super::App;
use super::icons;
use super::stats::samples;
use super::theme::{
    SPACE_LG, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, SZ_NUM, SZ_SECTION, SZ_SMALL, SZ_TITLE,
    Tone, palette,
};
use super::widgets::{
    ButtonSize, ButtonVariant, CardVariant, badge, banner, button_with_icon, card, checkbox,
    icon_button_svg, latency_color, phase_indicator, select_input, status_dot, status_indicator,
    status_tone, styled_button, styled_button_sm, text_input, text_input_secret, toggle_switch,
};
use proxyone_client::IncidentalChange;
use proxyone_core::config::{self, UpstreamConfig, UpstreamKind};
use proxyone_core::engine::{HealthStatus, Phase, Snapshot};
use proxyone_core::util::fmt_bytes;

impl App {
    pub(crate) fn status_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let p = palette(self.dark);
        let (tone, label) = phase_indicator(snap.phase);
        let running = matches!(
            snap.phase,
            Phase::Running | Phase::Starting | Phase::Stopping
        );
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                status_indicator(ui, tone, label, self.dark, SZ_TITLE);
                if let Some(e) = &snap.error {
                    ui.colored_label(p.danger, egui::RichText::new(e).size(SZ_SMALL));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if running {
                        if button_with_icon(
                            ui,
                            icons::square(),
                            "停止",
                            ButtonVariant::Danger,
                            ButtonSize::Md,
                            self.dark,
                        )
                        .clicked()
                        {
                            self.engine.stop();
                        }
                    } else if button_with_icon(
                        ui,
                        icons::play(),
                        "启动",
                        ButtonVariant::Primary,
                        ButtonSize::Md,
                        self.dark,
                    )
                    .clicked()
                    {
                        let cfg = self.cfg.clone();
                        self.engine.start(cfg);
                    }
                });
            });
            let (tot_up, tot_down, tot_conns, tot_rup, tot_rdown) = snap.traffic_totals();
            ui.add_space(SPACE_MD);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("实时上传")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(format!("{}/s", fmt_bytes(tot_rup)))
                            .monospace()
                            .size(SZ_NUM),
                    );
                });
                ui.add_space(SPACE_LG);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("实时下载")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(format!("{}/s", fmt_bytes(tot_rdown)))
                            .monospace()
                            .size(SZ_NUM),
                    );
                });
                let w = (ui.available_width() - SPACE_XS).clamp(40.0, 160.0);
                draw_sparkline(
                    ui,
                    &self.rate_history,
                    egui::vec2(w, 26.0),
                    p.accent,
                    p.field,
                );
            });
            ui.add_space(SPACE_SM);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(format!("监听 {}", snap.listen))
                        .monospace()
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                ui.add_space(SPACE_SM);
                ui.label(
                    egui::RichText::new("当前上游")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                badge(
                    ui,
                    snap.active.as_deref().unwrap_or("—"),
                    Tone::Accent,
                    self.dark,
                );
            });
            if tot_conns > 0 || tot_up > 0 || tot_down > 0 {
                ui.add_space(SPACE_XS);
                ui.label(
                    egui::RichText::new(format!(
                        "累计上传 {}   累计下载 {}   连接 {}",
                        fmt_bytes(tot_up),
                        fmt_bytes(tot_down),
                        tot_conns
                    ))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
            }
        });
    }

    pub(crate) fn error_banner(&mut self, ui: &mut egui::Ui) {
        if let Some(msg) = self.version_error.clone() {
            banner(
                ui,
                &format!("后台服务版本不兼容（已限制写操作，请重启界面）：{msg}"),
                Tone::Danger,
                self.dark,
            );
            ui.add_space(SPACE_SM);
        }
    }

    pub(crate) fn section_row(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let enabled = snap.upstreams.iter().filter(|u| !u.disabled).count();
        let title = if enabled == snap.upstreams.len() {
            format!("上游 · {}", snap.upstreams.len())
        } else {
            format!(
                "上游 · {}（{} 个已停用）",
                snap.upstreams.len(),
                snap.upstreams.len() - enabled
            )
        };
        let all_off = !snap.upstreams.is_empty() && enabled == 0;
        super::widgets::section_header(ui, self.dark, &title, None, |ui| {
            if button_with_icon(
                ui,
                icons::plus(),
                "添加",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                self.dark,
            )
            .clicked()
            {
                self.show_add = !self.show_add;
                if self.show_add {
                    self.new_user.clear();
                    self.new_pass.clear();
                }
            }
            // 测试进行中（本窗口点的，或托盘/扩展触发的）按钮禁用并改文案，避免重复触发
            let testing = self.test_all.is_some() || snap.testing_all;
            let label = if testing {
                "测试中…"
            } else {
                "测试全部"
            };
            let clicked = ui
                .add_enabled_ui(!testing, |ui| {
                    button_with_icon(
                        ui,
                        icons::refresh(),
                        label,
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        self.dark,
                    )
                })
                .inner
                .on_hover_text("并发测试所有启用的上游，完成后在这里给出汇总")
                .clicked();
            if clicked {
                self.start_test_all();
            }
        });
        if all_off {
            ui.add_space(SPACE_XXS);
            ui.label(
                egui::RichText::new("全部上游已停用：未命中转发规则的连接将直连")
                    .size(SZ_SMALL)
                    .color(palette(self.dark).tone(Tone::Warning).fg),
            );
        }
    }

    /// 点「测试全部」：记下基线、触发引擎测试；结果齐了由 [`Self::poll_test_all`] 给汇总。
    pub(crate) fn start_test_all(&mut self) {
        if self.test_all.is_some() {
            return;
        }
        let warning = palette(self.dark).tone(Tone::Warning).fg;
        if !self.engine.is_running() {
            self.notify(("引擎未运行，无法测试上游".into(), warning));
            return;
        }
        let snap = self.engine.snapshot();
        let enabled = snap.upstreams.iter().filter(|u| !u.disabled).count();
        if enabled == 0 {
            let msg = if snap.upstreams.is_empty() {
                "没有可测试的上游"
            } else {
                "全部上游已停用，没有可测试的上游"
            };
            self.notify((msg.into(), warning));
            return;
        }
        // 托盘、扩展或另一个窗口已经触发了同一轮：不再重复触发，只跟着等结果
        let seen_running = snap.testing_all;
        self.test_all = Some(TestAll {
            started: std::time::Instant::now(),
            baseline: baseline_of(&snap),
            seen_running,
        });
        if !seen_running {
            self.engine.test_all();
        }
        self.notify((
            format!("已开始测试 {enabled} 个上游，完成后在这里提示结果"),
            palette(self.dark).tone(Tone::Accent).fg,
        ));
    }

    /// 每帧检查「测试全部」是否结束：结束了给汇总，太久没结果给超时提示。
    pub(crate) fn poll_test_all(&mut self, snap: &Snapshot) {
        let timeout =
            std::time::Duration::from_secs(test_all_timeout_secs(self.cfg.health.timeout_secs));
        let Some(run) = self.test_all.as_mut() else {
            return;
        };
        if snap.testing_all {
            run.seen_running = true;
        }
        // 先看是否已结束：窗口收在托盘里时不会逐帧轮询，回来时早过了超时线，
        // 但这一轮其实已经测完——该给汇总，而不是超时
        if test_all_finished(snap, run) {
            let (msg, tone) = test_all_summary(snap, &run.baseline);
            self.test_all = None;
            self.notify((msg, palette(self.dark).tone(tone).fg));
            return;
        }
        if run.started.elapsed() >= timeout {
            self.test_all = None;
            self.notify((
                "等待测试结果超时，请到日志页查看各上游的测试记录".into(),
                palette(self.dark).tone(Tone::Warning).fg,
            ));
        }
    }

    /// 首页启停开关：即改即存、即时生效，不重启引擎。
    pub(crate) fn set_upstream_enabled(&mut self, i: usize, on: bool) {
        if !self.upstream_toggle_ready(i) {
            self.notify((
                "上游列表有未保存的增删或改名，请先保存再使用启停开关".into(),
                palette(self.dark).tone(Tone::Warning).fg,
            ));
            return;
        }
        let Some(name) = self.cfg.upstreams.get(i).map(|u| u.name.clone()) else {
            return;
        };
        if self.persist_incidental(IncidentalChange::UpstreamEnabled { index: i, on }) {
            let msg = if on {
                format!("已启用上游 [{name}]，即时生效")
            } else {
                format!("已停用上游 [{name}]：新连接不再经过它，在途连接不受影响")
            };
            self.notify((msg, palette(self.dark).tone(Tone::Success).fg));
        }
    }

    pub(crate) fn upstream_card(&mut self, ui: &mut egui::Ui, snap: &Snapshot, i: usize) {
        let p = palette(self.dark);
        let st = snap.upstreams.get(i);
        let is_active = st
            .map(|u| Some(u.name.as_str()) == snap.active.as_deref())
            .unwrap_or(false);
        // 引擎停了以后残留的 testing 标记不再当真（引擎线程被回收时可能来不及清）
        let running = matches!(snap.phase, Phase::Running | Phase::Starting);
        let testing = running && st.is_some_and(|u| u.testing);
        let disabled = st.is_some_and(|u| u.disabled);
        let accent = if disabled {
            Tone::Neutral
        } else {
            row_accent(st.map(|u| u.status), testing)
        };
        let toggle_ready = self.upstream_toggle_ready(i);
        let variant = if is_active {
            CardVariant::Active
        } else {
            CardVariant::Default
        };
        let editing = self.row_edit.as_ref().is_some_and(|e| e.idx == i);
        let pending = self.upstream_pending(i);

        let mut begin = false;
        let mut confirm = false;
        let mut cancel = false;
        let mut toggle: Option<bool> = None;
        let resp = card(ui, &p, variant, |ui| {
            ui.set_min_width(ui.available_width());
            if editing {
                let Some(edit) = &mut self.row_edit else {
                    return;
                };
                let pri = self.cfg.upstreams[i].priority;
                ui.horizontal_wrapped(|ui| {
                    badge(ui, &format!("P{pri}"), Tone::Accent, self.dark);
                    text_input(ui, &mut edit.draft_mut().name, 110.0, "名称", false);
                    select_input(
                        ui,
                        format!("edit-kind{i}"),
                        edit.draft().kind.label(),
                        76.0,
                        |ui| {
                            for k in [UpstreamKind::Auto, UpstreamKind::Http, UpstreamKind::Socks5]
                            {
                                ui.selectable_value(&mut edit.draft_mut().kind, k, k.label());
                            }
                        },
                    );
                });
                ui.add_space(SPACE_XS);
                let addr_w = ui.available_width().max(120.0);
                text_input(
                    ui,
                    &mut edit.draft_mut().addr,
                    addr_w,
                    "地址 host:port",
                    true,
                );
                ui.add_space(SPACE_XS);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("凭据")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    text_input(
                        ui,
                        edit.draft_mut().username.get_or_insert_default(),
                        110.0,
                        "用户名（可选）",
                        false,
                    );
                    text_input_secret(
                        ui,
                        edit.draft_mut().password.get_or_insert_default(),
                        110.0,
                        "密码（可选）",
                    );
                    ui.label(
                        egui::RichText::new("留空即不使用，保存后生效")
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                });
                ui.add_space(SPACE_XS);
                ui.horizontal(|ui| {
                    if styled_button_sm(ui, "保存", ButtonVariant::Primary, self.dark).clicked() {
                        confirm = true;
                    }
                    if styled_button_sm(ui, "取消", ButtonVariant::Tertiary, self.dark).clicked()
                    {
                        cancel = true;
                    }
                });
            } else {
                let pri = self.cfg.upstreams[i].priority;
                let name = self.cfg.upstreams[i].name.clone();
                let enabled = self.cfg.upstreams[i].enabled;
                let kind_label = self.cfg.upstreams[i].kind.label();
                ui.horizontal(|ui| {
                    badge(ui, &format!("P{pri}"), Tone::Accent, self.dark);
                    ui.add(
                        egui::Label::new(egui::RichText::new(&name).strong().size(SZ_SECTION))
                            .truncate(),
                    );
                    if pending {
                        badge(ui, "待保存", Tone::Warning, self.dark);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 启停开关：即改即存，不用点「保存并应用」
                        let mut on = enabled;
                        let resp = ui
                            .add_enabled_ui(toggle_ready, |ui| {
                                toggle_switch(ui, &mut on, self.dark)
                            })
                            .inner
                            .on_hover_text(if toggle_ready {
                                if enabled {
                                    "临时停用：不参与选路、不做健康检查，即时生效"
                                } else {
                                    "重新启用，即时生效"
                                }
                            } else {
                                "上游有未保存的增删或改名，保存后才能启停"
                            });
                        if resp.changed() && on != enabled {
                            toggle = Some(on);
                        }
                        if disabled {
                            badge(ui, "已停用", Tone::Neutral, self.dark);
                            return;
                        }
                        if testing {
                            ui.add(egui::Spinner::new().color(p.text));
                            ui.label(
                                egui::RichText::new("测试中")
                                    .size(SZ_SMALL)
                                    .color(p.text_muted),
                            );
                        } else if st.is_some_and(|u| u.last_check_failed) {
                            // 最近一次探测失败：明确说出来，而不是显示上一次成功时量到的延迟
                            ui.label(
                                egui::RichText::new("探测失败")
                                    .monospace()
                                    .size(SZ_SMALL)
                                    .color(p.danger),
                            );
                        } else {
                            match st.and_then(|u| u.latency_ms) {
                                Some(ms) => {
                                    let c = latency_color(ms, self.dark);
                                    ui.label(
                                        egui::RichText::new(format!("{ms} ms"))
                                            .monospace()
                                            .size(SZ_SMALL)
                                            .color(c),
                                    );
                                }
                                None => {
                                    ui.label(
                                        egui::RichText::new("— ms")
                                            .monospace()
                                            .size(SZ_SMALL)
                                            .color(p.text_muted),
                                    );
                                }
                            }
                        }
                        match st {
                            Some(u) => {
                                let tone = status_tone(u.status);
                                status_indicator(ui, tone, u.status.label(), self.dark, SZ_SMALL);
                            }
                            None => {
                                status_indicator(ui, Tone::Neutral, "未知", self.dark, SZ_SMALL);
                            }
                        }
                    });
                });
                ui.add_space(SPACE_XXS);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&self.cfg.upstreams[i].addr)
                            .monospace()
                            .size(SZ_SMALL)
                            .color(p.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(kind_label)
                                .size(SZ_SMALL)
                                .color(p.text_muted),
                        );
                    });
                });
                ui.add_space(SPACE_XS);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button_svg(
                            ui,
                            icons::trash(),
                            "删除（保存后生效）",
                            Tone::Danger,
                            self.dark,
                        )
                        .clicked()
                        {
                            self.pending_action = Some(RowAction::Del(i));
                        }
                        if icon_button_svg(
                            ui,
                            icons::arrow_down(),
                            "下移",
                            Tone::Neutral,
                            self.dark,
                        )
                        .clicked()
                        {
                            self.pending_action = Some(RowAction::Down(i));
                        }
                        if icon_button_svg(ui, icons::arrow_up(), "上移", Tone::Neutral, self.dark)
                            .clicked()
                        {
                            self.pending_action = Some(RowAction::Up(i));
                        }
                        if icon_button_svg(
                            ui,
                            icons::pencil(),
                            "编辑名称/地址/类型",
                            Tone::Neutral,
                            self.dark,
                        )
                        .clicked()
                        {
                            begin = true;
                        }
                    });
                });
            }
            if let Some(u) = st.filter(|u| u.conns > 0 || u.rate_up > 0 || u.rate_down > 0) {
                ui.add_space(SPACE_XS);
                let rate = if u.rate_up > 0 || u.rate_down > 0 {
                    format!(
                        "↑ {}/s  ↓ {}/s    ",
                        fmt_bytes(u.rate_up),
                        fmt_bytes(u.rate_down)
                    )
                } else {
                    String::new()
                };
                ui.label(
                    egui::RichText::new(format!(
                        "{rate}累计 ↑ {}  ↓ {}    连接 {}",
                        fmt_bytes(u.bytes_up),
                        fmt_bytes(u.bytes_down),
                        u.conns
                    ))
                    .size(SZ_SMALL)
                    .color(p.text_muted),
                );
            }
        });
        // 左侧状态色条：贴卡片左缘、避开圆角的竖条
        let r = resp.response.rect;
        let bar = egui::Rect::from_min_max(
            r.left_top() + egui::vec2(0.0, 7.0),
            r.left_bottom() + egui::vec2(3.0, -7.0),
        );
        ui.painter_at(r).rect_filled(bar, 1.0, p.tone(accent).fg);

        if begin {
            self.begin_row_edit(i);
        }
        if let Some(on) = toggle {
            self.set_upstream_enabled(i, on);
        }
        if confirm {
            self.confirm_row_edit();
        }
        if cancel {
            self.cancel_row_edit();
        }
    }

    pub(crate) fn add_card(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        card(ui, &p, CardVariant::Default, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(egui::RichText::new("添加上游").strong().size(SZ_SECTION));
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("名称")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.new_name, 110.0, "", false);
                ui.label(
                    egui::RichText::new("地址")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.new_addr, 180.0, "", true);
                ui.label(
                    egui::RichText::new("类型")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                select_input(ui, "new-kind", self.new_kind.label(), 72.0, |ui| {
                    for k in [UpstreamKind::Auto, UpstreamKind::Http, UpstreamKind::Socks5] {
                        ui.selectable_value(&mut self.new_kind, k, k.label());
                    }
                });
            });
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("凭据")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                text_input(ui, &mut self.new_user, 120.0, "用户名（可选）", false);
                text_input_secret(ui, &mut self.new_pass, 120.0, "密码（可选）");
                ui.label(
                    egui::RichText::new("留空即不使用")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
                checkbox(ui, &mut self.new_top, "置顶", self.dark);
            });
            ui.add_space(SPACE_SM);
            ui.horizontal(|ui| {
                if button_with_icon(
                    ui,
                    icons::plus(),
                    "添加",
                    ButtonVariant::Primary,
                    ButtonSize::Sm,
                    self.dark,
                )
                .clicked()
                {
                    self.submit_new_upstream();
                }
                if styled_button_sm(ui, "取消", ButtonVariant::Tertiary, self.dark).clicked() {
                    self.show_add = false;
                }
            });
        });
    }

    /// 页脚：未保存标记 + 「保存并应用」。自带底部留白，
    /// 调用方的预算应预留 [`App::FOOTER_H`] 高度。
    pub(crate) fn footer(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.dark);
        let can_save = self.dirty;
        let running = self.engine.is_running();
        let label = if running {
            "保存并应用"
        } else {
            "保存配置"
        };
        let hint = if running {
            "保存后将重启引擎，现有连接会断开"
        } else {
            "保存配置（引擎未运行，不会重启）"
        };
        ui.horizontal(|ui| {
            if self.dirty {
                status_dot(ui, Tone::Warning, self.dark);
                ui.label(
                    egui::RichText::new("有未保存修改")
                        .size(SZ_SMALL)
                        .color(p.tone(Tone::Warning).fg),
                );
            } else {
                ui.label(
                    egui::RichText::new("无未保存修改")
                        .size(SZ_SMALL)
                        .color(p.text_muted),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clicked = ui
                    .add_enabled_ui(can_save, |ui| {
                        styled_button(ui, label, ButtonVariant::Primary, self.dark)
                            .on_hover_text(hint)
                            .clicked()
                    })
                    .inner;
                if clicked {
                    self.save_and_apply();
                }
            });
        });
        ui.add_space(SPACE_MD);
    }

    /// 进入行编辑：快照该行原值为草稿（同刻关闭其它行的编辑）。
    pub(crate) fn begin_row_edit(&mut self, i: usize) {
        if let Some(u) = self.cfg.upstreams.get(i) {
            self.row_edit = Some(RowEdit::begin(i, u));
        }
    }

    /// 确认编辑：草稿写回配置并标记未保存；行号失效时静默丢弃。
    pub(crate) fn confirm_row_edit(&mut self) {
        if let Some(e) = self.row_edit.take() {
            let (i, mut draft) = e.confirm();
            normalize_creds(&mut draft.username);
            normalize_creds(&mut draft.password);
            if let Some(slot) = self.cfg.upstreams.get_mut(i) {
                *slot = draft;
                self.dirty = true;
            }
        }
    }

    /// 取消编辑：直接丢弃草稿。
    pub(crate) fn cancel_row_edit(&mut self) {
        self.row_edit = None;
    }

    fn submit_new_upstream(&mut self) {
        let name = self.new_name.trim().to_string();
        let addr = self.new_addr.trim().to_string();
        if name.is_empty() || addr.is_empty() || !addr.contains(':') {
            self.notify((
                "添加失败：名称与地址必填，地址需为 host:port".into(),
                palette(self.dark).tone(Tone::Danger).fg,
            ));
            return;
        }
        let priority = if self.new_top {
            0
        } else {
            self.cfg.upstreams.len() as i32 + 1
        };
        let mut username = Some(std::mem::take(&mut self.new_user));
        let mut password = Some(std::mem::take(&mut self.new_pass));
        normalize_creds(&mut username);
        normalize_creds(&mut password);
        self.cfg.upstreams.push(config::UpstreamConfig {
            name,
            addr,
            kind: self.new_kind,
            priority,
            username,
            password,
            enabled: true,
        });
        crate::ui::renumber_priorities(&mut self.cfg.upstreams);
        self.new_name.clear();
        self.new_addr.clear();
        self.show_add = false;
        self.dirty = true;
    }
}

/// 空凭据归一为 `None`：写盘干净，语义与引擎侧「空串视为未配置」一致。
fn normalize_creds(v: &mut Option<String>) {
    if v.as_deref().is_none_or(str::is_empty) {
        *v = None;
    }
}

/// Hero 迷你速率图：底部场色 + 品牌色折线（取最近 60 个每秒采样）。
fn draw_sparkline(
    ui: &mut egui::Ui,
    history: &std::collections::VecDeque<samples::Sample>,
    size: egui::Vec2,
    line: egui::Color32,
    bg: egui::Color32,
) {
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, bg);
    let pts = samples::sparkline_points(history, 60);
    if pts.len() >= 2 {
        let points: Vec<egui::Pos2> = pts
            .iter()
            .map(|(x, y)| {
                egui::pos2(
                    rect.left() + 2.0 + x * (rect.width() - 4.0),
                    rect.top() + 2.0 + y * (rect.height() - 4.0),
                )
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, line)));
    }
}

/// 上游行编辑状态：进入时快照原值为草稿，编辑只改草稿；
/// 确认时消费自身返回 `(行号, 草稿)` 供写回，取消直接丢弃。
pub(crate) struct RowEdit {
    pub(crate) idx: usize,
    draft: UpstreamConfig,
}

impl RowEdit {
    pub(crate) fn begin(idx: usize, original: &UpstreamConfig) -> Self {
        RowEdit {
            idx,
            draft: original.clone(),
        }
    }

    pub(crate) fn draft(&self) -> &UpstreamConfig {
        &self.draft
    }

    pub(crate) fn draft_mut(&mut self) -> &mut UpstreamConfig {
        &mut self.draft
    }

    pub(crate) fn confirm(self) -> (usize, UpstreamConfig) {
        (self.idx, self.draft)
    }
}

/// 行首状态色条语义：绿=健康、红=故障、中性=未知/无数据，测试中一律警告色。
fn row_accent(status: Option<HealthStatus>, testing: bool) -> Tone {
    if testing {
        return Tone::Warning;
    }
    match status {
        Some(HealthStatus::Up) => Tone::Success,
        Some(HealthStatus::Down) => Tone::Danger,
        Some(HealthStatus::Unknown) | None => Tone::Neutral,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RowAction {
    Up(usize),
    Down(usize),
    Del(usize),
}

/// 「测试全部」的等待状态：从点击到结果齐了（或超时）。
pub(crate) struct TestAll {
    /// 点击的时刻，用于超时兜底。
    pub(crate) started: std::time::Instant,
    /// 点击时各上游的 `(累计检查次数, 累计失败次数)`：分辨哪些结果属于这一轮。
    baseline: Vec<(u64, u64)>,
    /// 是否看到过引擎的「测试进行中」：看到过就以引擎收尾为准，不看计数。
    seen_running: bool,
}

fn baseline_of(snap: &Snapshot) -> Vec<(u64, u64)> {
    snap.upstreams
        .iter()
        .map(|u| (u.checks_total, u.checks_failed))
        .collect()
}

/// 等待测试结果的上限：引擎单次探测最多 `timeout_secs * 2 + 2` 秒，再留出收尾的余量。
pub(crate) fn test_all_timeout_secs(timeout_secs: u64) -> u64 {
    timeout_secs.max(1) * 2 + 12
}

/// 这一轮测试是否已经结束。
///
/// 引擎说还在测就是没结束。引擎已收尾时：看到过进行中 → 结束；没看到过（整轮快到
/// 推送跳过了那个瞬间，或触发根本没生效）→ 至少等到有这一轮的新结果才算结束，
/// 否则继续等，由超时提示收场。
fn test_all_finished(snap: &Snapshot, run: &TestAll) -> bool {
    if snap.testing_all || snap.upstreams.iter().any(|u| u.testing) {
        return false;
    }
    if run.seen_running {
        return true;
    }
    run.started.elapsed() >= std::time::Duration::from_millis(300)
        && snap.upstreams.iter().enumerate().any(|(i, u)| {
            run.baseline
                .get(i)
                .is_some_and(|&(total, _)| u.checks_total > total)
        })
}

/// 「测试全部」的汇总提示：对比点击时的计数，只统计这一轮真正测过的启用上游。
/// 返回 `(提示文字, 语气)`；全成功是 Success，有失败是 Warning。
pub(crate) fn test_all_summary(snap: &Snapshot, baseline: &[(u64, u64)]) -> (String, Tone) {
    let mut ok = 0usize;
    let mut skipped = 0usize;
    let mut failed: Vec<&str> = Vec::new();
    for (i, u) in snap.upstreams.iter().enumerate() {
        if u.disabled {
            continue;
        }
        match baseline.get(i) {
            Some(&(total, failed_before)) if u.checks_total > total => {
                if u.checks_failed > failed_before {
                    failed.push(u.name.as_str());
                } else {
                    ok += 1;
                }
            }
            // 没有新结果：这一轮没测到（如 TUN 环路保护跳过），原因在日志里
            _ => skipped += 1,
        }
    }
    let mut msg = format!("测试完成：{ok} 个可用");
    if !failed.is_empty() {
        msg.push_str(&format!(
            "，{} 个失败（{}）",
            failed.len(),
            failed.join("、")
        ));
    }
    if skipped > 0 {
        msg.push_str(&format!("，{skipped} 个未测（原因见日志）"));
    }
    (
        msg,
        if failed.is_empty() {
            Tone::Success
        } else {
            Tone::Warning
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::theme::Tone;
    use super::{
        RowEdit, TestAll, baseline_of, normalize_creds, row_accent, test_all_finished,
        test_all_summary, test_all_timeout_secs,
    };
    use proxyone_core::config::UpstreamConfig;
    use proxyone_core::engine::{HealthStatus, Phase, Snapshot, UpstreamState};

    fn sample() -> UpstreamConfig {
        UpstreamConfig {
            name: "a".into(),
            addr: "host:1".into(),
            kind: Default::default(),
            priority: 1,
            username: None,
            password: None,
            enabled: true,
        }
    }

    fn state(name: &str, checks: (u64, u64)) -> UpstreamState {
        UpstreamState {
            name: name.into(),
            status: HealthStatus::Up,
            detected: None,
            latency_ms: Some(20),
            last_check: None,
            fail_streak: 0,
            ok_streak: 0,
            conns: 0,
            bytes_up: 0,
            bytes_down: 0,
            rate_up: 0,
            rate_down: 0,
            peak_up: 0,
            peak_down: 0,
            peak_at: None,
            checks_total: checks.0,
            checks_failed: checks.1,
            testing: false,
            last_check_failed: false,
            disabled: false,
        }
    }

    fn snap(upstreams: Vec<UpstreamState>, testing_all: bool) -> Snapshot {
        Snapshot {
            phase: Phase::Running,
            listen: "127.0.0.1:8888".into(),
            error: None,
            upstreams,
            active: None,
            logs: Vec::new(),
            pool: Default::default(),
            rules: Vec::new(),
            testing_all,
        }
    }

    /// 点击时两个上游各有 5 次检查、0 次失败；之后 a 成功、b 失败。
    fn run_and_result() -> (TestAll, Snapshot) {
        let at_click = snap(vec![state("a", (5, 0)), state("b", (5, 0))], false);
        let run = TestAll {
            started: std::time::Instant::now(),
            baseline: baseline_of(&at_click),
            seen_running: true,
        };
        let after = snap(vec![state("a", (6, 0)), state("b", (6, 1))], false);
        (run, after)
    }

    #[test]
    fn summary_counts_only_results_of_this_round() {
        let (run, after) = run_and_result();
        let (msg, tone) = test_all_summary(&after, &run.baseline);
        assert_eq!(msg, "测试完成：1 个可用，1 个失败（b）");
        assert_eq!(tone, Tone::Warning);

        // 全部成功
        let all_ok = snap(vec![state("a", (6, 0)), state("b", (6, 0))], false);
        assert_eq!(
            test_all_summary(&all_ok, &run.baseline),
            ("测试完成：2 个可用".to_string(), Tone::Success)
        );

        // 没有新结果的上游算未测；已停用的不参与
        let partial = snap(
            vec![state("a", (6, 0)), state("b", (5, 0)), state("c", (9, 9))],
            false,
        );
        let mut partial = partial;
        partial.upstreams[2].disabled = true;
        assert_eq!(
            test_all_summary(&partial, &run.baseline).0,
            "测试完成：1 个可用，1 个未测（原因见日志）"
        );
    }

    #[test]
    fn finished_waits_for_the_engine_once_the_run_was_seen() {
        let (mut run, after) = run_and_result();

        // 引擎还在测（整体标记或任一上游）：没结束
        assert!(!test_all_finished(
            &snap(after.upstreams.clone(), true),
            &run
        ));
        let mut one_testing = after.clone();
        one_testing.upstreams[1].testing = true;
        assert!(!test_all_finished(&one_testing, &run));

        // 引擎已收尾：结束，哪怕计数还没来得及变
        assert!(test_all_finished(&after, &run));

        // 没看到过进行中：要等到有这一轮的新结果
        run.seen_running = false;
        let no_result = snap(vec![state("a", (5, 0)), state("b", (5, 0))], false);
        assert!(!test_all_finished(&no_result, &run), "刚点击，结果还没来");
        std::thread::sleep(std::time::Duration::from_millis(320));
        assert!(
            !test_all_finished(&no_result, &run),
            "等了一会还是没有新结果"
        );
        assert!(test_all_finished(&after, &run));
    }

    #[test]
    fn timeout_covers_the_slowest_single_probe() {
        assert_eq!(test_all_timeout_secs(5), 22);
        assert_eq!(test_all_timeout_secs(0), 14);
        assert_eq!(test_all_timeout_secs(30), 72);
    }

    #[test]
    fn draft_edits_do_not_touch_original_until_confirm() {
        let original = sample();
        let mut edit = RowEdit::begin(0, &original);
        edit.draft_mut().name = "b".into();
        assert_eq!(original.name, "a");
        let (idx, draft) = edit.confirm();
        assert_eq!(idx, 0);
        assert_eq!(draft.name, "b");
        assert_eq!(draft.addr, "host:1");
    }

    #[test]
    fn accent_follows_status_with_testing_highest_priority() {
        assert_eq!(row_accent(Some(HealthStatus::Up), false), Tone::Success);
        assert_eq!(row_accent(Some(HealthStatus::Down), false), Tone::Danger);
        assert_eq!(
            row_accent(Some(HealthStatus::Unknown), false),
            Tone::Neutral
        );
        assert_eq!(row_accent(None, false), Tone::Neutral);
        assert_eq!(row_accent(Some(HealthStatus::Up), true), Tone::Warning);
        assert_eq!(row_accent(Some(HealthStatus::Down), true), Tone::Warning);
    }

    #[test]
    fn normalize_creds_turns_empty_into_none_and_keeps_values() {
        let mut none: Option<String> = None;
        normalize_creds(&mut none);
        assert_eq!(none, None);

        let mut empty = Some(String::new());
        normalize_creds(&mut empty);
        assert_eq!(empty, None);

        let mut value = Some("user".into());
        normalize_creds(&mut value);
        assert_eq!(value.as_deref(), Some("user"));
    }
}
