//! GUI 层：eframe 应用、布局编排与用户交互。
//!
//! [`App`] 只负责状态与编排；具体卡片的绘制见 [`cards`]，
//! 主题配色见 [`theme`]，基础控件见 [`widgets`]。

mod cards;
mod cf_pool;
mod dialogs;
mod icons;
mod logs;
mod nav;
mod rules;
mod settings;
mod split;
mod stats;
#[cfg(test)]
mod style_guard_tests;
mod theme;
mod tun;
mod update_flow;
pub(crate) mod widgets;
pub(crate) mod window_state;

use eframe::egui;

use crate::platform::tray::{TrayHandle, TrayMsg};
use proxyone_client::{
    Backend, BackendEvent, IncidentalChange, RuntimeSummary, SaveError, SaveOutcome,
};
use proxyone_core::config;
use proxyone_core::engine::{EngineHandle, Phase};
use proxyone_protocol::{
    DaemonNoticeKind, SplitStatusWire, StateResponse, ToastTone, UpdateUiWire,
};

pub use theme::{apply_theme, install_fonts};

use cards::RowAction;
use theme::palette;
use update_flow::UpdateUi;

/// 页面枚举：由侧边导航栏驱动，取代原先三个独立的页面开关布尔量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Main,
    Rules,
    /// 自动分流页：启用开关、更新间隔、数据源与数据状态。
    Split,
    /// TUN 模式页：开关、权限、会话超时与绕过 TUN 的地址。
    Tun,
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
    /// 开始重启的时刻，用于超时兜底。
    pub(crate) started: std::time::Instant,
}

fn update_ui_from_wire(w: UpdateUiWire) -> UpdateUi {
    match w {
        UpdateUiWire::Idle => UpdateUi::Idle,
        UpdateUiWire::Checking => UpdateUi::Checking,
        UpdateUiWire::Downloading => UpdateUi::Downloading,
        UpdateUiWire::Ready => UpdateUi::Ready,
    }
}

fn merge_val<T: PartialEq + Clone>(draft: &mut T, old: &T, new: &T, conflict: &mut bool) {
    if draft == old {
        if new != old {
            *draft = new.clone();
        }
    } else if new != old {
        *conflict = true;
    }
}

/// 三路合并：daemon/外部配置变化只覆盖本地未编辑字段，保留草稿并标记冲突。
fn merge_config(draft: &mut config::Config, old: &config::Config, new: &config::Config) -> bool {
    let mut conflict = false;
    merge_val(
        &mut draft.general.listen,
        &old.general.listen,
        &new.general.listen,
        &mut conflict,
    );
    merge_val(
        &mut draft.general.theme,
        &old.general.theme,
        &new.general.theme,
        &mut conflict,
    );
    merge_val(
        &mut draft.general.forward_log,
        &old.general.forward_log,
        &new.general.forward_log,
        &mut conflict,
    );
    merge_val(
        &mut draft.general.sysproxy,
        &old.general.sysproxy,
        &new.general.sysproxy,
        &mut conflict,
    );
    merge_val(
        &mut draft.general.close_hint_shown,
        &old.general.close_hint_shown,
        &new.general.close_hint_shown,
        &mut conflict,
    );
    merge_val(
        &mut draft.general.max_connections,
        &old.general.max_connections,
        &new.general.max_connections,
        &mut conflict,
    );
    merge_val(
        &mut draft.general.handshake_timeout_secs,
        &old.general.handshake_timeout_secs,
        &new.general.handshake_timeout_secs,
        &mut conflict,
    );
    merge_val(
        &mut draft.health.interval_secs,
        &old.health.interval_secs,
        &new.health.interval_secs,
        &mut conflict,
    );
    merge_val(
        &mut draft.health.timeout_secs,
        &old.health.timeout_secs,
        &new.health.timeout_secs,
        &mut conflict,
    );
    merge_val(
        &mut draft.health.test_url,
        &old.health.test_url,
        &new.health.test_url,
        &mut conflict,
    );
    merge_val(
        &mut draft.health.fail_threshold,
        &old.health.fail_threshold,
        &new.health.fail_threshold,
        &mut conflict,
    );
    merge_val(
        &mut draft.health.success_threshold,
        &old.health.success_threshold,
        &new.health.success_threshold,
        &mut conflict,
    );
    merge_val(
        &mut draft.update.auto_check,
        &old.update.auto_check,
        &new.update.auto_check,
        &mut conflict,
    );
    merge_val(
        &mut draft.upstreams,
        &old.upstreams,
        &new.upstreams,
        &mut conflict,
    );
    merge_val(&mut draft.routes, &old.routes, &new.routes, &mut conflict);
    merge_val(
        &mut draft.cf_pool,
        &old.cf_pool,
        &new.cf_pool,
        &mut conflict,
    );
    // TUN 页同时承载“立即生效的开关”和“随底部保存的草稿”。若整块比较，
    // 托盘改 enabled 会被绕过地址/超时的未保存草稿误判成冲突；因此逐字段合并。
    merge_val(
        &mut draft.tun.enabled,
        &old.tun.enabled,
        &new.tun.enabled,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.tun_name,
        &old.tun.tun_name,
        &new.tun.tun_name,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.mtu,
        &old.tun.mtu,
        &new.tun.mtu,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.fake_ip_pool,
        &old.tun.fake_ip_pool,
        &new.tun.fake_ip_pool,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.ipv6_enabled,
        &old.tun.ipv6_enabled,
        &new.tun.ipv6_enabled,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.udp_enabled,
        &old.tun.udp_enabled,
        &new.tun.udp_enabled,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.udp_timeout,
        &old.tun.udp_timeout,
        &new.tun.udp_timeout,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.icmp_forward,
        &old.tun.icmp_forward,
        &new.tun.icmp_forward,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.fwmark,
        &old.tun.fwmark,
        &new.tun.fwmark,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.route_table,
        &old.tun.route_table,
        &new.tun.route_table,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.bypass_cidrs,
        &old.tun.bypass_cidrs,
        &new.tun.bypass_cidrs,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.auto_bypass_direct,
        &old.tun.auto_bypass_direct,
        &new.tun.auto_bypass_direct,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.drain_secs,
        &old.tun.drain_secs,
        &new.tun.drain_secs,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.max_sessions,
        &old.tun.max_sessions,
        &new.tun.max_sessions,
        &mut conflict,
    );
    merge_val(
        &mut draft.tun.tcp_timeout_secs,
        &old.tun.tcp_timeout_secs,
        &new.tun.tcp_timeout_secs,
        &mut conflict,
    );
    merge_val(
        &mut draft.split_routing,
        &old.split_routing,
        &new.split_routing,
        &mut conflict,
    );
    conflict
}

/// 保存前规范化 TUN bypass 草稿。失败时保持原草稿，交给调用方展示在 TUN 页。
fn normalize_tun_bypass_for_save(cfg: &mut config::Config) -> Result<(), String> {
    let normalized = config::normalize_tun_bypass_cidrs(&cfg.tun.bypass_cidrs)?;
    cfg.tun.bypass_cidrs = normalized;
    Ok(())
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
#[cfg(test)]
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
    pub(crate) const NAV: [(Page, &'static str); 8] = [
        (Page::Main, "主页"),
        (Page::Rules, "转发规则"),
        (Page::Split, "自动分流"),
        (Page::Tun, "TUN 模式"),
        (Page::CfPool, "CF 优选"),
        (Page::Stats, "统计"),
        (Page::Logs, "日志"),
        (Page::Settings, "设置"),
    ];

    /// 是否渲染「保存并应用」页脚：仅含编辑语义的页面需要。
    pub(crate) fn shows_footer(self) -> bool {
        matches!(
            self,
            Page::Main | Page::Rules | Page::Split | Page::Tun | Page::CfPool | Page::Settings
        )
    }
}

pub struct App {
    pub(crate) engine: Backend,
    /// 当前编辑中的配置（可能含未保存修改）。
    pub(crate) cfg: config::Config,
    /// 最近一次成功落盘的配置：主题/系统代理等即时保存只改这一份的指定字段。
    pub(crate) persisted_cfg: config::Config,
    /// 配置数据库的位置（「打开配置所在目录」用）。
    pub(crate) cfg_path: std::path::PathBuf,
    /// 后台留着待展示的提示（配置迁移结果等），看过确认后才清除。
    pub(crate) notices: Vec<proxyone_protocol::NoticeWire>,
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
    /// 「测试全部」进行中：结果齐了（或超时）后给汇总提示。
    pub(crate) test_all: Option<cards::TestAll>,
    /// 上游行编辑状态：一次只展开一行（None=全部处于展示态）
    pub(crate) row_edit: Option<cards::RowEdit>,
    /// 规则行编辑状态：一次只展开一行；排序/删除时关闭
    pub(crate) rule_edit: Option<rules::RuleEdit>,
    /// 新增规则草稿（常驻，打开添加卡时使用）
    pub(crate) new_rule: rules::RuleEdit,
    pub(crate) show_add_rule: bool,
    /// 自动分流状态（远程来自 RuntimeSummary.split，本地来自 LocalBackend 只读状态）。
    pub(crate) split_status: Option<SplitStatusWire>,
    /// 自动分流配置校验/保存错误，展示在自动分流页卡片内。
    pub(crate) split_error: Option<String>,
    /// TUN 配置校验/保存错误，展示在 TUN 模式页。
    pub(crate) tun_error: Option<String>,
    /// 手动触发更新后的本地 pending 状态机。
    pub(crate) split_update_pending: bool,
    pub(crate) split_update_baseline: Option<(Option<u64>, u64)>,
    pub(crate) split_update_started: Option<std::time::Instant>,
    /// 规则页选路查询输入与结果。
    pub(crate) lookup_host: String,
    pub(crate) lookup_port: String,
    pub(crate) lookup_error: Option<String>,
    pub(crate) lookup_notice: Option<String>,
    pub(crate) lookup_result: Option<rules::LookupResult>,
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
    pub(crate) update_tx: std::sync::mpsc::Sender<proxyone_core::update::Msg>,
    pub(crate) update_rx: std::sync::mpsc::Receiver<proxyone_core::update::Msg>,
    pub(crate) update_progress: std::sync::Arc<proxyone_core::update::Progress>,
    pub(crate) update_ui: UpdateUi,
    pub(crate) update_pending: Option<proxyone_core::update::Release>,
    pub(crate) update_manual: bool,
    /// 窗口尺寸状态：变化防抖 1s 后落盘到 window.json
    pub(crate) win_state: window_state::WindowState,
    pub(crate) win_dirty_at: Option<std::time::Instant>,
    /// CF 池已完成任务的序号基线：跨页提示刷新结果
    pub(crate) pool_job_seen: u64,
    /// CF 优选页展开的 host key 集合（默认折叠；仅界面内存态，切换页面保留）
    pub(crate) cf_expanded_hosts: std::collections::HashSet<String>,
    /// 已落盘配置 revision（远程后端冲突检测基线）。
    pub(crate) config_revision: u64,
    /// 后台协议/版本不兼容时的只读提示。
    pub(crate) version_error: Option<String>,
    /// 保存冲突（后台或外部修改后 revision 过期）。
    pub(crate) config_conflict: Option<String>,
    /// 后台更新/重启后提示重启 GUI。
    pub(crate) daemon_prompt: Option<String>,
    /// 已见到的 daemon 实例/版本（检测更新与重启）。
    pub(crate) daemon_instance_seen: u64,
    pub(crate) daemon_version_seen: String,
    /// 远程后端待下载更新的版本标签。
    pub(crate) remote_update_tag: Option<String>,
    /// 远程后端连接状态（断线错误页）。
    pub(crate) backend_online: bool,
    /// 启动时缓存的安装路径（规避二进制替换后 current_exe 的 deleted 路径）。
    pub(crate) exe_path: std::path::PathBuf,
    /// GUI 单实例激活通道（`%t/proxyone-gui.sock`）事件接收端。
    pub(crate) activation_rx: Option<std::sync::mpsc::Receiver<()>>,
    /// `--minimized` 启动后延迟隐藏（等待 Wayland 窗口映射到 sway 后再移到 scratchpad）。
    pub(crate) startup_hide_at: Option<std::time::Instant>,
    pub(crate) startup_hide_tries: u8,
    /// 当前帧复用的状态快照：logic 采样一次，ui 直接使用，避免每帧多次克隆。
    pub(crate) frame_snapshot: Option<std::sync::Arc<proxyone_core::engine::Snapshot>>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn base(
        engine: Backend,
        cfg: config::Config,
        persisted_cfg: config::Config,
        cfg_path: std::path::PathBuf,
        warnings: Vec<String>,
        notices: Vec<proxyone_protocol::NoticeWire>,
        dark: bool,
        backend_online: bool,
        config_revision: u64,
        exe_path: std::path::PathBuf,
    ) -> Self {
        let sysproxy_on = cfg.general.sysproxy;
        let tun_cap = proxyone_core::platform::tun_embed::has_cap_net_admin();
        let tun_cap_disk = proxyone_core::platform::tun_auth::binary_has_tun_cap();
        let autostart = proxyone_core::platform::autostart::is_enabled();
        let (update_tx, update_rx) = std::sync::mpsc::channel();
        let show_warnings = !warnings.is_empty();
        let split_status = engine.split_status();
        App {
            engine,
            cfg,
            persisted_cfg,
            cfg_path,
            notices,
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
            test_all: None,
            row_edit: None,
            rule_edit: None,
            new_rule: rules::RuleEdit::blank(),
            show_add_rule: false,
            split_status,
            split_error: None,
            tun_error: None,
            split_update_pending: false,
            split_update_baseline: None,
            split_update_started: None,
            lookup_host: String::new(),
            lookup_port: "443".into(),
            lookup_error: None,
            lookup_notice: None,
            lookup_result: None,
            autostart,
            log_search: String::new(),
            log_levels: logs::LevelFilter::default(),
            log_follow: true,
            rate_history: std::collections::VecDeque::new(),
            last_sample: None,
            last_totals: (0, 0),
            dirty: false,
            msg: None,
            msg_until: None,
            load_warnings: warnings,
            show_warnings,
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
            update_progress: std::sync::Arc::new(proxyone_core::update::Progress::default()),
            update_ui: UpdateUi::Idle,
            update_pending: None,
            update_manual: false,
            win_state: window_state::load(),
            win_dirty_at: None,
            pool_job_seen: 0,
            cf_expanded_hosts: std::collections::HashSet::new(),
            config_revision,
            version_error: None,
            config_conflict: None,
            daemon_prompt: None,
            daemon_instance_seen: 0,
            daemon_version_seen: String::new(),
            remote_update_tag: None,
            backend_online,
            exe_path,
            activation_rx: None,
            startup_hide_at: None,
            startup_hide_tries: 0,
            frame_snapshot: None,
        }
    }

    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn new(boot: proxyone_core::store::Boot) -> Self {
        let dark = boot.config.general.theme != "light";
        let warnings = boot.warnings.clone();
        let persisted_cfg = boot.config.clone();
        let cfg = boot.config.clone();
        let cfg_path = boot.db_path.clone();
        let revision = boot.revision;
        let engine = EngineHandle::new(&boot.config);
        let backend = Backend::local(engine, boot);
        let notices = backend.notices();
        let exe_path =
            std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("proxyone"));
        let mut app = Self::base(
            backend,
            cfg,
            persisted_cfg,
            cfg_path,
            warnings.clone(),
            notices,
            dark,
            true,
            revision,
            exe_path,
        );
        // 上次异常退出可能留下指向自己的系统代理：先恢复，再由同步逻辑按意图重开
        proxyone_core::platform::sysproxy::restore_pending(&app.cfg.general.listen);
        app.engine.start(app.cfg.clone());
        // 改名前残留的注册表旧值清理；exe 被移动/重命名后修正残留的旧路径
        proxyone_core::platform::autostart::remove_legacy();
        if proxyone_core::platform::autostart::is_enabled()
            && proxyone_core::platform::autostart::stale()
        {
            let _ = proxyone_core::platform::autostart::set_enabled(true);
        }
        app.autostart = proxyone_core::platform::autostart::is_enabled();
        // 上一代替换残留（.old/.new）清理；版本变化则提示「已更新」
        proxyone_core::update::cleanup_stale();
        if !warnings.is_empty() {
            app.notify((
                format!("配置已自动修正 {} 项，详情见弹窗", warnings.len()),
                palette(dark).tone(theme::Tone::Warning).fg,
            ));
        }
        if let Some(prev) = proxyone_core::update::take_version_change() {
            app.notify((
                format!(
                    "已更新到 v{}（原 v{prev}）",
                    proxyone_core::update::CURRENT_VERSION
                ),
                palette(dark).tone(theme::Tone::Success).fg,
            ));
        }
        // 自动更新会替换可执行文件并清掉 filecap：启用 TUN 但缺权限时提醒重新授权
        if app.cfg.tun.enabled && !app.tun_cap {
            let text = if app.tun_cap_disk {
                "TUN 已启用：cap_net_admin 已写入可执行文件，重启 proxyone 后生效"
            } else {
                "TUN 已启用但缺少 cap_net_admin：请在「TUN 模式」页授权，或重启后重新授权"
            };
            app.notify((
                text.to_string(),
                palette(dark).tone(theme::Tone::Warning).fg,
            ));
        }
        // 每 24h 至多一次的启动静默检查
        if app.cfg.update.auto_check && proxyone_core::update::should_auto_check() {
            app.check_updates(false);
        }
        app
    }

    /// Linux 桌面 GUI：连接 `proxyone --daemon` 的远程后端。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn new_remote(backend: Backend, _minimized: bool, exe_path: std::path::PathBuf) -> Self {
        let initial = backend.initial_state();
        let summary = backend.runtime_summary();
        let (cfg, cfg_path, warnings, revision, notices) = match &initial {
            Some(st) => (
                st.config.clone(),
                std::path::PathBuf::from(&st.cfg_path),
                st.warnings.clone(),
                st.config_revision,
                st.notices.clone(),
            ),
            None => (
                config::Config::default(),
                config::default_config_path().with_file_name(proxyone_core::store::DB_FILE),
                Vec::new(),
                0,
                Vec::new(),
            ),
        };
        let dark = cfg.general.theme != "light";
        let persisted = cfg.clone();
        let online = backend.connected();
        let mut app = Self::base(
            backend, cfg, persisted, cfg_path, warnings, notices, dark, online, revision, exe_path,
        );
        app.version_error = app.engine.version_mismatch();
        if let Some(st) = initial {
            app.apply_state_snapshot(&st, true, None);
            if !st.warnings.is_empty() {
                app.notify((
                    format!("配置已自动修正 {} 项，详情见弹窗", st.warnings.len()),
                    palette(dark).tone(theme::Tone::Warning).fg,
                ));
            }
        }
        if let Some(sum) = summary {
            app.apply_remote_summary_values(&sum);
            app.daemon_instance_seen = sum.daemon_instance;
            app.daemon_version_seen = sum.daemon_version.clone();
            if online && app.cfg.tun.enabled && !app.tun_cap {
                let text = if app.tun_cap_disk {
                    "TUN 已启用：cap_net_admin 已写入可执行文件，请重启后台服务后生效"
                } else {
                    "TUN 已启用但后台缺少 cap_net_admin：请在「TUN 模式」页授权并重启后台服务"
                };
                app.notify((
                    text.to_string(),
                    palette(dark).tone(theme::Tone::Warning).fg,
                ));
            }
        }
        app
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn set_activation_rx(&mut self, rx: std::sync::mpsc::Receiver<()>) {
        self.activation_rx = Some(rx);
    }

    /// 调度 `--minimized` 启动隐藏：首个帧后尝试移入托盘/scratchpad。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn schedule_startup_hide(&mut self) {
        self.startup_hide_at =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(300));
        self.startup_hide_tries = 0;
    }

    /// 合并远程状态快照：保留本地未保存草稿，只更新未编辑字段。
    fn apply_state_snapshot(
        &mut self,
        st: &StateResponse,
        first: bool,
        ctx: Option<&egui::Context>,
    ) {
        let old_persisted = self.persisted_cfg.clone();
        let old_revision = self.config_revision;
        self.version_error = self.engine.version_mismatch();
        self.config_revision = st.config_revision;
        self.cfg_path = std::path::PathBuf::from(&st.cfg_path);
        self.notices = st.notices.clone();
        self.load_warnings = st.warnings.clone();
        if !st.warnings.is_empty() {
            self.show_warnings = true;
        }
        if first || !self.dirty {
            self.cfg = st.config.clone();
            self.persisted_cfg = st.config.clone();
            self.dirty = false;
        } else {
            let old = self.persisted_cfg.clone();
            let conflict = merge_config(&mut self.cfg, &old, &st.config);
            self.persisted_cfg = st.config.clone();
            if conflict {
                self.dirty = true;
                self.config_conflict = Some(
                    "后台配置已发生变化，并与本地草稿修改了同一字段。请重新加载后台配置或覆盖保存草稿。"
                        .into(),
                );
                self.notify((
                    "后台配置已变化，已保留你的未保存修改".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
            }
        }
        self.sysproxy_on = st.runtime_view.sysproxy_on;
        self.tun_cap = st.runtime_view.tun_cap;
        self.tun_cap_disk = st.runtime_view.tun_cap_disk;
        self.autostart = st.runtime_view.autostart;
        self.update_ui = update_ui_from_wire(st.runtime_view.update.state);
        self.remote_update_tag = st.runtime_view.update.pending_tag.clone();
        self.clear_lookup_on_config_change(
            &old_persisted,
            &st.config,
            old_revision,
            st.config_revision,
        );
        self.sync_split_status(Some(st.runtime_view.split.clone()));
        let new_dark = self.cfg.general.theme != "light";
        if new_dark != self.dark {
            self.dark = new_dark;
            if let Some(ctx) = ctx {
                apply_theme(ctx, new_dark);
            }
        }
    }

    fn apply_remote_summary_values(&mut self, sum: &RuntimeSummary) {
        self.tun_cap = sum.tun_cap;
        self.tun_cap_disk = sum.tun_cap_disk;
        self.autostart = sum.autostart;
        self.sysproxy_on = sum.sysproxy_on;
        self.update_ui = update_ui_from_wire(sum.update.state);
        self.remote_update_tag = sum.update.pending_tag.clone();
        self.version_error = self.engine.version_mismatch();
        self.sync_split_status(Some(sum.split.clone()));
    }

    fn handle_backend_events(&mut self, ctx: &egui::Context, events: Vec<BackendEvent>) {
        for ev in events {
            match ev {
                BackendEvent::Connected {
                    first,
                    version_mismatch,
                    state,
                } => {
                    let was_online = self.backend_online;
                    self.backend_online = true;
                    self.version_error = version_mismatch;
                    self.apply_state_snapshot(&state, first, Some(ctx));
                    if !was_online {
                        self.notify((
                            "已连接后台代理服务".into(),
                            palette(self.dark).tone(theme::Tone::Success).fg,
                        ));
                    }
                }
                BackendEvent::Disconnected => {
                    if self.backend_online {
                        self.notify((
                            "后台代理服务连接断开，正在重连…".into(),
                            palette(self.dark).tone(theme::Tone::Warning).fg,
                        ));
                    }
                    self.backend_online = false;
                    self.show_window(ctx);
                }
                BackendEvent::ConfigChanged {
                    revision,
                    config,
                    cfg_path,
                    warnings,
                } => {
                    let old = self.persisted_cfg.clone();
                    let old_revision = self.config_revision;
                    let conflict = merge_config(&mut self.cfg, &old, &config);
                    self.persisted_cfg = config;
                    self.config_revision = revision;
                    let new_persisted = self.persisted_cfg.clone();
                    self.clear_lookup_on_config_change(
                        &old,
                        &new_persisted,
                        old_revision,
                        revision,
                    );
                    self.cfg_path = std::path::PathBuf::from(cfg_path);
                    self.load_warnings = warnings.clone();
                    if !warnings.is_empty() {
                        self.show_warnings = true;
                    }
                    if conflict {
                        self.dirty = true;
                        self.config_conflict = Some(
                            "后台配置已发生变化，并与本地草稿修改了同一字段。请重新加载后台配置或覆盖保存草稿。"
                                .into(),
                        );
                        self.notify((
                            "后台配置已变化，已保留你的未保存修改".into(),
                            palette(self.dark).tone(theme::Tone::Warning).fg,
                        ));
                    }
                    let new_dark = self.cfg.general.theme != "light";
                    if new_dark != self.dark {
                        self.dark = new_dark;
                        apply_theme(ctx, new_dark);
                    }
                    self.version_error = self.engine.version_mismatch();
                }
                BackendEvent::Toast { tone, message } => {
                    let color = match tone {
                        ToastTone::Info => palette(self.dark).text_muted,
                        ToastTone::Ok => palette(self.dark).tone(theme::Tone::Success).fg,
                        ToastTone::Warn => palette(self.dark).tone(theme::Tone::Warning).fg,
                        ToastTone::Error => palette(self.dark).tone(theme::Tone::Danger).fg,
                    };
                    self.notify((message, color));
                }
                BackendEvent::DaemonNotice { kind, message } => {
                    let color = match kind {
                        DaemonNoticeKind::Updated => {
                            palette(self.dark).tone(theme::Tone::Success).fg
                        }
                        DaemonNoticeKind::Restarting => {
                            palette(self.dark).tone(theme::Tone::Accent).fg
                        }
                        DaemonNoticeKind::ConfigReloaded => {
                            palette(self.dark).tone(theme::Tone::Success).fg
                        }
                        DaemonNoticeKind::UpdateError => {
                            palette(self.dark).tone(theme::Tone::Warning).fg
                        }
                    };
                    self.notify((message, color));
                }
            }
        }
    }

    /// 后台/外部配置变化且路由相关字段变化时，清空规则页旧查询结果。
    fn clear_lookup_on_config_change(
        &mut self,
        old: &config::Config,
        new: &config::Config,
        old_revision: u64,
        new_revision: u64,
    ) {
        if old_revision != new_revision
            && (old.routes != new.routes
                || old.upstreams != new.upstreams
                || old.split_routing != new.split_routing)
        {
            self.invalidate_lookup("配置已变化，请重新查询");
        }
    }

    fn invalidate_lookup(&mut self, notice: &str) {
        if self.lookup_result.is_some() || self.lookup_error.is_some() {
            self.lookup_result = None;
            self.lookup_error = None;
            self.lookup_notice = Some(notice.to_string());
        }
    }

    /// 同步自动分流状态，处理查询结果失效与「立即更新」pending 状态机。
    pub(crate) fn sync_split_status(&mut self, status: Option<SplitStatusWire>) {
        let stale_lookup = self.lookup_result.as_ref().is_some_and(|result| {
            status.as_ref().is_some_and(|s| {
                result.split_data_version != s.data_version
                    || result.split_loaded != [s.gfwlist_loaded, s.geosite_loaded, s.geoip_loaded]
                    || result.split_enabled != s.enabled
            })
        });
        if stale_lookup {
            self.invalidate_lookup("自动分流数据或状态已变化，请重新查询");
        }
        self.split_status = status;
        if self.split_update_pending {
            let now = std::time::Instant::now();
            let started = self.split_update_started.unwrap_or(now);
            let current = self.split_status.clone();
            let mut finished = false;
            if let Some(st) = &current {
                if st.updating {
                    // 状态已进入更新中，按钮由 updating 接管禁用。
                    finished = true;
                } else if let Some((last_attempt, data_version)) = self.split_update_baseline
                    && (st.last_attempt != last_attempt || st.data_version != data_version)
                {
                    finished = true;
                }
            }
            if finished {
                self.split_update_pending = false;
                self.split_update_baseline = None;
                self.split_update_started = None;
            } else if started.elapsed() >= std::time::Duration::from_secs(30) {
                self.split_update_pending = false;
                self.split_update_baseline = None;
                self.split_update_started = None;
                self.notify((
                    "等待自动分流更新状态超时，请稍后重新查询状态".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
            }
        }
    }

    /// 远程后端每帧同步运行时摘要与后台实例/版本变化提示。
    fn sync_remote_summary(&mut self) {
        let Some(sum) = self.engine.runtime_summary() else {
            return;
        };
        self.apply_remote_summary_values(&sum);
        if self.daemon_instance_seen == 0 {
            self.daemon_instance_seen = sum.daemon_instance;
            self.daemon_version_seen = sum.daemon_version.clone();
            return;
        }
        if self.daemon_instance_seen != sum.daemon_instance {
            let version_changed = self.daemon_version_seen != sum.daemon_version;
            if self.daemon_version_seen.is_empty() {
                self.daemon_version_seen = sum.daemon_version.clone();
            } else if version_changed {
                let prompt = format!(
                    "后台服务已更新到 v{}，界面已重新连接。请重启界面以保持一致。",
                    sum.daemon_version
                );
                self.daemon_prompt = Some(prompt);
                self.notify((
                    format!("后台服务已更新到 v{}，建议重启界面", sum.daemon_version),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
            } else {
                let prompt = "后台服务已重启，界面已重新连接。请重启界面以保持一致。".to_string();
                self.daemon_prompt = Some(prompt);
                self.notify((
                    "后台服务已重启，已重新连接".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
            }
            self.daemon_instance_seen = sum.daemon_instance;
            self.daemon_version_seen = sum.daemon_version;
        }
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

    /// 首页启停开关能否用于第 `i` 行：开关按「已保存配置」的序号下发，
    /// 草稿里新增、删除或改过名的上游与已保存配置对不上，要先保存才能启停。
    pub(crate) fn upstream_toggle_ready(&self, i: usize) -> bool {
        matches!(
            (self.cfg.upstreams.get(i), self.persisted_cfg.upstreams.get(i)),
            (Some(draft), Some(saved)) if draft.name == saved.name
        )
    }

    /// 规则是否与已保存配置不同：按位置比较，新增/编辑/重排都算待保存。
    pub(crate) fn rule_pending(&self, i: usize) -> bool {
        self.cfg.routes.get(i) != self.persisted_cfg.routes.get(i)
    }

    /// CF 池配置是否与已保存配置不同。
    pub(crate) fn cf_pool_pending(&self) -> bool {
        self.cfg.cf_pool != self.persisted_cfg.cf_pool
    }

    /// 保存配置；引擎运行中则应用新配置（必要时重启）。返回是否成功落盘。
    pub(crate) fn save_and_apply(&mut self) -> bool {
        if !self.dirty {
            return true;
        }
        // 前置防线：监听地址无效直接中止（引擎 bind 失败另有 ApplyWait 报错兜底）
        if let Err(msg) = proxyone_core::util::validate_listen(&self.cfg.general.listen) {
            self.notify((
                format!("保存中止：{msg}，请在设置页修正监听地址"),
                palette(self.dark).tone(theme::Tone::Danger).fg,
            ));
            return false;
        }
        match self.save_config_inner(true) {
            Ok(outcome) => {
                if outcome.applied_live {
                    self.notify((
                        "已保存，新的转发规则已即时生效".into(),
                        palette(self.dark).tone(theme::Tone::Success).fg,
                    ));
                } else if outcome.restarted {
                    self.apply_wait = Some(ApplyWait {
                        started: std::time::Instant::now(),
                    });
                    self.notify((
                        "已保存，正在重启引擎".into(),
                        palette(self.dark).tone(theme::Tone::Accent).fg,
                    ));
                } else {
                    self.notify((
                        "已保存配置".into(),
                        palette(self.dark).tone(theme::Tone::Success).fg,
                    ));
                }
                true
            }
            Err(SaveError::Conflict(_)) => {
                self.notify((
                    "保存冲突：配置已被其他操作修改，请选择重新加载或覆盖保存".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
                false
            }
            Err(SaveError::VersionMismatch(msg)) => {
                self.version_error = Some(msg.clone());
                self.notify((
                    format!("后台服务版本不兼容，已禁止写入: {msg}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
            Err(SaveError::Message(e)) => {
                self.notify((
                    format!("保存失败: {e}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
        }
    }

    /// 只写配置、不重启引擎；用于关闭/退出前的「保存」。
    /// 返回 true 表示已成功落盘；冲突或失败时返回 false。
    pub(crate) fn save_config(&mut self) -> bool {
        match self.save_config_inner(false) {
            Ok(_) => {
                self.notify((
                    "已保存配置".into(),
                    palette(self.dark).tone(theme::Tone::Success).fg,
                ));
                true
            }
            Err(SaveError::Conflict(_)) => {
                self.notify((
                    "保存冲突：配置已被其他操作修改".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
                false
            }
            Err(SaveError::VersionMismatch(msg)) => {
                self.version_error = Some(msg.clone());
                self.notify((
                    format!("后台服务版本不兼容，已禁止写入: {msg}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
            Err(SaveError::Message(e)) => {
                self.notify((
                    format!("保存失败: {e}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
                false
            }
        }
    }

    fn save_config_inner(&mut self, restart_if_running: bool) -> Result<SaveOutcome, SaveError> {
        if let Some(msg) = self.version_error.clone() {
            return Err(SaveError::VersionMismatch(msg));
        }
        let normalized =
            config::validate_split_routing(&self.cfg.split_routing).map_err(|msg| {
                self.split_error = Some(msg.clone());
                SaveError::Message(msg)
            })?;
        self.cfg.split_routing = normalized;
        self.split_error = None;
        normalize_tun_bypass_for_save(&mut self.cfg).map_err(|msg| {
            self.tun_error = Some(msg.clone());
            SaveError::Message(msg)
        })?;
        self.tun_error = None;
        let old_persisted = self.persisted_cfg.clone();
        let old_revision = self.config_revision;
        match self.engine.save_config(&self.cfg, restart_if_running) {
            Ok(outcome) => {
                self.persisted_cfg = self.cfg.clone();
                self.dirty = false;
                self.config_revision = outcome.revision;
                let new_persisted = self.persisted_cfg.clone();
                self.clear_lookup_on_config_change(
                    &old_persisted,
                    &new_persisted,
                    old_revision,
                    outcome.revision,
                );
                let status = self.engine.split_status();
                self.sync_split_status(status);
                Ok(outcome)
            }
            Err(SaveError::Conflict(msg)) => {
                self.dirty = true;
                self.config_conflict = Some(msg.clone());
                Err(SaveError::Conflict(msg))
            }
            Err(SaveError::VersionMismatch(msg)) => {
                self.version_error = Some(msg.clone());
                Err(SaveError::VersionMismatch(msg))
            }
            Err(e @ SaveError::Message(_)) => {
                if let SaveError::Message(msg) = &e {
                    if msg.contains("自动分流") {
                        self.split_error = Some(msg.clone());
                    }
                    if msg.contains("绕过 TUN") {
                        self.tun_error = Some(msg.clone());
                    }
                }
                Err(e)
            }
        }
    }

    /// 即时保存单个配置字段：从已落盘基线克隆，避免把规则/上游草稿一起写盘。
    pub(crate) fn persist_incidental(&mut self, change: IncidentalChange) -> bool {
        match self.engine.persist_incidental(&change) {
            Ok(revision) => {
                change.apply_to(&mut self.cfg);
                change.apply_to(&mut self.persisted_cfg);
                self.config_revision = revision;
                true
            }
            Err(e) => {
                self.dirty = true;
                self.notify((
                    format!("保存设置失败: {e}"),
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
        self.persist_incidental(IncidentalChange::Theme(theme_name.into()));
    }

    pub(crate) fn set_autostart(&mut self, enable: bool) {
        if self.engine.is_remote() {
            match self.engine.set_autostart(enable) {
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
                    self.notify((
                        format!("开机启动设置失败: {e}"),
                        palette(self.dark).tone(theme::Tone::Danger).fg,
                    ));
                }
            }
            return;
        }
        match proxyone_core::platform::autostart::set_enabled(enable) {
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
                self.autostart = proxyone_core::platform::autostart::is_enabled();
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
        crate::platform::window_control::show(ctx);
    }

    pub(crate) fn hide_window(&mut self, ctx: &egui::Context) {
        self.close_prompt = ClosePrompt::None;
        crate::platform::window_control::set_gui_dirty(self.dirty);
        crate::platform::window_control::hide(ctx);
    }

    /// 统一退出：远程模式仅退出 GUI（后台 daemon 继续运行）；
    /// 本地模式恢复系统代理、停止引擎、关闭窗口。
    pub(crate) fn exit_app(&mut self, ctx: &egui::Context) {
        self.exiting = true;
        self.close_prompt = ClosePrompt::None;
        window_state::save(&self.win_state);
        if !self.engine.is_remote() {
            if let Err(e) = proxyone_core::platform::sysproxy::disable(&self.cfg.general.listen) {
                eprintln!("退出恢复系统代理失败: {e:#}");
            }
            self.engine.stop();
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// 用启动时缓存的安装路径拉起新 GUI 并退出当前界面（不动后台 daemon）。
    pub(crate) fn restart_gui(&mut self, ctx: &egui::Context) {
        let exe = self.exe_path.clone();
        match std::process::Command::new(&exe).arg("--updated").spawn() {
            Ok(_) => {
                self.exiting = true;
                self.close_prompt = ClosePrompt::None;
                window_state::save(&self.win_state);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => {
                self.notify((
                    format!("重启界面失败: {e}"),
                    palette(self.dark).tone(theme::Tone::Danger).fg,
                ));
            }
        }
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
        if let Some(at) = self.startup_hide_at
            && std::time::Instant::now() >= at
        {
            let handled = crate::platform::window_control::hide(ctx);
            if crate::platform::window_control::is_sway()
                && !handled
                && self.startup_hide_tries < 20
            {
                self.startup_hide_tries += 1;
                self.startup_hide_at =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(300));
            } else {
                self.startup_hide_at = None;
            }
        }
        if self.engine.is_remote() {
            let events = self.engine.poll();
            self.handle_backend_events(ctx, events);
            self.sync_remote_summary();
            if let Some(rx) = &self.activation_rx {
                let mut show = false;
                while rx.try_recv().is_ok() {
                    show = true;
                }
                if show {
                    self.show_window(ctx);
                }
            }
        } else {
            let status = self.engine.split_status();
            self.sync_split_status(status);
        }
        let mut msgs = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(m) = tray.try_recv() {
                msgs.push(m);
            }
        }
        for m in msgs {
            match m {
                TrayMsg::ShowWindow => {
                    crate::platform::window_control::show(ctx);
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
                    if !self.set_tun(on) {
                        // 窗口隐藏时托盘点击失败没有可见反馈；把主窗口唤回，
                        // 让 set_tun 刚写入状态卡的权限/错误提示被用户看到。
                        self.show_window(ctx);
                    }
                }
                TrayMsg::TestAll => {
                    // 与首页按钮同一条路径：记基线、等结果、给汇总
                    self.start_test_all();
                }
                TrayMsg::OpenConfig => {
                    if let Err(e) = proxyone_core::platform::desktop::reveal_path(&self.cfg_path) {
                        self.notify((
                            format!("打开配置所在目录失败: {e}"),
                            palette(self.dark).tone(theme::Tone::Danger).fg,
                        ));
                    }
                }
                TrayMsg::StopDaemon => {
                    if self.engine.is_remote() {
                        match self.engine.stop_daemon() {
                            Ok(()) => {
                                self.notify((
                                    "已停止后台代理服务".into(),
                                    palette(self.dark).tone(theme::Tone::Success).fg,
                                ));
                            }
                            Err(e) => {
                                self.notify((
                                    format!("停止后台代理服务失败: {e}"),
                                    palette(self.dark).tone(theme::Tone::Danger).fg,
                                ));
                            }
                        }
                    } else {
                        self.notify((
                            "本地模式没有独立后台服务".into(),
                            palette(self.dark).tone(theme::Tone::Warning).fg,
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
        // 每帧只取一次快照：托盘、应用结果、后台任务提示与 ui() 共用。
        let frame_snapshot = std::sync::Arc::new(self.engine.snapshot());
        self.frame_snapshot = Some(frame_snapshot.clone());
        // 托盘信息放在 logic() 刷新：窗口隐藏到托盘时依然每秒同步
        if let Some(tray) = &mut self.tray {
            tray.sync_snapshot(&frame_snapshot);
            tray.set_sysproxy_checked(self.sysproxy_on);
            tray.set_tun_checked(self.cfg.tun.enabled);
        }
        // 系统代理声明式同步（1s 节流）：仅本地模式；远程由 daemon 后台循环对齐
        if !self.engine.is_remote() {
            let now = std::time::Instant::now();
            let due = self
                .sysproxy_last
                .is_none_or(|t| now.duration_since(t).as_millis() >= 1000);
            if self.sysproxy_resync || due {
                self.sysproxy_resync = false;
                self.sysproxy_last = Some(now);
                self.sync_sysproxy();
            }
        }
        // 更新事件：Checked 只在手动检查时提示失败/无更新，自动检查保持静默
        self.drain_update_events();
        // 保存并应用后等待引擎给出最终结果：Running 成功 / BindFailed 失败 / 超时兜底
        if self.apply_wait.is_some() {
            let snap_now = &frame_snapshot;
            let timed_out = self
                .apply_wait
                .as_ref()
                .is_some_and(|w| w.started.elapsed().as_secs() >= 2);
            let outcome: Option<(String, theme::Tone)> = match snap_now.phase {
                Phase::Running => Some(("已应用，引擎已重启".to_string(), theme::Tone::Success)),
                Phase::BindFailed => Some((
                    format!(
                        "配置已保存，但引擎启动失败：{}",
                        snap_now.error.as_deref().unwrap_or("未知错误")
                    ),
                    theme::Tone::Danger,
                )),
                Phase::Stopped if timed_out => Some((
                    "配置已保存，但引擎未能启动".to_string(),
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
        let busy_snap = &frame_snapshot;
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
        // 「测试全部」：结果齐了给汇总提示，太久没结果给超时提示
        self.poll_test_all(busy_snap);
        crate::platform::window_control::set_gui_dirty(self.dirty);
        let spinning = self.apply_wait.is_some()
            || self.test_all.is_some()
            || busy_snap.pool.busy
            || busy_snap.upstreams.iter().any(|u| u.testing)
            || self.update_ui == UpdateUi::Checking
            || self.update_ui == UpdateUi::Downloading
            || self.split_update_pending
            || self
                .split_status
                .as_ref()
                .is_some_and(|status| status.updating);
        if spinning {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        } else {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.engine.is_remote() && !self.engine.connected() {
            self.connection_error_view(ui);
            self.global_toast(&ctx);
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
            return;
        }
        let snap = self
            .frame_snapshot
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(self.engine.snapshot()));
        // 每帧采样与页面开关无关：保证统计页热力图始终是真正的「最近 15 分钟」
        self.sample_rates(&snap);

        nav::side_panel(self, ui);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette(self.dark).bg)
                    .inner_margin(egui::Margin::same(theme::PAGE_PADDING)),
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
                                Page::Split => self.split_view(ui),
                                Page::Tun => self.tun_view(ui),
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
        self.notices_window(&ctx);
        self.config_conflict_window(&ctx);
        self.daemon_prompt_window(&ctx);
        self.close_window(&ctx);
        self.confirm_window(&ctx);

        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
}

impl App {
    /// 远程后端连接失败时的可见错误页（即使 --minimized 也保持窗口可见）。
    fn connection_error_view(&mut self, ui: &mut egui::Ui) {
        use crate::ui::theme::{
            SPACE_MD, SPACE_SM, SPACE_XL, SPACE_XXL, SZ_BODY, SZ_HERO, SZ_SMALL,
        };
        use crate::ui::widgets::{ButtonVariant, CardVariant, card, styled_button};

        let ctx = ui.ctx().clone();
        let dark = self.dark;
        let p = palette(dark);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(p.bg)
                    .inner_margin(egui::Margin::same(SPACE_XXL as i8)),
            )
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(SPACE_XXL * 2.0);
                    let width = (ui.available_width() - SPACE_XXL * 2.0).clamp(260.0, 440.0);
                    let height = ui.available_height();
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, height),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            card(ui, &p, CardVariant::Default, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        egui::RichText::new("后台服务未连接")
                                            .size(SZ_HERO)
                                            .strong()
                                            .color(p.danger),
                                    );
                                    ui.add_space(SPACE_MD);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "无法连接本地控制通道：{}",
                                            proxyone_client::control_socket_path().display()
                                        ))
                                        .size(SZ_SMALL)
                                        .monospace()
                                        .color(p.text_muted),
                                    );
                                    ui.add_space(SPACE_SM);
                                    ui.label(
                                        egui::RichText::new(
                                            "后台代理服务可能尚未启动、已停止或正在重启。界面每秒自动重连。",
                                        )
                                        .size(SZ_BODY),
                                    );
                                    if let Some(msg) = &self.version_error {
                                        ui.add_space(SPACE_MD);
                                        ui.label(
                                            egui::RichText::new(format!("版本不兼容：{msg}"))
                                                .size(SZ_BODY)
                                                .color(p.danger),
                                        );
                                    }
                                    ui.add_space(SPACE_XL);
                                    ui.horizontal_wrapped(|ui| {
                                        if styled_button(
                                            ui,
                                            "启动后台服务",
                                            ButtonVariant::Primary,
                                            dark,
                                        )
                                        .clicked()
                                        {
                                            match proxyone_core::platform::daemon_launch::spawn_daemon(
                                                &[],
                                            ) {
                                                Ok(_) => self.notify((
                                                    "已请求启动后台服务，等待连接…".into(),
                                                    p.tone(theme::Tone::Accent).fg,
                                                )),
                                                Err(e) => self.notify((
                                                    format!("启动后台服务失败: {e}"),
                                                    p.tone(theme::Tone::Danger).fg,
                                                )),
                                            }
                                        }
                                        if styled_button(
                                            ui,
                                            "重试连接",
                                            ButtonVariant::Secondary,
                                            dark,
                                        )
                                        .clicked()
                                        {
                                            let events = self.engine.poll();
                                            self.handle_backend_events(&ctx, events);
                                            self.sync_remote_summary();
                                            if self.engine.connected() {
                                                self.notify((
                                                    "已连接后台代理服务".into(),
                                                    p.tone(theme::Tone::Success).fg,
                                                ));
                                            } else {
                                                self.notify((
                                                    "仍未连接后台服务，请确认后台代理服务已启动".into(),
                                                    p.tone(theme::Tone::Warning).fg,
                                                ));
                                            }
                                        }
                                        if styled_button(
                                            ui,
                                            "退出界面",
                                            ButtonVariant::Tertiary,
                                            dark,
                                        )
                                        .clicked()
                                        {
                                            self.exit_app(&ctx);
                                        }
                                    });
                                });
                            });
                        },
                    );
                });
            });
    }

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
        if self.engine.is_remote() {
            return match self.engine.set_sysproxy(on) {
                Ok(outcome) => {
                    self.sysproxy_on = on;
                    self.cfg.general.sysproxy = on;
                    self.persisted_cfg.general.sysproxy = on;
                    self.config_revision = outcome.revision;
                    let msg = outcome.message.unwrap_or_else(|| {
                        if on {
                            "系统代理已指向本网关".into()
                        } else {
                            "系统代理已恢复原状".into()
                        }
                    });
                    self.notify((msg, palette(self.dark).tone(theme::Tone::Success).fg));
                    true
                }
                Err(e) => {
                    self.notify((
                        format!("系统代理设置失败: {e}"),
                        palette(self.dark).tone(theme::Tone::Danger).fg,
                    ));
                    false
                }
            };
        }
        let listen = self.cfg.general.listen.clone();
        let result = if on {
            proxyone_core::platform::sysproxy::enable(&listen)
        } else {
            proxyone_core::platform::sysproxy::disable(&listen)
        };
        match result {
            Ok(()) => {
                self.sysproxy_on = on;
                self.cfg.general.sysproxy = on;
                let saved = self.persist_incidental(IncidentalChange::Sysproxy(on));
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

    /// TUN 模式开关：需要具备 `cap_net_admin`；与系统代理互斥。
    /// 持久化 `tun.enabled` 并在引擎运行时重启以应用；返回是否成功。
    pub(crate) fn set_tun(&mut self, on: bool) -> bool {
        if self.cfg.tun.enabled == on {
            return true;
        }
        if on {
            if !proxyone_core::platform::tun_auth::supported() {
                self.notify((
                    "当前平台不支持 TUN 模式".into(),
                    palette(self.dark).tone(theme::Tone::Warning).fg,
                ));
                return false;
            }
            if self.engine.is_remote() {
                // 远程模式以 daemon 上报的 tun_cap 为准，不在 GUI 进程重新探测
                if !self.tun_cap {
                    let msg: String = if cfg!(windows) {
                        "后台服务缺少管理员权限：请在「TUN 模式」页点「以管理员启动后台服务」（UAC）后再开启 TUN".into()
                    } else if self.tun_cap_disk {
                        "已授予 cap_net_admin，请先重启后台服务再开启 TUN 模式".into()
                    } else {
                        "后台服务缺少 cap_net_admin：请先在本页授权 TUN 权限并重启后台服务".into()
                    };
                    self.notify((msg, palette(self.dark).tone(theme::Tone::Warning).fg));
                    return false;
                }
            } else if !self.tun_cap {
                // 重新探测一次（可执行文件可能在应用外刚被 setcap）
                self.tun_cap = proxyone_core::platform::tun_embed::has_cap_net_admin();
                self.tun_cap_disk = proxyone_core::platform::tun_auth::binary_has_tun_cap();
                if !self.tun_cap {
                    let msg: String = if cfg!(windows) {
                        "缺少管理员权限：请以管理员身份重新运行 proxyone（TUN 数据面随后台服务进程）".into()
                    } else if self.tun_cap_disk {
                        "已授予 cap_net_admin，请先重启 proxyone 再开启 TUN 模式".into()
                    } else {
                        "缺少 cap_net_admin：请先在本页授权 TUN 权限并重启 proxyone".into()
                    };
                    self.notify((msg, palette(self.dark).tone(theme::Tone::Warning).fg));
                    return false;
                }
            }
            if self.sysproxy_on && !self.set_sysproxy(false) {
                return false;
            }
        }
        if self.engine.is_remote() {
            return match self.engine.set_tun(on) {
                Ok(outcome) => {
                    self.cfg.tun.enabled = on;
                    self.persisted_cfg.tun.enabled = on;
                    self.config_revision = outcome.revision;
                    let fallback = if on {
                        if outcome.restarted {
                            "正在启用 TUN 模式，引擎重启中…"
                        } else {
                            "TUN 模式已开启（引擎未运行，下次启动生效）"
                        }
                    } else if outcome.restarted {
                        "正在关闭 TUN 模式，引擎重启中…"
                    } else {
                        "TUN 模式已关闭"
                    };
                    let msg = outcome.message.unwrap_or_else(|| fallback.into());
                    if outcome.restarted {
                        self.apply_wait = Some(ApplyWait {
                            started: std::time::Instant::now(),
                        });
                        self.notify((msg, palette(self.dark).tone(theme::Tone::Accent).fg));
                    } else {
                        self.notify((msg, palette(self.dark).tone(theme::Tone::Success).fg));
                    }
                    true
                }
                Err(e) => {
                    self.notify((
                        format!("TUN 模式切换失败: {e}"),
                        palette(self.dark).tone(theme::Tone::Danger).fg,
                    ));
                    false
                }
            };
        }
        if !self.persist_incidental(IncidentalChange::Tun(on)) {
            return false;
        }
        if self.engine.is_running() {
            self.engine.stop();
            let cfg = self.persisted_cfg.clone();
            self.engine.start(cfg);
            self.apply_wait = Some(ApplyWait {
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
        match (
            desired,
            proxyone_core::platform::sysproxy::is_active(&listen),
        ) {
            (true, false) => {
                if proxyone_core::platform::sysproxy::has_snapshot() {
                    self.sysproxy_on = false;
                    self.cfg.general.sysproxy = false;
                    let saved = self.persist_incidental(IncidentalChange::Sysproxy(false));
                    if saved {
                        self.notify((
                            "系统代理已被其他程序接管，已自动关闭系统代理开关".into(),
                            palette(self.dark).tone(theme::Tone::Warning).fg,
                        ));
                    }
                } else if let Err(e) = proxyone_core::platform::sysproxy::enable(&listen) {
                    self.notify((
                        format!("开启系统代理失败: {e:#}"),
                        palette(self.dark).tone(theme::Tone::Danger).fg,
                    ));
                }
            }
            (false, true) => {
                if let Err(e) = proxyone_core::platform::sysproxy::disable(&listen) {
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
    fn main_view(&mut self, ui: &mut egui::Ui, snap: &proxyone_core::engine::Snapshot) {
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
    use super::{
        CloseAction, Page, close_action, incidental_snapshot, normalize_tun_bypass_for_save,
    };
    use proxyone_core::config::{Config, RouteAction, RouteRule};

    #[test]
    fn footer_shows_only_on_editing_pages() {
        assert!(Page::Main.shows_footer());
        assert!(Page::Rules.shows_footer());
        assert!(Page::Split.shows_footer());
        assert!(Page::Tun.shows_footer());
        assert!(Page::CfPool.shows_footer());
        assert!(Page::Settings.shows_footer());
        assert!(!Page::Stats.shows_footer());
        assert!(!Page::Logs.shows_footer());
    }

    #[test]
    fn nav_lists_eight_pages_in_order() {
        assert_eq!(
            Page::NAV.map(|(p, _)| p),
            [
                Page::Main,
                Page::Rules,
                Page::Split,
                Page::Tun,
                Page::CfPool,
                Page::Stats,
                Page::Logs,
                Page::Settings
            ]
        );
        assert_eq!(Page::NAV[0].1, "主页");
        assert_eq!(Page::NAV[1].1, "转发规则");
        assert_eq!(Page::NAV[2].1, "自动分流");
        assert_eq!(Page::NAV[3].1, "TUN 模式");
        assert_eq!(Page::NAV[4].1, "CF 优选");
        assert_eq!(Page::NAV[7].1, "设置");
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
    fn merge_config_keeps_dirty_fields_and_applies_backend_changes() {
        use super::merge_config;
        let mut old = Config::default();
        old.routes.clear();
        let mut draft = old.clone();
        draft.routes.push(RouteRule {
            host: "draft.example".into(),
            action: RouteAction::Direct,
            ..RouteRule::default()
        });
        let mut new = old.clone();
        new.general.theme = "light".into();
        let conflict = merge_config(&mut draft, &old, &new);
        assert!(!conflict);
        assert_eq!(draft.general.theme, "light");
        assert_eq!(draft.routes.len(), 1, "本地未保存草稿必须保留");
    }

    #[test]
    fn merge_config_flags_same_field_conflict_without_overwriting_draft() {
        use super::merge_config;
        let old = Config::default();
        let mut draft = old.clone();
        draft.cf_pool.max_candidates = 99;
        let mut new = old.clone();
        new.cf_pool.max_candidates = 42;
        let conflict = merge_config(&mut draft, &old, &new);
        assert!(conflict);
        assert_eq!(draft.cf_pool.max_candidates, 99);
    }

    #[test]
    fn merge_config_merges_split_routing_and_flags_same_field_conflict() {
        use super::merge_config;
        let old = Config::default();
        let mut draft = old.clone();
        draft.split_routing.gfwlist_url = Some("https://draft.example/gfwlist.txt".into());
        let mut new = old.clone();
        new.split_routing.gfwlist_url = Some("https://backend.example/gfwlist.txt".into());
        let conflict = merge_config(&mut draft, &old, &new);
        assert!(conflict);
        assert_eq!(
            draft.split_routing.gfwlist_url.as_deref(),
            Some("https://draft.example/gfwlist.txt"),
            "同字段冲突必须保留本地草稿"
        );

        let mut draft = old.clone();
        let mut new = old.clone();
        new.split_routing.enabled = true;
        new.split_routing.update_interval_hours = 48;
        let conflict = merge_config(&mut draft, &old, &new);
        assert!(!conflict);
        assert!(draft.split_routing.enabled);
        assert_eq!(draft.split_routing.update_interval_hours, 48);
    }

    #[cfg(test)]
    fn assert_all_tun_fields_merged(t: &proxyone_core::config::TunConfig) {
        let proxyone_core::config::TunConfig {
            enabled: _,
            tun_name: _,
            mtu: _,
            fake_ip_pool: _,
            ipv6_enabled: _,
            udp_enabled: _,
            udp_timeout: _,
            icmp_forward: _,
            fwmark: _,
            route_table: _,
            bypass_cidrs: _,
            auto_bypass_direct: _,
            drain_secs: _,
            max_sessions: _,
            tcp_timeout_secs: _,
        } = t;
    }

    #[test]
    fn merge_config_tun_enabled_does_not_conflict_with_other_tun_draft_fields() {
        use super::merge_config;
        assert_all_tun_fields_merged(&Config::default().tun);
        let old = Config::default();
        let mut draft = old.clone();
        draft.tun.udp_timeout = 75;
        draft.tun.bypass_cidrs = vec!["39.107.90.188/32".into()];
        let mut new = old.clone();
        new.tun.enabled = true;
        new.tun.max_sessions = 321;

        let conflict = merge_config(&mut draft, &old, &new);

        assert!(!conflict, "托盘只改 enabled，不能和本地其他 TUN 草稿冲突");
        assert!(draft.tun.enabled, "后端已确认的开关应更新");
        assert_eq!(draft.tun.udp_timeout, 75, "本地超时草稿必须保留");
        assert_eq!(
            draft.tun.bypass_cidrs,
            vec!["39.107.90.188/32"],
            "本地绕过地址草稿必须保留"
        );
        assert_eq!(draft.tun.max_sessions, 321, "未编辑字段应接受后端更新");
    }

    #[test]
    fn merge_config_tun_same_field_conflict_keeps_local_draft() {
        use super::merge_config;
        let old = Config::default();
        let mut draft = old.clone();
        draft.tun.bypass_cidrs = vec!["1.2.3.4/32".into()];
        let mut new = old.clone();
        new.tun.bypass_cidrs = vec!["5.6.7.8/32".into()];
        new.tun.enabled = true;

        let conflict = merge_config(&mut draft, &old, &new);

        assert!(conflict);
        assert_eq!(
            draft.tun.bypass_cidrs,
            vec!["1.2.3.4/32"],
            "同一字段两端都改时保留本地草稿"
        );
        assert!(draft.tun.enabled, "其他未冲突字段仍应更新");
    }

    #[test]
    fn save_normalization_rejects_invalid_tun_bypass_without_mutating_draft() {
        let mut cfg = Config::default();
        cfg.tun.bypass_cidrs = vec!["10.0.0.0/33".into(), "not-an-ip".into()];
        let before = cfg.tun.bypass_cidrs.clone();

        let err = normalize_tun_bypass_for_save(&mut cfg).unwrap_err();

        assert!(err.contains("绕过 TUN 地址"));
        assert_eq!(cfg.tun.bypass_cidrs, before, "非法保存不能改写草稿");
    }

    #[test]
    fn save_normalization_canonicalizes_tun_bypass_for_echo() {
        let mut cfg = Config::default();
        cfg.tun.bypass_cidrs = vec![
            " 39.107.90.188 ".into(),
            "39.107.90.188/32".into(),
            "1.2.3.4".into(),
        ];

        normalize_tun_bypass_for_save(&mut cfg).unwrap();

        assert_eq!(cfg.tun.bypass_cidrs, vec!["39.107.90.188/32", "1.2.3.4/32"]);
        #[cfg(target_os = "linux")]
        {
            let mut cfg = Config::default();
            cfg.tun.bypass_cidrs = vec![
                "10.66.0.5/24".into(),
                "10.66.0.0/24".into(),
                "10.0.0.0/8".into(),
            ];
            normalize_tun_bypass_for_save(&mut cfg).unwrap();
            assert_eq!(cfg.tun.bypass_cidrs, vec!["10.66.0.0/24", "10.0.0.0/8"]);
        }
    }

    #[test]
    fn incidental_snapshot_does_not_include_dirty_drafts() {
        let mut persisted = Config::default();
        persisted.routes.clear();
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
