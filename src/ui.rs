//! GUI 层：eframe 应用、布局编排与用户交互。
//!
//! [`App`] 只负责状态与编排；具体卡片的绘制见 [`cards`]，
//! 主题配色见 [`theme`]，基础控件见 [`widgets`]。

mod cards;
mod cf_pool;
mod dialogs;
mod logs;
mod nav;
mod rules;
mod settings;
mod stats;
#[cfg(test)]
mod style_guard_tests;
mod theme;
mod update_flow;
pub(crate) mod widgets;
pub(crate) mod window_state;

use eframe::egui;

use crate::config;
use crate::engine::{EngineHandle, Phase};
use crate::platform::tray::{TrayHandle, TrayMsg};

pub use theme::{apply_theme, install_fonts};

use cards::RowAction;
use theme::palette;
use update_flow::UpdateUi;

/// 页面枚举：由侧边导航栏驱动，取代原先三个独立的页面开关布尔量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Main,
    Rules,
    /// CF 优选池管理页：池启停、默认策略、刷新状态与候选明细。
    CfPool,
    Stats,
    Logs,
    Settings,
}

/// 关闭窗口时的确认状态：首次托盘提示 / 未保存修改。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ClosePrompt {
    #[default]
    None,
    FirstHint,
    Dirty {
        quit: bool,
    },
}

enum SaveFailure {
    NeedsConfirm,
    Message(String),
}

/// 需要二次确认的破坏性操作：删除/清空类操作先弹确认框，再真正执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmAction {
    /// 删除指定索引的上游。
    DeleteUpstream(usize),
    /// 删除指定索引的转发规则。
    DeleteRule(usize),
    /// 清空内存日志。
    ClearLogs,
    /// 清零会话统计。
    ResetStats,
}

/// 保存并应用后的等待状态：等引擎真正 Running 或 BindFailed 再给最终结果。
pub(crate) struct ApplyWait {
    /// 原配置备份提示（如有），随最终结果一起展示。
    pub(crate) backup_note: String,
    /// 开始重启的时刻，用于超时兜底。
    pub(crate) started: std::time::Instant,
}

/// 关闭决策纯函数：托盘可用性 × 未保存修改 × 是否已提示 × 退出/隐藏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    Exit,
    Hide,
    PromptFirstHint,
    PromptDirty { quit: bool },
}

fn close_action(tray: bool, dirty: bool, hint_shown: bool, quit: bool) -> CloseAction {
    if !tray {
        return if dirty {
            CloseAction::PromptDirty { quit: true }
        } else {
            CloseAction::Exit
        };
    }
    if dirty {
        return CloseAction::PromptDirty { quit };
    }
    if quit {
        return CloseAction::Exit;
    }
    if !hint_shown {
        return CloseAction::PromptFirstHint;
    }
    CloseAction::Hide
}

/// 即时保存的配置快照：从已落盘基线克隆，只应用目标字段。
fn incidental_snapshot(
    persisted: &config::Config,
    update: &impl Fn(&mut config::Config),
) -> config::Config {
    let mut snapshot = persisted.clone();
    update(&mut snapshot);
    snapshot
}

impl Page {
    /// 侧栏导航项：(页面, 悬停提示)，顺序即侧栏自上而下的顺序。
    pub(crate) const NAV: [(Page, &'static str); 6] = [
        (Page::Main, "主页"),
        (Page::Rules, "转发规则"),
        (Page::CfPool, "CF 优选"),
        (Page::Stats, "统计"),
        (Page::Logs, "日志"),
        (Page::Settings, "设置"),
    ];

    /// 是否渲染「保存并应用」页脚：仅含编辑语义的页面需要。
    pub(crate) fn shows_footer(self) -> bool {
        matches!(
            self,
            Page::Main | Page::Rules | Page::CfPool | Page::Settings
        )
    }
}

pub struct App {
    pub(crate) engine: EngineHandle,
    /// 当前编辑中的配置（可能含未保存修改）。
    pub(crate) cfg: config::Config,
    /// 最近一次成功落盘的配置：主题/系统代理等即时保存只改这一份的指定字段。
    pub(crate) persisted_cfg: config::Config,
    pub(crate) cfg_path: std::path::PathBuf,
    pub(crate) parse_error: Option<config::LoadError>,
    /// 解析失败时是否已经确认覆盖；保存成功后清空。
    pub(crate) confirm_overwrite: bool,
    /// 本次启动已生成的配置备份路径（避免重复备份）。
    pub(crate) parse_backup: Option<std::path::PathBuf>,
    pub(crate) dark: bool,
    pub(crate) show_add: bool,
    /// 当前页面：由侧边导航栏切换
    pub(crate) page: Page,
    pub(crate) new_name: String,
    pub(crate) new_addr: String,
    pub(crate) new_user: String,
    pub(crate) new_pass: String,
    pub(crate) new_kind: config::UpstreamKind,
    pub(crate) new_top: bool,
    pub(crate) pending_action: Option<RowAction>,
    /// 待确认的破坏性操作（删除/清空/清零）。
    pub(crate) confirm_action: Option<ConfirmAction>,
    /// 保存并应用后等待引擎启动结果（None 表示无进行中的应用）。
    pub(crate) apply_wait: Option<ApplyWait>,
    /// 上游行编辑状态：一次只展开一行（None=全部处于展示态）
    pub(crate) row_edit: Option<cards::RowEdit>,
    /// 规则行编辑状态：一次只展开一行；排序/删除时关闭
    pub(crate) rule_edit: Option<rules::RuleEdit>,
    /// 新增规则草稿（常驻，打开添加卡时使用）
    pub(crate) new_rule: rules::RuleEdit,
    pub(crate) show_add_rule: bool,
    pub(crate) autostart: bool,
    /// 独立日志页：筛选条件（关键字 + 级别点亮），跨开合保留
    pub(crate) log_search: String,
    pub(crate) log_levels: logs::LevelFilter,
    /// 日志页是否跟随最新一条；关闭后可自由上翻。
    pub(crate) log_follow: bool,
    /// 统计页：全局每秒总速率样本（↑+↓ 字节/秒），容量 900 ≈ 最近 15 分钟
    pub(crate) rate_history: std::collections::VecDeque<stats::samples::Sample>,
    /// 采样节流：上次入样时刻
    pub(crate) last_sample: Option<std::time::Instant>,
    /// 采样回落检测基准：上次入样时的累计计数（回落即引擎重启/清零）
    pub(crate) last_totals: (u64, u64),
    pub(crate) dirty: bool,
    pub(crate) msg: Option<(String, egui::Color32)>,
    /// 消息过期时刻：超过后自动消失
    pub(crate) msg_until: Option<std::time::Instant>,
    /// 启动期配置修正告警（完整列表，供详情窗口展示）
    pub(crate) load_warnings: Vec<String>,
    /// 是否展示配置修正详情窗口
    pub(crate) show_warnings: bool,
    /// 关闭确认：首次托盘提示或未保存修改
    pub(crate) close_prompt: ClosePrompt,
    /// 首次提示窗口里的「不再提示」复选框，确认后才写配置
    pub(crate) close_hint_dont_show: bool,
    pub(crate) tray: Option<TrayHandle>,
    pub(crate) exiting: bool,
    /// 系统代理接管意图（持久化到 config，跨重启保持）
    pub(crate) sysproxy_on: bool,
    /// TUN 权限：当前进程是否已具备 cap_net_admin；可执行文件是否带 filecap
    pub(crate) tun_cap: bool,
    pub(crate) tun_cap_disk: bool,
    /// 系统代理同步节流：上次同步时间与强制同步标记
    pub(crate) sysproxy_last: Option<std::time::Instant>,
    pub(crate) sysproxy_resync: bool,
    /// 自动更新：后台事件通道、共享下载进度与 UI 状态机
    pub(crate) update_tx: std::sync::mpsc::Sender<crate::update::Msg>,
    pub(crate) update_rx: std::sync::mpsc::Receiver<crate::update::Msg>,
    pub(crate) update_progress: std::sync::Arc<crate::update::Progress>,
    pub(crate) update_ui: UpdateUi,
    pub(crate) update_pending: Option<crate::update::Release>,
    pub(crate) update_manual: bool,
    /// 窗口尺寸状态：变化防抖 1s 后落盘到 window.json
    pub(crate) win_state: window_state::WindowState,
    pub(crate) win_dirty_at: Option<std::time::Instant>,
    /// CF 池已完成任务的序号基线：跨页提示刷新结果
    pub(crate) pool_job_seen: u64,
}

impl App {
    pub fn new(loaded: config::LoadedConfig) -> Self {
        let dark = loaded.config.general.theme != "light";
        let sysproxy_on = loaded.config.general.sysproxy;
        let tun_cap = crate::platform::tun_embed::has_cap_net_admin();
        let tun_cap_disk = crate::platform::tun_auth::binary_has_tun_cap();
        let warnings = loaded.warnings.clone();
        let persisted_cfg = loaded.config.clone();
        let engine = EngineHandle::new(&loaded.config);
        let (update_tx, update_rx) = std::sync::mpsc::channel();
        let mut app = App {
            engine,
            cfg: loaded.config,
            persisted_cfg,
            cfg_path: loaded.path,
            parse_error: loaded.parse_error,
            confirm_overwrite: false,
            parse_backup: None,
            dark,
            show_add: false,
            page: Page::Main,
            new_name: String::new(),
            new_addr: String::new(),
            new_user: String::new(),
            new_pass: String::new(),
            new_kind: config::UpstreamKind::Auto,
            new_top: false,
            pending_action: None,
            confirm_action: None,
            apply_wait: None,
            row_edit: None,
            rule_edit: None,
            new_rule: rules::RuleEdit::blank(),
            show_add_rule: false,
            autostart: crate::platform::autostart::is_enabled(),
            log_search: String::new(),
            log_levels: logs::LevelFilter::default(),
            log_follow: true,
            rate_history: std::collections::VecDeque::new(),
            last_sample: None,
            last_totals: (0, 0),
            dirty: false,
            msg: None,
            msg_until: None,
            load_warnings: warnings.clone(),
            show_warnings: !warnings.is_empty(),
            close_prompt: ClosePrompt::None,
            close_hint_dont_show: false,
            tray: None,
            exiting: false,
            sysproxy_on,
            tun_cap,
            tun_cap_disk,
            sysproxy_last: None,
            sysproxy_resync: false,
            update_tx,
            update_rx,
            update_progress: std::sync::Arc::new(crate::update::Progress::default()),
            update_ui: UpdateUi::Idle,
            update_pending: None,
            update_manual: false,
            win_state: window_state::load(),
            win_dirty_at: None,
            pool_job_seen: 0,
        };
        // 上次异常退出可能留下指向自己的系统代理：先恢复，再由同步逻辑按意图重开
        crate::platform::sysproxy::restore_pending(&app.cfg.general.listen);
        app.engine.start(app.cfg.clone());
        // 改名前残留的注册表旧值清理；exe 被移动/重命名后修正残留的旧路径
        crate::platform::autostart::remove_legacy();
        if crate::platform::autostart::is_enabled() && crate::platform::autostart::stale() {
            let _ = crate::platform::autostart::set_enabled(true);
        }
        // 上一代替换残留（.old/.new）清理；版本变化则提示「已更新」
        crate::update::cleanup_stale();
        if !warnings.is_empty() {
            app.notify((
                format!("配置已自动修正 {} 项，详情见弹窗", warnings.len()),
                palette(dark).tone(theme::Tone::Warning).fg,
            ));
        }
        if let Some(prev) = crate::update::take_version_change() {
            app.notify((
                format!("已更新到 v{}（原 v{prev}）", crate::update::CURRENT_VERSION),
                palette(dark).tone(theme::Tone::Success).fg,
            ));
        }
        // 自动更新会替换可执行文件并清掉 filecap：启用 TUN 但缺权限时提醒重新授权
        if app.cfg.tun.enabled && !app.tun_cap {
            let text = if app.tun_cap_disk {
                "TUN 已启用：cap_net_admin 已写入可执行文件，重启 proxyone 后生效"
            } else {
                "TUN 已启用但缺少 cap_net_admin：请在「设置 → TUN 权限」授权，或重启后重新授权"
            };
            app.notify((
                text.to_string(),
                palette(dark).tone(theme::Tone::Warning).fg,
            ));
        }
        // 每 24h 至多一次的启动静默检查
        if app.cfg.update.auto_check && crate::update::should_auto_check() {
            app.check_updates(false);
        }
        app
    }

    pub fn set_tray(&mut self, tray: TrayHandle) {
        self.tray = Some(tray);
    }

    /// 状态卡提示：6 秒后自动消失，不会长期驻留误导。
    pub(crate) fn notify(&mut self, msg: (String, egui::Color32)) {
        self.msg = Some(msg);
        self.msg_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(6));
    }

    /// 上游是否与已保存配置不同：按名称匹配，新增或字段变化都算待保存。
    pub(crate) fn upstream_pending(&self, i: usize) -> bool {
        let Some(u) = self.cfg.upstreams.get(i) else {
            return false;
        };
        match self
            .persisted_cfg
            .upstreams
            .iter()
            .find(|p| p.name == u.name)
        {
            Some(p) => p != u,
            None => true,
        }
    }

    /// 规则是否与已保存配置不同：按位置比较，新增/编辑/重排都算待保存。
    pub(crate) fn rule_pending(&self, i: usize) -> bool {
        self.cfg.routes.get(i) != self.persisted_cfg.routes.get(i)
    }

    /// CF 池配置是否与已保存配置不同。
    pub(crate) fn cf_pool_pending(&self) -> bool {
        self.cfg.cf_pool != self.persisted_cfg.cf_pool
    }

    /// 保存配置；引擎运行中则重启以应用新配置。返回是否成功落盘。
    pub(crate) fn save_and_apply(&mut self) -> bool {
        if !self.dirty && self.parse_error.is_none() {
            return true;
        }
        // 前置防线：监听地址无效直接中止（引擎 bind 失败另有 ApplyWait 报错兜底）
        if let Err(msg) = crate::util::validate_listen(&self.cfg.general.listen) {
            self.notify((
                format!("保存中止：{msg}，请在设置页修正监听地址"),
                palette(self.dark).tone(theme::Tone::Danger).fg,
            ));
            return false;
        }
        match self.save_config_inner() {
            Ok(backup) => {
                let backup_note = backup
                    .map(|path| format!("（原文件备份到 {}）", path.display()))
                    .unwrap_or_default();
                if self.engine.is_running() {
                    self.engine.stop();
                    let cfg = self.cfg.clone();
                    self.engine.start(cfg);
                    self.apply_wait = Some(ApplyWait {
                        backup_note: backup_note.clone(),
                        started: std::time::Instant::now(),
                    });
                    self.notify((
                        format!("已保存，正在重启引擎{backup_note}"),
                        palette(self.dark).tone(theme::Tone::Accent).fg,
                    ));
                } else {
                    self.notify((
                        format!("已保存 config.toml{backup_note}"),
                        palette(self.dark).tone(theme::Tone::Success).fg,
                    ));
                }
                true
            }
            Err(SaveFailure::NeedsConfirm) => false,
            Err(SaveFailure::Message(e)) => {
                self.notify((
                    format!("保存失败: {e}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
        }
    }

    /// 只写配置、不重启引擎；用于关闭/退出前的「保存」。
    /// 返回 true 表示已成功落盘；需要覆盖确认或失败时返回 false。
    pub(crate) fn save_config(&mut self) -> bool {
        match self.save_config_inner() {
            Ok(backup) => {
                let mut msg = "已保存 config.toml".to_string();
                if let Some(path) = backup {
                    msg.push_str(&format!("（原文件备份到 {}）", path.display()));
                }
                self.notify((msg, palette(self.dark).tone(theme::Tone::Success).fg));
                true
            }
            Err(SaveFailure::NeedsConfirm) => false,
            Err(SaveFailure::Message(e)) => {
                self.notify((
                    format!("保存失败: {e}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
        }
    }

    fn save_config_inner(&mut self) -> Result<Option<std::path::PathBuf>, SaveFailure> {
        if self.parse_error.is_some() && !self.confirm_overwrite {
            self.confirm_overwrite = true;
            return Err(SaveFailure::NeedsConfirm);
        }
        let mut backup = None;
        if self
            .parse_error
            .as_ref()
            .is_some_and(|e| e.kind == config::LoadErrorKind::Parse)
            && self.parse_backup.is_none()
            && self.cfg_path.exists()
        {
            match config::backup_file(&self.cfg_path) {
                Ok(path) => {
                    self.parse_backup = Some(path.clone());
                    backup = Some(path);
                }
                Err(e) => return Err(SaveFailure::Message(format!("备份原配置失败: {e:#}"))),
            }
        }
        config::save(&self.cfg_path, &self.cfg)
            .map_err(|e| SaveFailure::Message(format!("{e:#}")))?;
        self.persisted_cfg = self.cfg.clone();
        self.dirty = false;
        self.parse_error = None;
        self.confirm_overwrite = false;
        self.parse_backup = None;
        Ok(backup)
    }

    /// 即时保存单个配置字段：从已落盘基线克隆，避免把规则/上游草稿一起写盘。
    /// 配置尚未修复时拒绝写盘，必须先经「保存并应用」完成覆盖确认与备份。
    pub(crate) fn persist_incidental(&mut self, update: impl Fn(&mut config::Config)) -> bool {
        if self.parse_error.is_some() {
            self.dirty = true;
            self.notify((
                "配置尚未修复，请先使用「保存并应用」完成覆盖".into(),
                palette(self.dark).tone(theme::Tone::Warning).fg,
            ));
            return false;
        }
        let snapshot = incidental_snapshot(&self.persisted_cfg, &update);
        match config::save(&self.cfg_path, &snapshot) {
            Ok(()) => {
                update(&mut self.cfg);
                self.persisted_cfg = snapshot;
                true
            }
            Err(e) => {
                self.dirty = true;
                self.notify((
                    format!("保存设置失败: {e:#}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
        }
    }

    pub(crate) fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.dark = !self.dark;
        let theme_name = if self.dark { "dark" } else { "light" };
        self.cfg.general.theme = theme_name.into();
        apply_theme(ctx, self.dark);
        self.persist_incidental(|c| c.general.theme = theme_name.into());
    }

    pub(crate) fn set_autostart(&mut self, enable: bool) {
        match crate::platform::autostart::set_enabled(enable) {
            Ok(()) => {
                self.autostart = enable;
                self.notify((
                    if enable {
                        "已开启开机启动".into()
                    } else {
                        "已关闭开机启动".into()
                    },
                    palette(self.dark).tone(theme::Tone::Success).fg,
                ));
            }
            Err(e) => {
                self.autostart = crate::platform::autostart::is_enabled();
                self.notify((
                    format!("开机启动设置失败: {e:#}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
            }
        }
    }

    fn apply_pending_row_action(&mut self) {
        match self.pending_action.take() {
            Some(RowAction::Del(i)) => {
                if i < self.cfg.upstreams.len() {
                    self.confirm_action = Some(ConfirmAction::DeleteUpstream(i));
                }
            }
            Some(RowAction::Up(i)) if i > 0 => {
                self.cfg.upstreams.swap(i, i - 1);
                renumber_priorities(&mut self.cfg.upstreams);
                self.dirty = true;
            }
            Some(RowAction::Down(i)) if i + 1 < self.cfg.upstreams.len() => {
                self.cfg.upstreams.swap(i, i + 1);
                renumber_priorities(&mut self.cfg.upstreams);
                self.dirty = true;
            }
            _ => {}
        }
    }

    /// 显示主窗口（托盘唤起或关闭确认需要用户操作时）。
    pub(crate) fn show_window(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    pub(crate) fn hide_window(&mut self, ctx: &egui::Context) {
        self.close_prompt = ClosePrompt::None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    /// 统一退出：恢复系统代理、停止引擎、关闭窗口。
    pub(crate) fn exit_app(&mut self, ctx: &egui::Context) {
        self.exiting = true;
        self.close_prompt = ClosePrompt::None;
        window_state::save(&self.win_state);
        if let Err(e) = crate::platform::sysproxy::disable(&self.cfg.general.listen) {
            eprintln!("退出恢复系统代理失败: {e:#}");
        }
        self.engine.stop();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// 窗口尺寸跟踪：变化时记录草稿并刷新时间戳；稳定 1s 后落盘。
    /// 最大化时只记标志（保留常规尺寸，还原窗口后尺寸仍正确）。
    fn track_window(&mut self, ctx: &egui::Context) {
        let (rect, maximized) = ctx.input(|i| {
            let v = i.viewport();
            (v.inner_rect, v.maximized.unwrap_or(false))
        });
        let Some(rect) = rect else {
            return;
        };
        let w = rect.width().round();
        let h = rect.height().round();
        if w < 100.0 || h < 100.0 {
            return;
        }
        let changed = if maximized {
            !self.win_state.maximized
        } else {
            self.win_state.maximized
                || (self.win_state.w - w).abs() > 0.5
                || (self.win_state.h - h).abs() > 0.5
        };
        if changed {
            if !maximized {
                self.win_state.w = w;
                self.win_state.h = h;
            }
            self.win_state.maximized = maximized;
            self.win_dirty_at = Some(std::time::Instant::now());
            return;
        }
        if let Some(t) = self.win_dirty_at
            && t.elapsed().as_millis() >= 1000
        {
            window_state::save(&self.win_state);
            self.win_dirty_at = None;
        }
    }

    /// 关闭/退出请求：无托盘直接退出；有未保存修改先确认；首次关闭提示托盘驻留。
    pub(crate) fn request_close(&mut self, ctx: &egui::Context, quit: bool) {
        match close_action(
            self.tray.is_some(),
            self.dirty,
            self.cfg.general.close_hint_shown,
            quit,
        ) {
            CloseAction::Exit => self.exit_app(ctx),
            CloseAction::Hide => self.hide_window(ctx),
            CloseAction::PromptFirstHint => {
                self.close_hint_dont_show = false;
                self.close_prompt = ClosePrompt::FirstHint;
                self.show_window(ctx);
            }
            CloseAction::PromptDirty { quit } => {
                self.close_prompt = ClosePrompt::Dirty { quit };
                self.show_window(ctx);
            }
        }
    }
}

pub(crate) fn renumber_priorities(rows: &mut [config::UpstreamConfig]) {
    for (idx, r) in rows.iter_mut().enumerate() {
        r.priority = (idx + 1) as i32;
    }
}

impl eframe::App for App {
    /// 窗口隐藏时依然被调用的回调：处理托盘消息与关闭拦截。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut msgs = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(m) = tray.try_recv() {
                msgs.push(m);
            }
        }
        for m in msgs {
            match m {
                TrayMsg::ShowWindow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayMsg::ToggleEngine => {
                    if self.engine.is_running() {
                        self.engine.stop();
                    } else {
                        let cfg = self.cfg.clone();
                        self.engine.start(cfg);
                    }
                }
                TrayMsg::ToggleSysProxy => {
                    let on = !self.sysproxy_on;
                    self.set_sysproxy(on);
                }
                TrayMsg::ToggleTun => {
                    let on = !self.cfg.tun.enabled;
                    self.set_tun(on);
                }
                TrayMsg::TestAll => {
                    if self.engine.is_running() {
                        self.engine.test_all();
                        self.notify((
                            "已从托盘触发全部上游测试".into(),
                            palette(self.dark).tone(theme::Tone::Success).fg,
                        ));
                    } else {
                        self.notify((
                            "引擎未运行，无法测试上游".into(),
                            palette(self.dark).tone(theme::Tone::Warning).fg,
                        ));
                    }
                }
                TrayMsg::OpenConfig => {
                    if let Err(e) = crate::platform::desktop::edit_text_file(&self.cfg_path) {
                        self.notify((
                            format!("打开配置文件失败: {e}"),
                            palette(self.dark).tone(theme::Tone::Danger).fg,
                        ));
                    }
                }
                TrayMsg::Quit => {
                    self.request_close(ctx, true);
                }
            }
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S)) {
            self.save_and_apply();
        }
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested && !self.exiting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.request_close(ctx, false);
        }
        // 过期提示自动清除，避免一条消息永远挂在状态卡上
        if let Some(until) = self.msg_until
            && std::time::Instant::now() > until
        {
            self.msg = None;
            self.msg_until = None;
        }
        // 窗口尺寸跟踪：变化防抖 1s 后落盘（logic 在窗口隐藏时也会被调用）
        self.track_window(ctx);
        // 托盘信息放在 logic() 刷新：窗口隐藏到托盘时依然每秒同步
        if let Some(tray) = &mut self.tray {
            let snap = self.engine.snapshot();
            tray.sync_snapshot(&snap);
            tray.set_sysproxy_checked(self.sysproxy_on);
            tray.set_tun_checked(self.cfg.tun.enabled);
        }
        // 系统代理声明式同步（1s 节流）：意图与实际注册表状态对齐
        let now = std::time::Instant::now();
        let due = self
            .sysproxy_last
            .is_none_or(|t| now.duration_since(t).as_millis() >= 1000);
        if self.sysproxy_resync || due {
            self.sysproxy_resync = false;
            self.sysproxy_last = Some(now);
            self.sync_sysproxy();
        }
        // 更新事件：Checked 只在手动检查时提示失败/无更新，自动检查保持静默
        self.drain_update_events();
        // 保存并应用后等待引擎给出最终结果：Running 成功 / BindFailed 失败 / 超时兜底
        if self.apply_wait.is_some() {
            let snap_now = self.engine.snapshot();
            let backup_note = self
                .apply_wait
                .as_ref()
                .map(|w| w.backup_note.clone())
                .unwrap_or_default();
            let timed_out = self
                .apply_wait
                .as_ref()
                .is_some_and(|w| w.started.elapsed().as_secs() >= 2);
            let outcome: Option<(String, theme::Tone)> = match snap_now.phase {
                Phase::Running => Some((
                    format!("已应用，引擎已重启{backup_note}"),
                    theme::Tone::Success,
                )),
                Phase::BindFailed => Some((
                    format!(
                        "配置已保存，但引擎启动失败：{}{backup_note}",
                        snap_now.error.as_deref().unwrap_or("未知错误")
                    ),
                    theme::Tone::Danger,
                )),
                Phase::Stopped if timed_out => Some((
                    format!("配置已保存，但引擎未能启动{backup_note}"),
                    theme::Tone::Danger,
                )),
                _ => None,
            };
            if let Some((msg, tone)) = outcome {
                self.apply_wait = None;
                self.notify((msg, palette(self.dark).tone(tone).fg));
            }
        }
        // 检查/下载/上游测试/池刷新进行中提高重绘频率，让进度条与转圈动画流动
        let busy_snap = self.engine.snapshot();
        // CF 池任务完成提示：走全局状态卡，停留其他页面也能看到
        // （引擎重启后序号回落，自动重置基线）
        if busy_snap.pool.job_seq < self.pool_job_seen {
            self.pool_job_seen = 0;
        }
        if busy_snap.pool.job_seq > self.pool_job_seen {
            self.pool_job_seen = busy_snap.pool.job_seq;
            // 只有摘要与当前序号配对时才提示：健康检查等静默任务不弹旧结果
            if busy_snap.pool.last_done_seq == busy_snap.pool.job_seq
                && let Some(msg) = busy_snap.pool.last_done.clone()
            {
                let tone = if busy_snap.pool.last_error().is_some() {
                    theme::Tone::Warning
                } else {
                    theme::Tone::Success
                };
                self.notify((msg, palette(self.dark).tone(tone).fg));
            }
        }
        let spinning = self.apply_wait.is_some()
            || busy_snap.pool.busy
            || busy_snap.upstreams.iter().any(|u| u.testing)
            || self.update_ui == UpdateUi::Checking
            || self.update_ui == UpdateUi::Downloading;
        if spinning {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        } else {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snap = self.engine.snapshot();
        // 每帧采样与页面开关无关：保证统计页热力图始终是真正的「最近 15 分钟」
        self.sample_rates(&snap);

        nav::side_panel(self, ui);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette(self.dark).bg)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ui, |ui| {
                let avail = ui.available_width();
                let avail_h = ui.available_height();
                let spacing = ui.spacing().item_spacing.x;
                let width = (avail - spacing).min(theme::CONTENT_MAX);
                let side = ((avail - width - spacing) * 0.5).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(side);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, avail_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(width);
                            match self.page {
                                Page::Main => self.main_view(ui, &snap),
                                Page::Rules => self.rules_view(ui, &snap),
                                Page::CfPool => self.cf_pool_view(ui, &snap),
                                Page::Stats => self.stats_view(ui, &snap),
                                Page::Logs => self.logs_view(ui, &snap),
                                Page::Settings => self.settings_view(ui),
                            }
                            if self.page.shows_footer() {
                                ui.add_space(theme::SPACE_SM);
                                self.footer(ui);
                            }
                        },
                    );
                });
            });

        self.global_toast(&ctx);
        self.warnings_window(&ctx);
        self.overwrite_window(&ctx);
        self.close_window(&ctx);
        self.confirm_window(&ctx);

        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
}

impl App {
    /// 页脚预算高度：按钮 26 + footer 自带底部留白 8 + 富余 2。
    /// main_view 与 settings_view 共用，保证按钮与窗口下边缘保持呼吸空间。
    pub(crate) const FOOTER_H: f32 = theme::FOOTER_H;

    /// 系统代理开关：仅引擎运行时可开启；意图持久化到 config。
    /// 与 TUN 模式互斥：开启系统代理前会先关闭 TUN 模式。返回是否成功。
    fn set_sysproxy(&mut self, on: bool) -> bool {
        if on && !self.engine.is_running() {
            self.notify((
                "引擎未运行，无法接管系统代理".into(),
                palette(self.dark).tone(theme::Tone::Warning).fg,
            ));
            return false;
        }
        if on && self.cfg.tun.enabled && !self.set_tun(false) {
            return false;
        }
        let listen = self.cfg.general.listen.clone();
        let result = if on {
            crate::platform::sysproxy::enable(&listen)
        } else {
            crate::platform::sysproxy::disable(&listen)
        };
        match result {
            Ok(()) => {
                self.sysproxy_on = on;
                self.cfg.general.sysproxy = on;
                let saved = self.persist_incidental(|c| c.general.sysproxy = on);
                self.sysproxy_resync = true;
                if saved {
                    self.notify((
                        if on {
                            "系统代理已指向本网关".into()
                        } else {
                            "系统代理已恢复原状".into()
                        },
                        palette(self.dark).tone(theme::Tone::Success).fg,
                    ));
                }
                true
            }
            Err(e) => {
                self.notify((
                    format!("系统代理设置失败: {e:#}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
        }
    }

    /// TUN 模式开关：需要当前进程具备 `cap_net_admin`；与系统代理互斥。
    /// 持久化 `tun.enabled` 并在引擎运行时重启以应用；返回是否成功。
    pub(crate) fn set_tun(&mut self, on: bool) -> bool {
        if self.cfg.tun.enabled == on {
            return true;
        }
        if on {
            if !crate::platform::tun_auth::supported() {
                self.notify((
                    "TUN 模式仅支持 Linux".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
                return false;
            }
            if !self.tun_cap {
                // 重新探测一次（可执行文件可能在应用外刚被 setcap）
                self.tun_cap = crate::platform::tun_embed::has_cap_net_admin();
                self.tun_cap_disk = crate::platform::tun_auth::binary_has_tun_cap();
                if !self.tun_cap {
                    let msg = if self.tun_cap_disk {
                        "已授予 cap_net_admin，请先重启 proxyone 再开启 TUN 模式"
                    } else {
                        "缺少 cap_net_admin：请先在本页授权 TUN 权限并重启 proxyone"
                    };
                    self.notify((msg.into(), palette(self.dark).tone(theme::Tone::Warning).fg));
                    return false;
                }
            }
            if self.sysproxy_on && !self.set_sysproxy(false) {
                return false;
            }
        }
        if !self.persist_incidental(|c| c.tun.enabled = on) {
            return false;
        }
        if self.engine.is_running() {
            self.engine.stop();
            let cfg = self.persisted_cfg.clone();
            self.engine.start(cfg);
            self.apply_wait = Some(ApplyWait {
                backup_note: String::new(),
                started: std::time::Instant::now(),
            });
            self.notify((
                if on {
                    "正在启用 TUN 模式，引擎重启中…"
                } else {
                    "正在关闭 TUN 模式，引擎重启中…"
                }
                .into(),
                palette(self.dark).tone(theme::Tone::Accent).fg,
            ));
        } else {
            self.notify((
                if on {
                    "TUN 模式已开启（引擎未运行，下次启动生效）"
                } else {
                    "TUN 模式已关闭"
                }
                .into(),
                palette(self.dark).tone(theme::Tone::Success).fg,
            ));
        }
        true
    }

    /// 声明式同步：意图（sysproxy_on + 引擎运行）与注册表实际状态对齐。
    ///
    /// - 尚未接管（启动后首次 / 退出时自己还原过的原值环境）：按持久化意图
    ///   直接开启——注册表里的 8890 之类"别的代理"是我们自己恢复的，不是被抢；
    /// - 曾接管（快照存在）却被会话中的其他程序改走：才是真正的"被接管"，
    ///   此时放弃并关闭开关，避免与对方互相抢写。
    fn sync_sysproxy(&mut self) {
        let listen = self.cfg.general.listen.clone();
        let desired = self.sysproxy_on && self.engine.is_running();
        match (desired, crate::platform::sysproxy::is_active(&listen)) {
            (true, false) => {
                if crate::platform::sysproxy::has_snapshot() {
                    self.sysproxy_on = false;
                    self.cfg.general.sysproxy = false;
                    let saved = self.persist_incidental(|c| c.general.sysproxy = false);
                    if saved {
                        self.notify((
                            "系统代理已被其他程序接管，已自动关闭系统代理开关".into(),
                            palette(self.dark).tone(theme::Tone::Warning).fg,
                        ));
                    }
                } else if let Err(e) = crate::platform::sysproxy::enable(&listen) {
                    self.notify((
                        format!("开启系统代理失败: {e:#}"),
                        palette(self.dark).tone(theme::Tone::Danger).fg,
                    ));
                }
            }
            (false, true) => {
                if let Err(e) = crate::platform::sysproxy::disable(&listen) {
                    self.notify((
                        format!("恢复系统代理失败: {e:#}"),
                        palette(self.dark).tone(theme::Tone::Danger).fg,
                    ));
                }
            }
            _ => {}
        }
    }

    /// 主界面：状态卡 + 上游列表 + 日志。
    fn main_view(&mut self, ui: &mut egui::Ui, snap: &crate::engine::Snapshot) {
        self.status_card(ui, snap);
        self.error_banner(ui);
        ui.add_space(theme::SPACE_MD);
        self.section_row(ui, snap);
        ui.add_space(theme::SPACE_XS);

        // 上游列表占满剩余高度：预算仅预留页脚（App::FOOTER_H）与其上 6px 间距
        let cards_h = (ui.available_height() - Self::FOOTER_H - theme::SPACE_SM).max(80.0);
        egui::ScrollArea::vertical()
            .id_salt("cards")
            .auto_shrink(false)
            .max_height(cards_h)
            .show(ui, |ui| {
                if self.cfg.upstreams.is_empty() && !self.show_add {
                    widgets::empty_state(
                        ui,
                        self.dark,
                        "暂无上游",
                        Some("未配置上游时，未命中规则的流量将直连；添加上游后可自动故障切换。"),
                        |ui| {
                            if widgets::styled_button_sm(
                                ui,
                                "添加上游",
                                widgets::ButtonVariant::Primary,
                                self.dark,
                            )
                            .clicked()
                            {
                                self.show_add = true;
                            }
                        },
                    );
                    ui.add_space(theme::SPACE_SM);
                }
                for i in 0..self.cfg.upstreams.len() {
                    self.upstream_card(ui, snap, i);
                    ui.add_space(theme::SPACE_SM);
                }
                if self.show_add {
                    self.add_card(ui);
                    ui.add_space(theme::SPACE_SM);
                }
            });
        self.apply_pending_row_action();
    }
}

#[cfg(test)]
mod tests {
    use super::{CloseAction, Page, close_action, incidental_snapshot};
    use crate::config::{Config, RouteAction, RouteRule};

    #[test]
    fn footer_shows_only_on_editing_pages() {
        assert!(Page::Main.shows_footer());
        assert!(Page::Rules.shows_footer());
        assert!(Page::CfPool.shows_footer());
        assert!(Page::Settings.shows_footer());
        assert!(!Page::Stats.shows_footer());
        assert!(!Page::Logs.shows_footer());
    }

    #[test]
    fn nav_lists_six_pages_in_order() {
        assert_eq!(
            Page::NAV.map(|(p, _)| p),
            [
                Page::Main,
                Page::Rules,
                Page::CfPool,
                Page::Stats,
                Page::Logs,
                Page::Settings
            ]
        );
        assert_eq!(Page::NAV[0].1, "主页");
        assert_eq!(Page::NAV[1].1, "转发规则");
        assert_eq!(Page::NAV[2].1, "CF 优选");
        assert_eq!(Page::NAV[5].1, "设置");
    }

    #[test]
    fn close_action_prefers_exit_without_tray() {
        assert_eq!(close_action(false, false, false, false), CloseAction::Exit);
        assert_eq!(
            close_action(false, true, false, false),
            CloseAction::PromptDirty { quit: true }
        );
    }

    #[test]
    fn close_action_prompts_once_and_respects_dirty() {
        assert_eq!(
            close_action(true, false, false, false),
            CloseAction::PromptFirstHint
        );
        assert_eq!(close_action(true, false, true, false), CloseAction::Hide);
        assert_eq!(close_action(true, false, true, true), CloseAction::Exit);
        assert_eq!(
            close_action(true, true, true, false),
            CloseAction::PromptDirty { quit: false }
        );
        assert_eq!(
            close_action(true, true, true, true),
            CloseAction::PromptDirty { quit: true }
        );
    }

    #[test]
    fn incidental_snapshot_does_not_include_dirty_drafts() {
        let persisted = Config::default();
        let mut dirty_cfg = persisted.clone();
        dirty_cfg.routes.push(RouteRule {
            host: "draft.example".into(),
            action: RouteAction::Direct,
            ..RouteRule::default()
        });
        let snapshot = incidental_snapshot(&persisted, &|c| c.general.theme = "light".into());
        assert_eq!(snapshot.general.theme, "light");
        assert!(snapshot.routes.is_empty(), "即时保存不得带上规则草稿");
        assert!(dirty_cfg.routes.len() == 1);
    }
}
