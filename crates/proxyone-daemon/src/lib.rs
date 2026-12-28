//! 后台常驻 daemon：`proxyone --daemon`。Linux 由 systemd 用户服务托管；
//! Windows 作为每用户后台进程运行（无控制台窗口，由 GUI/安装脚本拉起）。
//!
//! 架构：
//! - [`DaemonCore`] 独占配置、引擎、系统代理、TUN 运行态、日志代次与更新流程；
//! - action worker 串行执行配置保存/引擎重启/更新安装等长动作；
//! - IPC server 连接线程从共享缓存 [`StateResponse`] 即时应答 `GetState` /
//!   `GetLogs` / `GetTimeline`，不因 `EngineHandle::stop()` 最长 8 秒阻塞；
//! - 广播线程向已订阅 GUI 推送 1Hz `StateEvent` 与动作后的即时状态。
//!
//! 传输层见 `proxyone_ipc::transport`：Unix socket（SO_PEERCRED 同用户校验、
//! 文件权限 0600）或 Windows 命名管道（DACL 仅当前用户 SID）。
//! 其余平台整 crate 为空（不提供 daemon）。
#![cfg(any(target_os = "linux", windows))]

use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proxyone_core::IncidentalChange;
use proxyone_core::config::{self, Config, RouteAction, RouteRule, SplitRouting};
use proxyone_core::engine::{
    EngineHandle, HealthStatus, LogEntry, Phase, RoutePlan, RuleSet, Snapshot, has_upstream,
    plan_route_with_set,
};
use proxyone_core::split::{SplitLoadReport, SplitMatcher, default_split_dir, update_split_data};
use proxyone_core::store::{self, Boot, Updated};
use proxyone_core::update;
use proxyone_ipc::transport::{LocalListener, LocalStream};
use proxyone_protocol::{
    Action, ActionOutcomeWire, ClientMessage, DaemonNoticeKind, ErrorCode, NoticeWire,
    PROTO_VERSION, ProtocolError, RuleLookupWire, RuntimeView, SaveOutcomeWire, ServerMessage,
    SplitStatusWire, StateResponse, ToastTone, UpdateStatusWire, UpdateUiWire, timeline_to_wire,
};

/// systemd 托管下更新/显式重启使用的非零退出码，`Restart=on-failure` 拉起新进程。
pub const RESTART_EXIT_CODE: i32 = 42;

static SHUTDOWN_SIGNAL: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
extern "C" fn on_shutdown_signal(_: libc::c_int) {
    SHUTDOWN_SIGNAL.store(true, Ordering::SeqCst);
}

/// Windows：主循环完成清理后置位，让控制台事件处理函数（关闭/注销时系统
/// 会等它返回）尽快放行。
#[cfg(windows)]
static SHUTDOWN_COMPLETE: AtomicBool = AtomicBool::new(false);

/// Windows 控制台事件：Ctrl+C / 关闭 / 注销 → 请求优雅退出。关闭/注销事件
/// 系统只给处理函数约 5 秒，这里最多等 4 秒让主循环完成清理。
#[cfg(windows)]
extern "system" fn on_console_event(ctrl_type: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };
    SHUTDOWN_SIGNAL.store(true, Ordering::SeqCst);
    if matches!(
        ctrl_type,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !SHUTDOWN_COMPLETE.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    1
}

#[derive(Default)]
struct LogsCache {
    epoch: u64,
    entries: Vec<LogEntry>,
}

struct UpdateRuntime {
    status: UpdateStatusWire,
    release: Option<update::Release>,
    progress: Arc<update::Progress>,
}

impl Default for UpdateRuntime {
    fn default() -> Self {
        Self {
            status: UpdateStatusWire::default(),
            release: None,
            progress: Arc::new(update::Progress::default()),
        }
    }
}

impl UpdateRuntime {
    fn wire(&self) -> UpdateStatusWire {
        let mut s = self.status.clone();
        s.downloaded = self.progress.downloaded.load(Ordering::Relaxed);
        s.total = self.progress.total.load(Ordering::Relaxed);
        s
    }
}

/// 自动分流运行状态：共享快照 + 协议状态 + 更新节流。
struct SplitRuntime {
    matcher: Arc<SplitMatcher>,
    status: SplitStatusWire,
    last_attempt_instant: Option<Instant>,
}

impl SplitRuntime {
    fn new() -> Self {
        Self {
            matcher: Arc::new(SplitMatcher::new()),
            status: SplitStatusWire::default(),
            last_attempt_instant: None,
        }
    }
}

struct Subscriber {
    id: u64,
    writer: Arc<Mutex<LocalStream>>,
}

/// 共享状态缓存：各字段按变化频率独立复用，GetState 只在锁内 clone Arc。
struct CachedState {
    initialized: bool,
    runtime_view: Arc<RuntimeView>,
    config: Arc<Config>,
    rule_set: Arc<RuleSet>,
    cfg_path: Arc<str>,
    warnings: Arc<Vec<String>>,
    notices: Arc<Vec<NoticeWire>>,
    config_revision: u64,
    log_epoch: u64,
}

impl CachedState {
    fn new(daemon_instance: u64, db_path: &Path) -> Self {
        let snapshot = Snapshot {
            phase: Phase::Stopped,
            listen: String::new(),
            error: None,
            upstreams: Vec::new(),
            active: None,
            logs: Vec::new(),
            pool: Default::default(),
            rules: Vec::new(),
            testing_all: false,
        };
        let view = RuntimeView {
            proto_version: PROTO_VERSION,
            daemon_version: update::CURRENT_VERSION.into(),
            daemon_instance,
            config_revision: 0,
            log_epoch: 1,
            snapshot,
            sysproxy_on: false,
            sysproxy_active: false,
            tun_cap: false,
            tun_cap_disk: false,
            autostart: false,
            update: UpdateStatusWire::default(),
            split: SplitStatusWire::default(),
        };
        Self {
            initialized: false,
            runtime_view: Arc::new(view),
            config: Arc::new(Config::default()),
            rule_set: Arc::new(RuleSet::new(Vec::new())),
            cfg_path: Arc::from(db_path.to_string_lossy().into_owned()),
            warnings: Arc::new(Vec::new()),
            notices: Arc::new(Vec::new()),
            config_revision: 0,
            log_epoch: 1,
        }
    }
}

struct Shared {
    daemon_instance: u64,
    cache: Mutex<CachedState>,
    logs_cache: Mutex<LogsCache>,
    timeline: Mutex<Vec<Vec<proxyone_protocol::TimelineCellWire>>>,
    subscribers: Mutex<Vec<Subscriber>>,
    update: Mutex<UpdateRuntime>,
    split: Mutex<SplitRuntime>,
    state_dirty: AtomicBool,
    exit_requested: AtomicBool,
    exit_code: AtomicI32,
    shutdown_requested: AtomicBool,
    next_sub_id: AtomicU64,
}

impl Shared {
    fn new(daemon_instance: u64, db_path: &Path) -> Self {
        Self {
            daemon_instance,
            cache: Mutex::new(CachedState::new(daemon_instance, db_path)),
            logs_cache: Mutex::new(LogsCache::default()),
            timeline: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Vec::new()),
            update: Mutex::new(UpdateRuntime::default()),
            split: Mutex::new(SplitRuntime::new()),
            state_dirty: AtomicBool::new(false),
            exit_requested: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            shutdown_requested: AtomicBool::new(false),
            next_sub_id: AtomicU64::new(1),
        }
    }

    fn split_matcher(&self) -> Arc<SplitMatcher> {
        self.split.lock().unwrap().matcher.clone()
    }

    /// 把加载/更新报告写入共享状态；不修改 `updating` 以外的更新控制字段。
    fn set_split_report(
        &self,
        cfg: &SplitRouting,
        report: &SplitLoadReport,
        updating: bool,
        last_error: Option<String>,
    ) {
        let mut rt = self.split.lock().unwrap();
        rt.status.enabled = cfg.enabled;
        rt.status.auto_update = cfg.auto_update;
        rt.status.updating = updating;
        rt.status.gfwlist_loaded = report.gfwlist_loaded;
        rt.status.geosite_loaded = report.geosite_loaded;
        rt.status.geoip_loaded = report.geoip_loaded;
        rt.status.gfwlist_entries = report.gfwlist_entries;
        rt.status.geosite_entries = report.geosite_entries;
        rt.status.data_version = report.data_version;
        rt.status.last_update = report.last_update;
        rt.status.last_error = last_error;
    }

    fn mark_dirty(&self) {
        self.state_dirty.store(true, Ordering::SeqCst);
    }

    fn set_exit(&self, code: i32) {
        self.exit_code.store(code, Ordering::SeqCst);
        self.exit_requested.store(true, Ordering::SeqCst);
    }

    fn broadcast(&self, msg: ServerMessage) {
        if self.subscribers.lock().unwrap().is_empty() {
            return;
        }
        let Ok(mut line) = serde_json::to_string(&msg) else {
            return;
        };
        line.push('\n');
        let targets: Vec<(u64, Arc<Mutex<LocalStream>>)> = self
            .subscribers
            .lock()
            .unwrap()
            .iter()
            .map(|s| (s.id, s.writer.clone()))
            .collect();
        let mut failed = Vec::new();
        for (id, w) in targets {
            if !write_line(&w, &line) {
                failed.push(id);
            }
        }
        if !failed.is_empty() {
            self.subscribers
                .lock()
                .unwrap()
                .retain(|s| !failed.contains(&s.id));
        }
    }
}

fn write_line(writer: &Arc<Mutex<LocalStream>>, line: &str) -> bool {
    let Ok(mut w) = writer.lock() else {
        return false;
    };
    w.write_all(line.as_bytes()).and_then(|_| w.flush()).is_ok()
}

fn send_msg(writer: &Arc<Mutex<LocalStream>>, msg: &ServerMessage) -> bool {
    let Ok(mut line) = serde_json::to_string(msg) else {
        return false;
    };
    line.push('\n');
    write_line(writer, &line)
}

// ---------- 缓存/签名 ----------

#[derive(PartialEq, Eq)]
struct ViewSig {
    phase: Phase,
    error: Option<String>,
    active: Option<String>,
    pool_job_seq: u64,
    pool_busy: bool,
    update: UpdateStatusWire,
    split: SplitStatusWire,
    sysproxy_on: bool,
    sysproxy_active: bool,
    tun_cap: bool,
    tun_cap_disk: bool,
    autostart: bool,
    config_revision: u64,
    log_epoch: u64,
    /// 各上游的 `(健康状态, 延迟, 测试中, 上次探测失败, 已停用)`：变了就立刻推，
    /// 不等 1 Hz 的定时刷新——点「测试全部」后界面要马上看到测试中 / 结果。
    upstreams: Vec<(HealthStatus, Option<u64>, bool, bool, bool)>,
}

fn overlap_len(old: &[LogEntry], new: &[LogEntry]) -> usize {
    let max = old.len().min(new.len());
    for k in (1..=max).rev() {
        if old[old.len() - k..] == new[..k] {
            return k;
        }
    }
    0
}

/// `RuleLookup` 的答复：这个域名命中哪条规则、引擎运行时会走哪条线路。
/// 没有规则命中时，`action` 是引擎实际会走的线路（没有上游 → 直连，否则上游链）。
///
/// `live_upstream`：引擎运行中「是否还有启用的上游」（临时停用不写回配置，得看运行时状态）；
/// `None` 或引擎没在运行时按配置本身判断。
fn rule_lookup(
    cfg: &Config,
    rules: &RuleSet,
    split: Option<&SplitMatcher>,
    live_upstream: Option<bool>,
    host: &str,
    port: u16,
    engine_running: bool,
) -> RuleLookupWire {
    let has_upstream = live_upstream.unwrap_or_else(|| has_upstream(cfg));
    let (rule, action, source, detail) =
        match plan_route_with_set(rules, cfg, split, has_upstream, host, port) {
            RoutePlan::Rule { index, action } => {
                (Some(index), action, Some("manual".to_string()), None)
            }
            RoutePlan::DirectWithoutRule => (
                None,
                RouteAction::Direct,
                Some("no_upstream".to_string()),
                None,
            ),
            RoutePlan::Chain => (None, RouteAction::Proxy, Some("default".to_string()), None),
            RoutePlan::Split {
                action,
                source,
                detail,
            } => (None, action, Some(source.key().to_string()), detail),
        };
    RuleLookupWire {
        rule,
        action,
        engine_running,
        source,
        detail,
    }
}

/// 把一次命令的错误包成给客户端的回复。
fn error_reply(id: u64, error: ProtocolError) -> (ServerMessage, Option<i32>) {
    (ServerMessage::Error { id, error }, None)
}

/// 一行请求不是本版本认识的 `ClientMessage` 时，回给客户端的 `(id, 说明)`。
///
/// 尽量带回请求自己的 `id`：新版本客户端把新请求发给旧版本后台时能立刻拿到答复，
/// 而不是等到超时。区分「合法 JSON 但不认识的请求类型」与「根本不是合法请求」。
fn describe_unreadable_request(line: &str, err: &serde_json::Error) -> (u64, String) {
    let parsed = serde_json::from_str::<serde_json::Value>(line).ok();
    let id = parsed
        .as_ref()
        .and_then(|v| v.get("id").and_then(serde_json::Value::as_u64))
        .unwrap_or(0);
    let message = match parsed {
        Some(v) if v.is_object() => "不支持的请求类型（后台服务版本过旧）".to_string(),
        _ => format!("请求 JSON 无法解析: {err}"),
    };
    (id, message)
}

// ---------- DaemonCore ----------

pub struct DaemonCore {
    engine: EngineHandle,
    config: Config,
    db_path: PathBuf,
    /// 配置库；`None` 表示不可用（见 [`store::STORE_UNAVAILABLE_HINT`]），此时保存一律失败。
    store: Option<store::Store>,
    /// 界面要展示的提示（库里的 + 库不可写时由内存保管的）。
    notices_cache: Vec<NoticeWire>,
    /// 库不可用或只读时，提示只能留在内存里；id 用负数，不与库里的冲突。
    mem_notices: Vec<(i64, String)>,
    warnings: Vec<String>,
    config_revision: u64,
    log_epoch: u64,
    logs_tracker: Vec<LogEntry>,
    log_seq: u64,
    logs_pending_reset: bool,
    last_logs_revision: u64,
    sysproxy_on: bool,
    autostart: bool,
    tun_cap: bool,
    tun_cap_disk: bool,
    exe_path: PathBuf,
    is_systemd: bool,
    skip_exit_cleanup: bool,
    last_sysproxy_sync: Option<Instant>,
    last_misc_refresh: Option<Instant>,
    last_timeline_flush: Option<Instant>,
    auto_check_spawned: bool,
    last_sig: Option<ViewSig>,
    last_update_wire: Option<UpdateStatusWire>,
}

/// 保存前的纯配置规范化：非法输入以 `InvalidConfig` 拒绝，合法输入得到
/// 持久化前应使用的规范形态。独立出来便于不启动真实 daemon/引擎测试错误映射。
fn normalize_config_for_save(mut cfg: Config) -> Result<Config, ProtocolError> {
    cfg.split_routing = config::validate_split_routing(&cfg.split_routing)
        .map_err(|m| ProtocolError::new(ErrorCode::InvalidConfig, m))?;
    cfg.tun.bypass_cidrs = config::normalize_tun_bypass_cidrs(&cfg.tun.bypass_cidrs)
        .map_err(|m| ProtocolError::new(ErrorCode::InvalidConfig, m))?;
    Ok(cfg)
}

impl DaemonCore {
    fn new(boot: Boot, is_systemd: bool, exe_path: PathBuf, shared: &Shared) -> Self {
        let Boot {
            store,
            db_path,
            config: cfg,
            revision,
            log,
            warnings,
            pending_notices,
        } = boot;
        for line in log.iter().chain(pending_notices.iter()) {
            eprintln!("[提示] {line}");
        }
        let mem_notices: Vec<(i64, String)> = pending_notices
            .iter()
            .enumerate()
            .map(|(i, text)| (-(i as i64 + 1), text.clone()))
            .collect();
        let mut store = store;
        let notices_cache = Self::collect_notices(store.as_mut(), &mem_notices);
        // 落库的提示也要进后台日志：界面还没连上时，日志是唯一能看到它的地方。
        for notice in notices_cache.iter().filter(|notice| notice.id > 0) {
            eprintln!("[提示] {}", notice.text);
        }
        proxyone_core::platform::sysproxy::restore_pending(&cfg.general.listen);
        proxyone_core::platform::autostart::remove_legacy();
        if proxyone_core::platform::autostart::is_enabled()
            && proxyone_core::platform::autostart::stale()
        {
            let _ = proxyone_core::platform::autostart::set_enabled(true);
        }
        update::cleanup_stale();
        let _ = update::take_version_change();
        let tun_cap = proxyone_core::platform::tun_embed::has_cap_net_admin();
        let tun_cap_disk = proxyone_core::platform::tun_auth::file_has_tun_cap(&exe_path);
        let autostart = proxyone_core::platform::autostart::is_enabled();
        let sysproxy_on = cfg.general.sysproxy;
        let split_matcher = shared.split_matcher();
        let split_report = split_matcher.reload(&cfg.split_routing);
        shared.set_split_report(&cfg.split_routing, &split_report, false, None);
        let mut core = Self {
            engine: EngineHandle::new_with_split(&cfg, split_matcher),
            config: cfg,
            db_path,
            store,
            notices_cache,
            mem_notices,
            warnings,
            config_revision: revision,
            log_epoch: 1,
            logs_tracker: Vec::new(),
            log_seq: 0,
            logs_pending_reset: true,
            last_logs_revision: 0,
            sysproxy_on,
            autostart,
            tun_cap,
            tun_cap_disk,
            exe_path,
            is_systemd,
            skip_exit_cleanup: false,
            last_sysproxy_sync: None,
            last_misc_refresh: None,
            last_timeline_flush: None,
            auto_check_spawned: false,
            last_sig: None,
            last_update_wire: None,
        };
        core.engine.start(core.config.clone());
        core
    }

    fn bump_log_epoch(&mut self) {
        self.log_epoch += 1;
        self.logs_pending_reset = true;
    }

    fn cleanup(&mut self) {
        if self.skip_exit_cleanup {
            return;
        }
        self.skip_exit_cleanup = true;
        if let Err(e) = proxyone_core::platform::sysproxy::disable(&self.config.general.listen) {
            eprintln!("[WARN] 退出恢复系统代理失败: {e:#}");
        }
        self.engine.stop();
    }

    fn db_path_string(&self) -> String {
        self.db_path.to_string_lossy().into_owned()
    }

    fn update_gateway(&self) -> Option<String> {
        if self.engine.is_running() {
            self.config
                .general
                .listen
                .rsplit_once(':')
                .map(|(_, port)| format!("127.0.0.1:{port}"))
        } else {
            None
        }
    }

    fn broadcast_config_changed(&self, shared: &Shared) {
        shared.broadcast(ServerMessage::ConfigChanged {
            revision: self.config_revision,
            config: self.config.clone(),
            cfg_path: self.db_path_string(),
            warnings: self.warnings.clone(),
        });
    }

    /// 取可写的配置库；不可用时给出用户看得懂的原因。
    fn writable_store(&mut self) -> Result<&mut store::Store, ProtocolError> {
        let st = self
            .store
            .as_mut()
            .ok_or_else(|| ProtocolError::failed(store::STORE_UNAVAILABLE_HINT))?;
        if !st.is_writable() {
            return Err(ProtocolError::failed(store::READ_ONLY_HINT));
        }
        Ok(st)
    }

    /// 把一份新配置整体写入配置库；落盘后更新内存并广播 ConfigChanged，
    /// `restart` 为 true 且引擎运行中时让引擎应用新配置（只有规则变了就热更新，否则重启）。
    fn commit_config(
        &mut self,
        shared: &Shared,
        new_cfg: Config,
        restart: bool,
    ) -> Result<SaveOutcomeWire, ProtocolError> {
        let base = self.config_revision;
        let revision = self
            .writable_store()?
            .replace_all(&new_cfg, Some(base))
            .map_err(|e| ProtocolError::failed(format!("保存配置失败: {e}")))?;
        Ok(self.apply_config_change(shared, new_cfg, revision, restart, Vec::new()))
    }

    /// 配置已经落盘：切换内存里的配置、更新版本号并广播；需要时让运行中的引擎应用新配置。
    /// 返回应用结果，回给发起保存的一方。
    fn apply_config_change(
        &mut self,
        shared: &Shared,
        new_cfg: Config,
        revision: u64,
        restart: bool,
        warnings: Vec<String>,
    ) -> SaveOutcomeWire {
        let old = std::mem::replace(&mut self.config, new_cfg);
        self.warnings = warnings;
        self.config_revision = revision;
        if old.split_routing != self.config.split_routing {
            let report = self.engine.reload_split(&self.config);
            let mut last_error = None;
            if self.config.split_routing.enabled
                && !report.any_loaded()
                && !report.messages.is_empty()
            {
                last_error = Some(report.messages.join("；"));
            }
            shared.set_split_report(&self.config.split_routing, &report, false, last_error);
        }
        self.broadcast_config_changed(shared);
        let (restarted, applied_live) = self.engine.apply_config(&old, &self.config, restart);
        if restarted {
            self.bump_log_epoch();
        }
        SaveOutcomeWire {
            restarted,
            applied_live,
            revision,
        }
    }

    fn save_config(
        &mut self,
        shared: &Shared,
        base_revision: u64,
        cfg: &Config,
        restart_if_running: bool,
    ) -> Result<SaveOutcomeWire, ProtocolError> {
        proxyone_core::util::validate_listen(&cfg.general.listen)
            .map_err(|m| ProtocolError::new(ErrorCode::InvalidConfig, m))?;
        if base_revision != self.config_revision {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                format!(
                    "配置已被其他操作修改（当前版本 {}，请求基于 {}），请重新加载后重试",
                    self.config_revision, base_revision
                ),
            ));
        }
        let cfg = normalize_config_for_save(cfg.clone())?;
        self.commit_config(shared, cfg, restart_if_running)
    }

    fn persist_incidental(
        &mut self,
        shared: &Shared,
        change: &IncidentalChange,
        restart: bool,
    ) -> Result<SaveOutcomeWire, ProtocolError> {
        let mut cfg = self.config.clone();
        change.apply_to(&mut cfg);
        self.commit_config(shared, cfg, restart)
    }

    /// 规则表已经在配置库里改好：切换内存里的规则表、更新版本号并广播；
    /// 规则确实变了且引擎运行中时即时生效，不重启。
    fn apply_rules(
        &mut self,
        shared: &Shared,
        rules: Vec<RouteRule>,
        revision: u64,
    ) -> SaveOutcomeWire {
        let mut cfg = self.config.clone();
        cfg.routes = rules;
        let changed = cfg.routes != self.config.routes;
        self.apply_config_change(shared, cfg, revision, changed, Vec::new())
    }

    /// 在一个写事务里改规则表（`edit` 拿到的版本不符、序号越界都会整体回滚），
    /// 成功后生效并回 `RuleChanged`。
    fn rule_command(
        &mut self,
        shared: &Shared,
        id: u64,
        edit: impl FnOnce(&mut store::Store) -> Result<Updated, store::StoreError>,
    ) -> (ServerMessage, Option<i32>) {
        let updated = match self.writable_store() {
            Ok(st) => edit(st),
            Err(error) => return error_reply(id, error),
        };
        let updated = match updated {
            Ok(updated) => updated,
            Err(store::StoreError::Conflict { expected, actual }) => {
                return error_reply(
                    id,
                    ProtocolError::new(
                        ErrorCode::Conflict,
                        format!(
                            "配置已被其他操作修改（当前版本 {actual}，请求基于 {expected}），请重新读取后重试"
                        ),
                    ),
                );
            }
            Err(store::StoreError::NoRule { index, len }) => {
                return error_reply(
                    id,
                    ProtocolError::new(
                        ErrorCode::NotFound,
                        format!("规则不存在（序号 {index}，当前共 {len} 条），请重新读取后重试"),
                    ),
                );
            }
            Err(e) => {
                return error_reply(id, ProtocolError::failed(format!("保存规则失败: {e}")));
            }
        };
        let outcome = self.apply_rules(shared, updated.rules.clone(), updated.revision);
        (
            ServerMessage::RuleChanged {
                id,
                rules: updated.rules,
                outcome,
            },
            None,
        )
    }

    /// 导入一份 TOML：先给配置库做一致性备份，再整体替换，然后与「保存并应用」走同一条生效路径。
    /// 文件读不了或有语法错误时什么都不改。
    fn import_config(
        &mut self,
        shared: &Shared,
        source: &Path,
    ) -> Result<(SaveOutcomeWire, Vec<String>, Option<PathBuf>), ProtocolError> {
        let parsed = store::read_toml_file(source).map_err(|e| {
            ProtocolError::new(
                ErrorCode::InvalidConfig,
                format!(
                    "没有导入，什么都没改：{} {}",
                    source.display(),
                    store::describe_load_error(&e)
                ),
            )
        })?;
        proxyone_core::util::validate_listen(&parsed.config.general.listen)
            .map_err(|m| ProtocolError::new(ErrorCode::InvalidConfig, format!("没有导入：{m}")))?;
        let backup = config::backup_path(&self.db_path);
        let st = self.writable_store()?;
        st.backup_to(&backup).map_err(|e| {
            ProtocolError::failed(format!("没有导入，什么都没改：备份配置数据库失败：{e}"))
        })?;
        store::import_parsed(st, source, &parsed)
            .map_err(|e| ProtocolError::failed(format!("导入失败: {e}")))?;
        let loaded = st
            .load()
            .map_err(|e| ProtocolError::failed(format!("导入后读取配置失败: {e}")))?;
        let warnings = parsed.warnings;
        let changed = loaded.config != self.config;
        let outcome = self.apply_config_change(
            shared,
            loaded.config,
            loaded.revision,
            changed,
            warnings.clone(),
        );
        Ok((outcome, warnings, Some(backup)))
    }

    /// 客户端确认已经看过这些提示。
    fn ack_notices(&mut self, ids: Vec<i64>) {
        match self.store.as_mut() {
            Some(st) if st.is_writable() => {
                if let Err(e) = st.ack_notices(&ids) {
                    eprintln!("[WARN] 确认提示失败: {e}");
                }
            }
            _ => {}
        }
        self.mem_notices.retain(|(id, _)| !ids.contains(id));
        self.notices_cache = Self::collect_notices(self.store.as_mut(), &self.mem_notices);
    }

    /// 汇总界面要展示的提示：库里的，加上库不可写时由内存保管的。
    fn collect_notices(store: Option<&mut store::Store>, mem: &[(i64, String)]) -> Vec<NoticeWire> {
        let mut out = Vec::new();
        if let Some(st) = store
            && let Ok(list) = st.notices()
        {
            out.extend(list.into_iter().map(|n| NoticeWire {
                id: n.id,
                text: n.text,
            }));
        }
        out.extend(mem.iter().map(|(id, text)| NoticeWire {
            id: *id,
            text: text.clone(),
        }));
        out
    }

    fn sync_sysproxy(&mut self, shared: &Shared) {
        let listen = self.config.general.listen.clone();
        let desired = self.sysproxy_on && self.engine.is_running();
        match (
            desired,
            proxyone_core::platform::sysproxy::is_active(&listen),
        ) {
            (true, false) => {
                if proxyone_core::platform::sysproxy::has_snapshot() {
                    self.sysproxy_on = false;
                    let mut cfg = self.config.clone();
                    cfg.general.sysproxy = false;
                    if self.commit_config(shared, cfg, false).is_ok() {
                        shared.broadcast(ServerMessage::Toast {
                            tone: ToastTone::Warn,
                            message: "系统代理已被其他程序接管，已自动关闭系统代理开关".into(),
                        });
                    }
                } else if let Err(e) = proxyone_core::platform::sysproxy::enable(&listen) {
                    shared.broadcast(ServerMessage::Toast {
                        tone: ToastTone::Error,
                        message: format!("开启系统代理失败: {e:#}"),
                    });
                }
            }
            (false, true) => {
                if let Err(e) = proxyone_core::platform::sysproxy::disable(&listen) {
                    shared.broadcast(ServerMessage::Toast {
                        tone: ToastTone::Error,
                        message: format!("恢复系统代理失败: {e:#}"),
                    });
                }
            }
            _ => {}
        }
    }

    fn periodic(&mut self, shared: &Arc<Shared>) {
        let now = Instant::now();
        if self
            .last_misc_refresh
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.last_misc_refresh = Some(now);
            self.tun_cap = proxyone_core::platform::tun_embed::has_cap_net_admin();
            self.tun_cap_disk = proxyone_core::platform::tun_auth::file_has_tun_cap(&self.exe_path);
            self.autostart = proxyone_core::platform::autostart::is_enabled();
        }
        if self
            .last_sysproxy_sync
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.last_sysproxy_sync = Some(now);
            self.sync_sysproxy(shared);
        }
        if !self.auto_check_spawned && self.config.update.auto_check && update::should_auto_check()
        {
            self.auto_check_spawned = true;
            let _ = self.start_update_check(shared, false);
        }
        self.maybe_start_split_update(shared);
    }

    fn split_update_due(&self, shared: &Shared) -> bool {
        let cfg = &self.config.split_routing;
        if !cfg.enabled {
            return false;
        }
        let rt = shared.split.lock().unwrap();
        if rt.status.updating {
            return false;
        }
        // 失败后至少间隔 60 秒再自动重试，避免每个周期重复下载。
        if let Some(t) = rt.last_attempt_instant
            && t.elapsed() < Duration::from_secs(60)
        {
            return false;
        }
        let missing =
            !rt.status.gfwlist_loaded || !rt.status.geosite_loaded || !rt.status.geoip_loaded;
        if missing {
            return true;
        }
        if !cfg.auto_update {
            return false;
        }
        match rt.status.last_update {
            None => true,
            Some(ts) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                now.saturating_sub(ts) >= cfg.update_interval_hours.saturating_mul(3600)
            }
        }
    }

    fn maybe_start_split_update(&self, shared: &Arc<Shared>) {
        if !self.split_update_due(shared) {
            return;
        }
        if let Err(e) = self.start_split_update(shared, false) {
            eprintln!("[WARN] 自动分流自动更新未启动: {}", e.message);
        }
    }

    fn start_split_update(&self, shared: &Arc<Shared>, manual: bool) -> Result<(), ProtocolError> {
        {
            let mut rt = shared.split.lock().unwrap();
            if rt.status.updating {
                return Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "自动分流数据正在更新中",
                ));
            }
            if !self.config.split_routing.enabled && !manual {
                return Err(ProtocolError::failed("自动分流未启用"));
            }
            rt.status.updating = true;
            rt.status.last_error = None;
            rt.status.last_attempt = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs());
            rt.last_attempt_instant = Some(Instant::now());
        }
        shared.mark_dirty();
        let cfg = self.config.split_routing.clone();
        let gateway = self.update_gateway();
        let shared2 = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("proxyone-split-update".into())
            .spawn(move || {
                let dir = default_split_dir().unwrap_or_else(|| PathBuf::from(".").join("split"));
                let result = update_split_data(&cfg, gateway.as_deref(), &dir);
                match result {
                    Ok(_report) => {
                        let matcher = shared2.split_matcher();
                        let loaded = proxyone_core::split::load_rules_from_dir(&dir, true);
                        matcher.replace(loaded);
                        let report = matcher.snapshot().report.clone();
                        {
                            let mut rt = shared2.split.lock().unwrap();
                            rt.status.updating = false;
                            rt.status.last_error = None;
                            rt.status.gfwlist_loaded = report.gfwlist_loaded;
                            rt.status.geosite_loaded = report.geosite_loaded;
                            rt.status.geoip_loaded = report.geoip_loaded;
                            rt.status.gfwlist_entries = report.gfwlist_entries;
                            rt.status.geosite_entries = report.geosite_entries;
                            rt.status.data_version = report.data_version;
                            rt.status.last_update = report.last_update;
                        }
                        shared2.mark_dirty();
                        shared2.broadcast(ServerMessage::Toast {
                            tone: ToastTone::Ok,
                            message: "自动分流数据已更新".into(),
                        });
                    }
                    Err(err) => {
                        {
                            let mut rt = shared2.split.lock().unwrap();
                            rt.status.updating = false;
                            rt.status.last_error = Some(err.clone());
                        }
                        shared2.mark_dirty();
                        shared2.broadcast(ServerMessage::Toast {
                            tone: ToastTone::Error,
                            message: format!("自动分流数据更新失败: {err}"),
                        });
                    }
                }
            });
        if let Err(e) = spawned {
            let mut rt = shared.split.lock().unwrap();
            rt.status.updating = false;
            rt.status.last_error = Some(format!("启动更新线程失败: {e}"));
            return Err(ProtocolError::failed(format!("启动更新线程失败: {e}")));
        }
        Ok(())
    }

    fn sync_logs(&mut self, shared: &Shared, current: &[LogEntry]) {
        let mut cache = shared.logs_cache.lock().unwrap();
        if self.logs_pending_reset {
            cache.epoch = self.log_epoch;
            cache.entries = current.to_vec();
            self.logs_tracker = current.to_vec();
            self.log_seq = 0;
            drop(cache);
            shared.broadcast(ServerMessage::LogReset {
                epoch: self.log_epoch,
            });
            self.logs_pending_reset = false;
            return;
        }
        if current == self.logs_tracker.as_slice() {
            cache.epoch = self.log_epoch;
            cache.entries = current.to_vec();
            return;
        }
        let k = overlap_len(&self.logs_tracker, current);
        if k == 0 {
            cache.epoch = self.log_epoch;
            cache.entries = current.to_vec();
            self.logs_tracker = current.to_vec();
            drop(cache);
            shared.broadcast(ServerMessage::LogReset {
                epoch: self.log_epoch,
            });
            return;
        }
        let entries = current[k..].to_vec();
        if !entries.is_empty() {
            self.log_seq += entries.len() as u64;
            let first_seq = self.log_seq - entries.len() as u64 + 1;
            cache.epoch = self.log_epoch;
            cache.entries = current.to_vec();
            self.logs_tracker = current.to_vec();
            drop(cache);
            shared.broadcast(ServerMessage::LogDelta {
                epoch: self.log_epoch,
                seq: first_seq,
                entries,
            });
        } else {
            cache.entries = current.to_vec();
            self.logs_tracker = current.to_vec();
        }
    }

    fn flush(&mut self, shared: &Shared, force_dirty: bool) {
        let now = Instant::now();
        let mut snapshot = self.engine.snapshot_without_logs();
        // 日志仅在 revision 变化或强制重置时复制并同步，空闲 flush 不再克隆日志环。
        let logs = if self.logs_pending_reset {
            let (revision, entries) = self.engine.logs_snapshot();
            self.last_logs_revision = revision;
            Some(entries)
        } else {
            self.engine
                .logs_snapshot_if_changed(self.last_logs_revision)
                .map(|(revision, entries)| {
                    self.last_logs_revision = revision;
                    entries
                })
        };
        if let Some(current_logs) = logs {
            self.sync_logs(shared, &current_logs);
        }

        let timeline_due = self
            .last_timeline_flush
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1));
        if timeline_due {
            self.last_timeline_flush = Some(now);
            let wire = timeline_to_wire(self.engine.timeline_snapshot());
            *shared.timeline.lock().unwrap() = wire;
        }

        snapshot.logs.clear();
        let update_wire = shared.update.lock().unwrap().wire();
        if self.last_update_wire.as_ref() != Some(&update_wire) {
            self.last_update_wire = Some(update_wire.clone());
            shared.broadcast(ServerMessage::UpdateProgress {
                update: update_wire.clone(),
            });
        }
        let split_wire = shared.split.lock().unwrap().status.clone();
        let sysproxy_active =
            proxyone_core::platform::sysproxy::is_active(&self.config.general.listen);
        let upstreams = snapshot
            .upstreams
            .iter()
            .map(|u| {
                (
                    u.status,
                    u.latency_ms,
                    u.testing,
                    u.last_check_failed,
                    u.disabled,
                )
            })
            .collect();
        let sig = ViewSig {
            phase: snapshot.phase,
            error: snapshot.error.clone(),
            active: snapshot.active.clone(),
            pool_job_seq: snapshot.pool.job_seq,
            pool_busy: snapshot.pool.busy,
            update: update_wire.clone(),
            split: split_wire.clone(),
            sysproxy_on: self.sysproxy_on,
            sysproxy_active,
            tun_cap: self.tun_cap,
            tun_cap_disk: self.tun_cap_disk,
            autostart: self.autostart,
            config_revision: self.config_revision,
            log_epoch: self.log_epoch,
            upstreams,
        };
        let dirty = force_dirty || self.last_sig.as_ref() != Some(&sig);
        self.last_sig = Some(sig);

        let view = RuntimeView {
            proto_version: PROTO_VERSION,
            daemon_version: update::CURRENT_VERSION.into(),
            daemon_instance: shared.daemon_instance,
            config_revision: self.config_revision,
            log_epoch: self.log_epoch,
            snapshot,
            sysproxy_on: self.sysproxy_on,
            sysproxy_active,
            tun_cap: self.tun_cap,
            tun_cap_disk: self.tun_cap_disk,
            autostart: self.autostart,
            update: update_wire,
            split: split_wire,
        };
        let cfg_path = self.db_path_string();
        {
            let mut cache = shared.cache.lock().unwrap();
            let first = !cache.initialized;
            cache.runtime_view = Arc::new(view);
            if first || cache.config_revision != self.config_revision {
                cache.config = Arc::new(self.config.clone());
                cache.rule_set = Arc::new(RuleSet::new(self.config.routes.clone()));
            }
            cache.config_revision = self.config_revision;
            if first || cache.warnings.as_slice() != self.warnings.as_slice() {
                cache.warnings = Arc::new(self.warnings.clone());
            }
            if first || cache.notices.as_slice() != self.notices_cache.as_slice() {
                cache.notices = Arc::new(self.notices_cache.clone());
            }
            if first || cache.cfg_path.as_ref() != cfg_path {
                cache.cfg_path = Arc::from(cfg_path);
            }
            cache.log_epoch = self.log_epoch;
            cache.initialized = true;
        }
        if dirty {
            shared.mark_dirty();
        }
    }

    // ---------- 更新流程 ----------

    fn start_update_check(
        &mut self,
        shared: &Arc<Shared>,
        manual: bool,
    ) -> Result<(), ProtocolError> {
        {
            let mut u = shared.update.lock().unwrap();
            if matches!(
                u.status.state,
                UpdateUiWire::Checking | UpdateUiWire::Downloading
            ) {
                return Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "已有更新检查或下载正在进行",
                ));
            }
            u.status.state = UpdateUiWire::Checking;
            u.status.downloaded = 0;
            u.status.total = 0;
        }
        shared.mark_dirty();
        let gateway = self.update_gateway();
        let shared2 = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("proxyone-update-check".into())
            .spawn(move || {
                let res = update::latest_release(gateway.as_deref())
                    .map(|opt| opt.filter(|r| update::is_newer(&r.tag)));
                if res.is_ok() {
                    update::mark_checked();
                }
                match res {
                    Ok(Some(rel)) => {
                        let tag = rel.tag.clone();
                        {
                            let mut u = shared2.update.lock().unwrap();
                            u.release = Some(rel);
                            u.status.state = UpdateUiWire::Idle;
                            u.status.pending_tag = Some(tag.clone());
                            u.status.downloaded = 0;
                            u.status.total = 0;
                        }
                        shared2.broadcast(ServerMessage::Toast {
                            tone: ToastTone::Ok,
                            message: format!("发现新版本 {tag}，可在设置页更新"),
                        });
                    }
                    Ok(None) => {
                        {
                            let mut u = shared2.update.lock().unwrap();
                            u.status.state = UpdateUiWire::Idle;
                            u.release = None;
                            u.status.pending_tag = None;
                            u.status.downloaded = 0;
                            u.status.total = 0;
                        }
                        if manual {
                            shared2.broadcast(ServerMessage::Toast {
                                tone: ToastTone::Ok,
                                message: format!("已是最新版本 v{}", update::CURRENT_VERSION),
                            });
                        }
                    }
                    Err(e) => {
                        {
                            let mut u = shared2.update.lock().unwrap();
                            u.status.state = UpdateUiWire::Idle;
                        }
                        if manual {
                            shared2.broadcast(ServerMessage::Toast {
                                tone: ToastTone::Warn,
                                message: format!("检查更新失败: {e:#}"),
                            });
                        }
                    }
                }
                shared2.mark_dirty();
            });
        if let Err(e) = spawned {
            let mut u = shared.update.lock().unwrap();
            u.status.state = UpdateUiWire::Idle;
            return Err(ProtocolError::failed(format!("无法启动检查线程: {e}")));
        }
        Ok(())
    }

    fn start_update_download(&mut self, shared: &Arc<Shared>) -> Result<(), ProtocolError> {
        let rel = {
            let mut u = shared.update.lock().unwrap();
            if matches!(
                u.status.state,
                UpdateUiWire::Checking | UpdateUiWire::Downloading
            ) {
                return Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "已有更新检查或下载正在进行",
                ));
            }
            let Some(rel) = u.release.clone() else {
                return Err(ProtocolError::new(
                    ErrorCode::NotFound,
                    "没有待下载的更新，请先检查更新",
                ));
            };
            u.status.state = UpdateUiWire::Downloading;
            u.status.pending_tag = Some(rel.tag.clone());
            u.status.downloaded = 0;
            u.status.total = rel.size;
            u.progress.downloaded.store(0, Ordering::Relaxed);
            u.progress.total.store(rel.size, Ordering::Relaxed);
            rel
        };
        shared.mark_dirty();
        let gateway = self.update_gateway();
        let shared2 = shared.clone();
        let progress = shared.update.lock().unwrap().progress.clone();
        let tag_for_thread = rel.tag.clone();
        let spawned = std::thread::Builder::new()
            .name("proxyone-update-dl".into())
            .spawn(move || {
                let result = if let Some(g) = &gateway {
                    update::download(Some(g), &rel, &progress).or_else(|e| {
                        eprintln!("经网关 {g} 下载失败，回退直连: {e:#}");
                        update::download(None, &rel, &progress)
                    })
                } else {
                    update::download(None, &rel, &progress)
                };
                match result {
                    Ok(tag) => {
                        {
                            let mut u = shared2.update.lock().unwrap();
                            u.status.state = UpdateUiWire::Ready;
                            u.status.pending_tag = Some(tag.clone());
                        }
                        shared2.broadcast(ServerMessage::Toast {
                            tone: ToastTone::Ok,
                            message: format!("{tag} 已下载就绪，重启后生效"),
                        });
                    }
                    Err(e) => {
                        {
                            let mut u = shared2.update.lock().unwrap();
                            u.status.state = UpdateUiWire::Idle;
                            u.status.pending_tag = Some(tag_for_thread);
                        }
                        shared2.broadcast(ServerMessage::Toast {
                            tone: ToastTone::Error,
                            message: format!("下载更新失败: {e:#}"),
                        });
                    }
                }
                shared2.mark_dirty();
            });
        if let Err(e) = spawned {
            let mut u = shared.update.lock().unwrap();
            u.status.state = UpdateUiWire::Idle;
            return Err(ProtocolError::failed(format!("无法启动下载线程: {e}")));
        }
        Ok(())
    }

    fn install_update(&mut self, shared: &Arc<Shared>) -> Result<i32, ProtocolError> {
        {
            let u = shared.update.lock().unwrap();
            if u.status.state != UpdateUiWire::Ready {
                return Err(ProtocolError::new(ErrorCode::NotFound, "更新尚未下载就绪"));
            }
        }
        shared.broadcast(ServerMessage::DaemonNotice {
            kind: DaemonNoticeKind::Restarting,
            message: "后台服务正在应用更新并重启…".into(),
        });
        let was_running = self.engine.is_running();
        self.cleanup();
        match update::install_replace() {
            Ok(cur) => {
                if self.is_systemd {
                    shared.broadcast(ServerMessage::DaemonNotice {
                        kind: DaemonNoticeKind::Updated,
                        message: "后台服务已更新，正在由 systemd 重启".into(),
                    });
                    Ok(RESTART_EXIT_CODE)
                } else {
                    match std::process::Command::new(&cur)
                        .arg("--updated")
                        .arg("--daemon")
                        .spawn()
                    {
                        Ok(_) => {
                            shared.broadcast(ServerMessage::DaemonNotice {
                                kind: DaemonNoticeKind::Updated,
                                message: "后台服务已更新，正在重启".into(),
                            });
                            Ok(0)
                        }
                        Err(e) => {
                            self.skip_exit_cleanup = false;
                            if was_running {
                                self.engine.start(self.config.clone());
                                self.bump_log_epoch();
                                self.last_sysproxy_sync = None;
                            }
                            Err(ProtocolError::failed(format!(
                                "启动新版本后台服务失败: {e}"
                            )))
                        }
                    }
                }
            }
            Err(e) => {
                self.skip_exit_cleanup = false;
                if was_running {
                    self.engine.start(self.config.clone());
                    self.bump_log_epoch();
                    self.last_sysproxy_sync = None;
                }
                Err(ProtocolError::failed(format!("应用更新失败: {e:#}")))
            }
        }
    }

    fn restart_daemon(&mut self, shared: &Arc<Shared>) -> Result<i32, ProtocolError> {
        shared.broadcast(ServerMessage::DaemonNotice {
            kind: DaemonNoticeKind::Restarting,
            message: "后台服务正在重启…".into(),
        });
        let was_running = self.engine.is_running();
        self.cleanup();
        if self.is_systemd {
            return Ok(RESTART_EXIT_CODE);
        }
        match std::process::Command::new(&self.exe_path)
            .arg("--updated")
            .arg("--daemon")
            .spawn()
        {
            Ok(_) => Ok(0),
            Err(e) => {
                self.skip_exit_cleanup = false;
                if was_running {
                    self.engine.start(self.config.clone());
                    self.bump_log_epoch();
                    self.last_sysproxy_sync = None;
                }
                Err(ProtocolError::failed(format!("重启后台服务失败: {e}")))
            }
        }
    }

    fn stop_daemon(&mut self) -> i32 {
        self.cleanup();
        0
    }

    fn action_set_sysproxy(
        &mut self,
        shared: &Shared,
        on: bool,
    ) -> Result<ActionOutcomeWire, ProtocolError> {
        if on && !self.engine.is_running() {
            return Err(ProtocolError::failed("引擎未运行，无法接管系统代理"));
        }
        let mut restarted = false;
        if on && self.config.tun.enabled {
            let out = self.action_set_tun(shared, false)?;
            restarted |= out.restarted;
        }
        let listen = self.config.general.listen.clone();
        if on {
            proxyone_core::platform::sysproxy::enable(&listen)
                .map_err(|e| ProtocolError::failed(format!("系统代理设置失败: {e:#}")))?;
        } else {
            proxyone_core::platform::sysproxy::disable(&listen)
                .map_err(|e| ProtocolError::failed(format!("系统代理设置失败: {e:#}")))?;
        }
        let revision = if self.config.general.sysproxy != on {
            let mut cfg = self.config.clone();
            cfg.general.sysproxy = on;
            self.commit_config(shared, cfg, false)?.revision
        } else {
            self.config_revision
        };
        self.sysproxy_on = on;
        self.last_sysproxy_sync = Some(Instant::now());
        Ok(ActionOutcomeWire {
            restarted,
            message: None,
            revision,
        })
    }

    fn action_set_tun(
        &mut self,
        shared: &Shared,
        on: bool,
    ) -> Result<ActionOutcomeWire, ProtocolError> {
        if self.config.tun.enabled == on {
            return Ok(ActionOutcomeWire {
                restarted: false,
                message: None,
                revision: self.config_revision,
            });
        }
        if on {
            if !proxyone_core::platform::tun_auth::supported() {
                return Err(ProtocolError::failed("当前平台不支持 TUN 模式"));
            }
            self.tun_cap = proxyone_core::platform::tun_embed::has_cap_net_admin();
            self.tun_cap_disk = proxyone_core::platform::tun_auth::file_has_tun_cap(&self.exe_path);
            if !self.tun_cap {
                // Windows：无 per-file 能力位，tun_cap_disk 与 tun_cap 等价
                let msg: String = if cfg!(windows) {
                    proxyone_core::platform::tun_auth::grant_hint()
                } else if self.tun_cap_disk {
                    "已授予 cap_net_admin，请先重启后台服务（停止代理服务后再启动或重启系统服务）再开启 TUN 模式".to_string()
                } else {
                    "缺少 cap_net_admin：请先在「TUN 模式」页授权并重启后台服务".to_string()
                };
                return Err(ProtocolError::failed(msg));
            }
        }
        let mut cfg = self.config.clone();
        let mut sysproxy_disabled = false;
        if on && cfg.general.sysproxy {
            proxyone_core::platform::sysproxy::disable(&cfg.general.listen)
                .map_err(|e| ProtocolError::failed(format!("关闭系统代理失败: {e:#}")))?;
            cfg.general.sysproxy = false;
            sysproxy_disabled = true;
        }
        cfg.tun.enabled = on;
        match self.commit_config(shared, cfg, true) {
            Ok(applied) => {
                if sysproxy_disabled {
                    self.sysproxy_on = false;
                    self.last_sysproxy_sync = Some(Instant::now());
                }
                Ok(ActionOutcomeWire {
                    restarted: applied.restarted,
                    message: None,
                    revision: applied.revision,
                })
            }
            Err(e) => {
                if sysproxy_disabled {
                    let listen = self.config.general.listen.clone();
                    let _ = proxyone_core::platform::sysproxy::enable(&listen);
                }
                Err(e)
            }
        }
    }

    fn action(
        &mut self,
        shared: &Arc<Shared>,
        action: Action,
    ) -> Result<(ActionOutcomeWire, Option<i32>), ProtocolError> {
        let noop = |rev: u64| ActionOutcomeWire {
            restarted: false,
            message: None,
            revision: rev,
        };
        match action {
            Action::EngineStart => {
                if !self.engine.is_running() {
                    self.engine.start(self.config.clone());
                    self.bump_log_epoch();
                }
                Ok((noop(self.config_revision), None))
            }
            Action::EngineStop => {
                self.engine.stop();
                Ok((noop(self.config_revision), None))
            }
            Action::TestAll => {
                if !self.engine.is_running() {
                    return Err(ProtocolError::failed("引擎未运行，无法测试上游"));
                }
                self.engine.test_all();
                Ok((
                    ActionOutcomeWire {
                        restarted: false,
                        // 带一句话：扩展端点下去马上有提示，桌面端自行提示
                        message: Some("已开始测试全部上游".into()),
                        revision: self.config_revision,
                    },
                    None,
                ))
            }
            Action::TestUpstream { .. } => Err(ProtocolError::new(
                ErrorCode::BadRequest,
                "单上游测试请使用「测试全部」或在主界面点击测试",
            )),
            Action::TestRule { idx } => {
                self.engine.test_rule(idx);
                Ok((noop(self.config_revision), None))
            }
            Action::RefreshPool => {
                self.engine.refresh_pool();
                Ok((noop(self.config_revision), None))
            }
            Action::SetSysproxy { on } => {
                let out = self.action_set_sysproxy(shared, on)?;
                Ok((out, None))
            }
            Action::SetTun { on } => {
                let out = self.action_set_tun(shared, on)?;
                Ok((out, None))
            }
            Action::SetAutostart { on } => {
                proxyone_core::platform::autostart::set_enabled(on)
                    .map_err(|e| ProtocolError::failed(format!("开机启动设置失败: {e:#}")))?;
                self.autostart = on;
                Ok((noop(self.config_revision), None))
            }
            Action::SetTheme { theme } => {
                let rev = self
                    .persist_incidental(shared, &IncidentalChange::Theme(theme), false)?
                    .revision;
                Ok((
                    ActionOutcomeWire {
                        restarted: false,
                        message: None,
                        revision: rev,
                    },
                    None,
                ))
            }
            Action::SetCloseHintShown { shown } => {
                let rev = self
                    .persist_incidental(shared, &IncidentalChange::CloseHintShown(shown), false)?
                    .revision;
                Ok((
                    ActionOutcomeWire {
                        restarted: false,
                        message: None,
                        revision: rev,
                    },
                    None,
                ))
            }
            Action::SetUpstreamEnabled { index, on } => {
                let name = self.config.upstreams.get(index).map(|u| u.name.clone());
                let Some(name) = name else {
                    return Err(ProtocolError::new(
                        ErrorCode::NotFound,
                        format!(
                            "上游序号 {index} 不存在（当前共 {} 个），请重新读取后重试",
                            self.config.upstreams.len()
                        ),
                    ));
                };
                // 落盘 + 即时生效：只有启停标记变了，引擎拨一下运行时开关，不重启
                let outcome = self.persist_incidental(
                    shared,
                    &IncidentalChange::UpstreamEnabled { index, on },
                    true,
                )?;
                Ok((
                    ActionOutcomeWire {
                        restarted: outcome.restarted,
                        message: Some(if on {
                            format!("已启用上游 [{name}]，即时生效")
                        } else {
                            format!("已停用上游 [{name}]，新连接不再经过它")
                        }),
                        revision: outcome.revision,
                    },
                    None,
                ))
            }
            Action::ClearLogs => {
                self.engine.clear_logs();
                self.bump_log_epoch();
                Ok((noop(self.config_revision), None))
            }
            Action::ResetStats => {
                self.engine.reset_stats();
                Ok((noop(self.config_revision), None))
            }
            Action::CheckUpdate { manual } => {
                self.start_update_check(shared, manual)?;
                Ok((noop(self.config_revision), None))
            }
            Action::DownloadUpdate => {
                self.start_update_download(shared)?;
                Ok((noop(self.config_revision), None))
            }
            Action::InstallUpdate => {
                let code = self.install_update(shared)?;
                Ok((noop(self.config_revision), Some(code)))
            }
            Action::RestartDaemon => {
                let code = self.restart_daemon(shared)?;
                Ok((noop(self.config_revision), Some(code)))
            }
            Action::StopDaemon => {
                let code = self.stop_daemon();
                Ok((noop(self.config_revision), Some(code)))
            }
        }
    }

    fn handle_command(
        &mut self,
        shared: &Arc<Shared>,
        msg: ClientMessage,
    ) -> (ServerMessage, Option<i32>) {
        let id = msg.id();
        match msg {
            ClientMessage::SaveConfig {
                base_revision,
                config,
                restart_if_running,
                ..
            } => match self.save_config(shared, base_revision, &config, restart_if_running) {
                Ok(outcome) => (ServerMessage::ConfigSaved { id, outcome }, None),
                Err(error) => (ServerMessage::Error { id, error }, None),
            },
            ClientMessage::ReloadConfig { .. } => {
                // 配置的唯一来源是后台：重新加载 = 取后台当前的配置。
                shared.broadcast(ServerMessage::Toast {
                    tone: ToastTone::Ok,
                    message: "已重新加载配置".into(),
                });
                (
                    ServerMessage::Reloaded {
                        id,
                        config_revision: self.config_revision,
                        config: self.config.clone(),
                        warnings: self.warnings.clone(),
                    },
                    None,
                )
            }
            ClientMessage::RuleAdd {
                base_revision,
                position,
                rule,
                ..
            } => match config::normalize_rule(&self.config, &rule) {
                Ok(rule) => self.rule_command(shared, id, move |st| {
                    st.rule_insert(position, &rule, base_revision)
                }),
                Err(message) => {
                    error_reply(id, ProtocolError::new(ErrorCode::InvalidConfig, message))
                }
            },
            ClientMessage::RuleUpdate {
                base_revision,
                index,
                rule,
                ..
            } => match config::normalize_rule(&self.config, &rule) {
                Ok(rule) => self.rule_command(shared, id, move |st| {
                    st.rule_update(index, &rule, base_revision)
                }),
                Err(message) => {
                    error_reply(id, ProtocolError::new(ErrorCode::InvalidConfig, message))
                }
            },
            ClientMessage::RuleDelete {
                base_revision,
                index,
                ..
            } => self.rule_command(shared, id, move |st| st.rule_delete(index, base_revision)),
            ClientMessage::RuleMove {
                base_revision,
                from,
                to,
                ..
            } => self.rule_command(shared, id, move |st| st.rule_move(from, to, base_revision)),
            ClientMessage::RuleSetEnabled {
                base_revision,
                index,
                on,
                ..
            } => self.rule_command(shared, id, move |st| {
                st.rule_set_enabled(index, on, base_revision)
            }),
            ClientMessage::GetSplitStatus { .. } => {
                let status = shared.split.lock().unwrap().status.clone();
                (ServerMessage::SplitStatus { id, status }, None)
            }
            ClientMessage::SplitUpdate { .. } => match self.start_split_update(shared, true) {
                Ok(()) => (
                    ServerMessage::ActionDone {
                        id,
                        outcome: ActionOutcomeWire {
                            restarted: false,
                            message: Some("已开始更新自动分流数据".into()),
                            revision: self.config_revision,
                        },
                    },
                    None,
                ),
                Err(error) => (ServerMessage::Error { id, error }, None),
            },
            ClientMessage::SetSplitRouting {
                base_revision,
                split_routing,
                ..
            } => {
                if base_revision != self.config_revision {
                    (
                        ServerMessage::Error {
                            id,
                            error: ProtocolError::new(
                                ErrorCode::Conflict,
                                format!(
                                    "配置已被其他操作修改（当前版本 {}，请求基于 {}），请重新加载后重试",
                                    self.config_revision, base_revision
                                ),
                            ),
                        },
                        None,
                    )
                } else {
                    let split_routing = match config::validate_split_routing(&split_routing) {
                        Ok(v) => v,
                        Err(message) => {
                            return error_reply(
                                id,
                                ProtocolError::new(ErrorCode::InvalidConfig, message),
                            );
                        }
                    };
                    let mut cfg = self.config.clone();
                    cfg.split_routing = split_routing;
                    match self.commit_config(shared, cfg, true) {
                        Ok(outcome) => (ServerMessage::ConfigSaved { id, outcome }, None),
                        Err(error) => (ServerMessage::Error { id, error }, None),
                    }
                }
            }
            ClientMessage::ImportConfig { path, .. } => {
                match self.import_config(shared, Path::new(&path)) {
                    Ok((outcome, warnings, backup)) => (
                        ServerMessage::Imported {
                            id,
                            outcome,
                            warnings,
                            backup: backup.map(|p| p.to_string_lossy().into_owned()),
                        },
                        None,
                    ),
                    Err(error) => (ServerMessage::Error { id, error }, None),
                }
            }
            ClientMessage::NoticeAck { ids, .. } => {
                self.ack_notices(ids);
                (ServerMessage::NoticesAcked { id }, None)
            }
            ClientMessage::Action { action, .. } => match self.action(shared, action) {
                Ok((outcome, exit_code)) => (ServerMessage::ActionDone { id, outcome }, exit_code),
                Err(error) => (ServerMessage::Error { id, error }, None),
            },
            _ => error_reply(
                id,
                ProtocolError::new(ErrorCode::BadRequest, "不支持的请求类型"),
            ),
        }
    }
}

// ---------- 服务端连接与线程 ----------

#[allow(clippy::large_enum_variant)]
enum Job {
    Command {
        msg: ClientMessage,
        reply: Sender<ServerMessage>,
    },
    Shutdown,
}

fn worker_loop(mut core: DaemonCore, shared: Arc<Shared>, jobs: mpsc::Receiver<Job>) {
    loop {
        let mut pending_exit: Option<i32> = None;
        if shared.shutdown_requested.load(Ordering::SeqCst) {
            core.cleanup();
            shared.set_exit(0);
            break;
        }
        match jobs.recv_timeout(Duration::from_millis(150)) {
            Ok(Job::Shutdown) => {
                core.cleanup();
                shared.set_exit(0);
                break;
            }
            Ok(Job::Command { msg, reply }) => {
                let (resp, exit_code) = core.handle_command(&shared, msg);
                let _ = reply.send(resp);
                core.flush(&shared, true);
                if let Some(code) = exit_code {
                    pending_exit = Some(code);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                core.cleanup();
                shared.set_exit(0);
                break;
            }
        }
        if let Some(code) = pending_exit {
            core.cleanup();
            shared.set_exit(code);
            break;
        }
        if shared.shutdown_requested.load(Ordering::SeqCst) {
            core.cleanup();
            shared.set_exit(0);
            break;
        }
        core.periodic(&shared);
        core.flush(&shared, false);
    }
}

fn broadcast_loop(shared: Arc<Shared>) {
    let mut last = Instant::now() - Duration::from_secs(2);
    loop {
        std::thread::sleep(Duration::from_millis(50));
        if shared.exit_requested.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        if now.duration_since(last) < Duration::from_millis(100) {
            continue;
        }
        // 无订阅者时不构建 StateEvent；保留 dirty 供新订阅者接入后及时推送。
        if shared.subscribers.lock().unwrap().is_empty() {
            continue;
        }
        let dirty = shared.state_dirty.swap(false, Ordering::SeqCst);
        let due = now.duration_since(last) >= Duration::from_secs(1);
        if dirty || due {
            last = now;
            let view = shared.cache.lock().unwrap().runtime_view.clone();
            shared.broadcast(ServerMessage::StateEvent {
                view: (*view).clone(),
            });
        }
    }
}

/// 对端校验：Linux 走 SO_PEERCRED 同 UID；Windows 由管道 DACL（仅当前用户
/// SID）保证，传输层直接返回 true。
fn peer_uid_allowed(stream: &LocalStream) -> bool {
    stream.peer_is_same_user()
}

fn handle_connection(
    read_stream: LocalStream,
    writer: Arc<Mutex<LocalStream>>,
    shared: Arc<Shared>,
    jobs: Sender<Job>,
) {
    let mut proto_ok: Option<bool> = None;
    let mut sub_id: Option<u64> = None;
    let reader = BufReader::new(read_stream);
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: ClientMessage = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                let (id, message) = describe_unreadable_request(&line, &e);
                let _ = send_msg(
                    &writer,
                    &ServerMessage::Error {
                        id,
                        error: ProtocolError::new(ErrorCode::BadRequest, message),
                    },
                );
                continue;
            }
        };
        match msg {
            ClientMessage::Hello {
                id,
                proto_version,
                client_version,
                role,
            } => {
                let _ = (client_version, role);
                let ok = proto_version == PROTO_VERSION;
                proto_ok = Some(ok);
                let _ = send_msg(
                    &writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: update::CURRENT_VERSION.into(),
                        daemon_instance: shared.daemon_instance,
                        capabilities: vec!["split_routing".into(), "upstream_toggle".into()],
                    },
                );
            }
            ClientMessage::Ping { id } => {
                let _ = send_msg(&writer, &ServerMessage::Pong { id });
            }
            ClientMessage::GetState { id } => {
                let (view, config, cfg_path, warnings, notices, config_revision, log_epoch) = {
                    let cache = shared.cache.lock().unwrap();
                    (
                        cache.runtime_view.clone(),
                        cache.config.clone(),
                        cache.cfg_path.clone(),
                        cache.warnings.clone(),
                        cache.notices.clone(),
                        cache.config_revision,
                        cache.log_epoch,
                    )
                };
                // 锁外组装响应，避免深拷贝期间阻塞 flush / 广播线程。
                let state = StateResponse {
                    runtime_view: (*view).clone(),
                    config: (*config).clone(),
                    cfg_path: cfg_path.to_string(),
                    warnings: (*warnings).clone(),
                    notices: (*notices).clone(),
                    config_revision,
                    log_epoch,
                };
                let _ = send_msg(&writer, &ServerMessage::State { id, state });
            }
            ClientMessage::GetLogs { id } => {
                let (epoch, entries) = {
                    let c = shared.logs_cache.lock().unwrap();
                    (c.epoch, c.entries.clone())
                };
                let _ = send_msg(&writer, &ServerMessage::Logs { id, epoch, entries });
            }
            ClientMessage::GetTimeline { id } => {
                let upstreams = shared.timeline.lock().unwrap().clone();
                let _ = send_msg(&writer, &ServerMessage::Timeline { id, upstreams });
            }
            ClientMessage::GetRules { id } => {
                let (rules, revision) = {
                    let cache = shared.cache.lock().unwrap();
                    (cache.config.routes.clone(), cache.config_revision)
                };
                let _ = send_msg(
                    &writer,
                    &ServerMessage::Rules {
                        id,
                        rules,
                        revision,
                    },
                );
            }
            ClientMessage::RuleLookup { id, host, port } => {
                let (config, rules, engine_running, live_upstream) = {
                    let cache = shared.cache.lock().unwrap();
                    let engine_running = matches!(
                        cache.runtime_view.snapshot.phase,
                        Phase::Running | Phase::Starting
                    );
                    // 引擎运行中以运行时的启停状态为准（临时停用不写回配置）
                    let live_upstream = engine_running.then(|| {
                        cache
                            .runtime_view
                            .snapshot
                            .upstreams
                            .iter()
                            .any(|u| !u.disabled)
                    });
                    (
                        cache.config.clone(),
                        cache.rule_set.clone(),
                        engine_running,
                        live_upstream,
                    )
                };
                let matcher = shared.split.lock().unwrap().matcher.clone();
                let result = rule_lookup(
                    &config,
                    &rules,
                    Some(&matcher),
                    live_upstream,
                    &host,
                    port.unwrap_or(443),
                    engine_running,
                );
                let _ = send_msg(&writer, &ServerMessage::RuleLookupResult { id, result });
            }
            ClientMessage::GetSplitStatus { id } => {
                let status = shared.split.lock().unwrap().status.clone();
                let _ = send_msg(&writer, &ServerMessage::SplitStatus { id, status });
            }
            ClientMessage::Subscribe { id } => {
                if proto_ok == Some(false) {
                    let _ = send_msg(
                        &writer,
                        &ServerMessage::Error {
                            id,
                            error: ProtocolError::new(
                                ErrorCode::VersionMismatch,
                                "协议版本不兼容，禁止订阅写操作",
                            ),
                        },
                    );
                    continue;
                }
                let sid = shared.next_sub_id.fetch_add(1, Ordering::SeqCst);
                shared.subscribers.lock().unwrap().push(Subscriber {
                    id: sid,
                    writer: writer.clone(),
                });
                sub_id = Some(sid);
                let _ = send_msg(
                    &writer,
                    &ServerMessage::Subscribed {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: update::CURRENT_VERSION.into(),
                    },
                );
            }
            ClientMessage::SaveConfig { .. }
            | ClientMessage::ReloadConfig { .. }
            | ClientMessage::Action { .. }
            | ClientMessage::RuleAdd { .. }
            | ClientMessage::RuleUpdate { .. }
            | ClientMessage::RuleDelete { .. }
            | ClientMessage::RuleMove { .. }
            | ClientMessage::RuleSetEnabled { .. }
            | ClientMessage::SplitUpdate { .. }
            | ClientMessage::SetSplitRouting { .. }
            | ClientMessage::ImportConfig { .. }
            | ClientMessage::NoticeAck { .. } => {
                if proto_ok.is_none() {
                    let _ = send_msg(
                        &writer,
                        &ServerMessage::Error {
                            id: msg.id(),
                            error: ProtocolError::new(
                                ErrorCode::BadRequest,
                                "写请求前必须先发送 Hello 握手",
                            ),
                        },
                    );
                    continue;
                }
                if proto_ok == Some(false) {
                    let _ = send_msg(
                        &writer,
                        &ServerMessage::Error {
                            id: msg.id(),
                            error: ProtocolError::new(
                                ErrorCode::VersionMismatch,
                                "协议版本不兼容，禁止写入配置或执行动作",
                            ),
                        },
                    );
                    continue;
                }
                let id = msg.id();
                let (tx, rx) = mpsc::channel();
                if jobs.send(Job::Command { msg, reply: tx }).is_err() {
                    let _ = send_msg(
                        &writer,
                        &ServerMessage::Error {
                            id,
                            error: ProtocolError::failed("后台工作线程不可用"),
                        },
                    );
                    continue;
                }
                match rx.recv_timeout(Duration::from_secs(35)) {
                    Ok(resp) => {
                        let _ = send_msg(&writer, &resp);
                    }
                    Err(_) => {
                        let _ = send_msg(
                            &writer,
                            &ServerMessage::Error {
                                id,
                                error: ProtocolError::failed("后台服务处理请求超时"),
                            },
                        );
                    }
                }
            }
        }
    }
    if let Some(sid) = sub_id {
        shared.subscribers.lock().unwrap().retain(|s| s.id != sid);
    }
}

fn accept_loop(listener: LocalListener, shared: Arc<Shared>, jobs: Sender<Job>) {
    loop {
        if shared.exit_requested.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok(stream) => {
                if !peer_uid_allowed(&stream) {
                    eprintln!("[WARN] 拒绝来自其他 UID 的 IPC 连接");
                    continue;
                }
                let read_stream = match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let writer = Arc::new(Mutex::new(stream));
                let shared2 = shared.clone();
                let jobs2 = jobs.clone();
                let _ = std::thread::Builder::new()
                    .name("proxyone-ipc-conn".into())
                    .spawn(move || {
                        handle_connection(read_stream, writer, shared2, jobs2);
                    });
            }
            Err(e) => {
                if shared.exit_requested.load(Ordering::SeqCst) {
                    break;
                }
                eprintln!("[WARN] IPC accept 失败: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_shutdown_signal as *const () as libc::sighandler_t,
        );
    }
}

/// Windows：注册控制台控制事件处理（进程无控制台时注册失败是正常的，
/// 停止主要靠 IPC `StopDaemon`）。
#[cfg(windows)]
fn install_signal_handlers() {
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_event), 1);
    }
}

/// daemon 主入口：调用方已获取单实例锁并打开配置数据库，返回进程退出码。
pub fn run(boot: Boot, is_systemd: bool) -> i32 {
    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("proxyone"));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let daemon_instance = nanos ^ ((std::process::id() as u64) << 32);
    let shared = Arc::new(Shared::new(daemon_instance, &boot.db_path));
    let mut core = DaemonCore::new(boot, is_systemd, exe_path, &shared);
    core.flush(&shared, true);

    let (job_tx, job_rx) = mpsc::channel();
    let worker_shared = shared.clone();
    let worker = std::thread::Builder::new()
        .name("proxyone-worker".into())
        .spawn(move || worker_loop(core, worker_shared, job_rx));
    let worker = match worker {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[ERROR] 启动 daemon worker 失败: {e}");
            return 1;
        }
    };

    let broadcast_shared = shared.clone();
    let _ = std::thread::Builder::new()
        .name("proxyone-broadcast".into())
        .spawn(move || broadcast_loop(broadcast_shared));

    let sock_path = proxyone_ipc::control_socket_path();
    #[cfg(target_os = "linux")]
    {
        if let Some(parent) = sock_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("[ERROR] 创建 IPC 目录 {} 失败: {e}", parent.display());
                shared.set_exit(1);
                return 1;
            }
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::remove_file(&sock_path);
    }
    // Windows：管道名已按用户 SID 隔离，首个实例带 FILE_FLAG_FIRST_PIPE_INSTANCE，
    // 已有 daemon 在监听时绑定直接失败（与单实例锁互为兜底）。
    let listener = match LocalListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[ERROR] 绑定 IPC 通道 {} 失败: {e}", sock_path.display());
            shared.set_exit(1);
            return 1;
        }
    };
    #[cfg(target_os = "linux")]
    if let Err(e) = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)) {
        eprintln!(
            "[WARN] 设置 IPC socket 权限失败 {}: {e}",
            sock_path.display()
        );
    }

    let accept_shared = shared.clone();
    let accept_jobs = job_tx.clone();
    let _ = std::thread::Builder::new()
        .name("proxyone-ipc-accept".into())
        .spawn(move || accept_loop(listener, accept_shared, accept_jobs));

    install_signal_handlers();
    while !shared.exit_requested.load(Ordering::SeqCst) {
        if SHUTDOWN_SIGNAL.load(Ordering::SeqCst) {
            shared.shutdown_requested.store(true, Ordering::SeqCst);
        }
        if worker.is_finished() && !shared.exit_requested.load(Ordering::SeqCst) {
            shared.set_exit(1);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = job_tx.send(Job::Shutdown);
    let _ = worker.join();
    let code = shared.exit_code.load(Ordering::SeqCst);
    // 给连接线程留出时间把最终响应（StopDaemon/RestartDaemon/InstallUpdate）
    // 写回客户端后再退出进程。
    std::thread::sleep(Duration::from_millis(120));
    #[cfg(target_os = "linux")]
    let _ = std::fs::remove_file(&sock_path);
    #[cfg(windows)]
    SHUTDOWN_COMPLETE.store(true, Ordering::SeqCst);
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxyone_core::engine::{LogEntry, LogLevel};

    fn entry(msg: &str) -> LogEntry {
        LogEntry {
            time: "12:00:00".into(),
            level: LogLevel::Info,
            msg: msg.into(),
        }
    }

    #[test]
    fn log_overlap_handles_ring_rotation_and_no_overlap() {
        let old = vec![entry("a"), entry("b"), entry("c")];
        let new = vec![entry("c"), entry("d"), entry("e")];
        assert_eq!(overlap_len(&old, &new), 1);
        let prefixed = vec![entry("a"), entry("b"), entry("c"), entry("d")];
        assert_eq!(overlap_len(&old, &prefixed), 3);
        let unrelated = vec![entry("x"), entry("y")];
        assert_eq!(overlap_len(&old, &unrelated), 0);
        assert_eq!(overlap_len(&[], &new), 0);
        let rotated = vec![entry("d"), entry("e"), entry("f")];
        assert_eq!(overlap_len(&old, &rotated), 0);
    }

    fn rule(host: &str, action: RouteAction) -> RouteRule {
        RouteRule {
            host: host.into(),
            action,
            ..RouteRule::default()
        }
    }

    #[test]
    fn unreadable_requests_are_answered_with_their_own_id() {
        let unknown = r#"{"type":"no_such_message","id":990001}"#;
        let err = serde_json::from_str::<ClientMessage>(unknown).unwrap_err();
        let (id, message) = describe_unreadable_request(unknown, &err);
        assert_eq!(id, 990001);
        assert!(message.contains("不支持的请求类型"), "{message}");

        let garbage = "not json at all";
        let err = serde_json::from_str::<ClientMessage>(garbage).unwrap_err();
        let (id, message) = describe_unreadable_request(garbage, &err);
        assert_eq!(id, 0);
        assert!(message.contains("无法解析"), "{message}");
    }

    #[test]
    fn rule_lookup_reports_the_matching_rule_or_the_line_the_engine_takes() {
        let mut cfg = Config {
            routes: vec![
                rule("api.example.com", RouteAction::Cf),
                rule("example.com", RouteAction::Direct),
                rule("broken.test", RouteAction::Unknown),
            ],
            ..Config::default()
        };
        let rules = RuleSet::new(cfg.routes.clone());
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "www.example.com", 443, true),
            RuleLookupWire {
                rule: Some(1),
                action: RouteAction::Direct,
                engine_running: true,
                source: Some("manual".into()),
                detail: None,
            },
            "命中的规则：序号与动作都给界面"
        );
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "api.example.com", 8443, false),
            RuleLookupWire {
                rule: Some(0),
                action: RouteAction::Cf,
                engine_running: false,
                source: Some("manual".into()),
                detail: None,
            }
        );
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "printer.lan", 8080, true),
            RuleLookupWire {
                rule: None,
                action: RouteAction::Proxy,
                engine_running: true,
                source: Some("default".into()),
                detail: None,
            },
            "没有规则命中、有上游：走上游链"
        );
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "broken.example.com", 443, true).rule,
            Some(1),
            "动作未知的规则被跳过，继续往后匹配"
        );
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "broken.test", 443, true).rule,
            None,
            "只有动作未知的规则匹配时，等于没有规则命中"
        );
        cfg.upstreams.clear();
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "printer.lan", 8080, true).action,
            RouteAction::Direct,
            "没有上游：直连"
        );
        assert_eq!(
            rule_lookup(&cfg, &rules, None, None, "localhost", 80, true).action,
            RouteAction::Direct,
            "默认直连规则：直连"
        );
    }

    #[test]
    fn collect_notices_merges_stored_and_in_memory_notices() {
        let dir = std::env::temp_dir().join(format!(
            "proxyone-daemon-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = store::Store::open(&dir.join("config.db")).unwrap();
        let stored_id = st.add_notice("库里的提示").unwrap();
        let mem = vec![(-1, "内存里的提示".to_string())];
        let merged = DaemonCore::collect_notices(Some(&mut st), &mem);
        let texts: Vec<&str> = merged.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(texts, ["库里的提示", "内存里的提示"]);
        assert_eq!(merged[0].id, stored_id);
        assert_eq!(merged[1].id, -1, "内存里的提示用负数 id，不与库里的冲突");

        st.ack_notices(&[stored_id]).unwrap();
        let after = DaemonCore::collect_notices(Some(&mut st), &mem);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].text, "内存里的提示");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_config_candidate_rejects_invalid_tun_bypass_with_invalid_config() {
        let check = |bad: &str| {
            let mut cfg = Config::default();
            cfg.tun.bypass_cidrs = vec![bad.into()];

            let err = normalize_config_for_save(cfg).unwrap_err();

            assert_eq!(
                err.code,
                ErrorCode::InvalidConfig,
                "非法 bypass ({bad:?}) 必须以 InvalidConfig 拒绝"
            );
            assert!(
                err.message.contains("绕过 TUN 地址"),
                "错误应指向具体字段：{}",
                err.message
            );
        };
        for bad in ["2001:db8::1/128", "not-an-ip", "10.0.0.0/33", "0.0.0.0/0"] {
            check(bad);
        }
        #[cfg(target_os = "windows")]
        check("10.0.0.0/8");
    }

    #[test]
    fn save_config_candidate_normalizes_and_dedupes_tun_bypass() {
        let mut cfg = Config::default();
        cfg.tun.bypass_cidrs = vec![
            " 39.107.90.188 ".into(),
            "39.107.90.188/32".into(),
            "".into(),
            "1.2.3.4/32".into(),
        ];

        let normalized = normalize_config_for_save(cfg).unwrap();

        assert_eq!(
            normalized.tun.bypass_cidrs,
            vec!["39.107.90.188/32", "1.2.3.4/32"]
        );
        #[cfg(target_os = "linux")]
        {
            let mut cfg = Config::default();
            cfg.tun.bypass_cidrs = vec![
                "10.66.0.5/24".into(),
                "10.66.0.0/24".into(),
                "10.0.0.0/8".into(),
            ];
            let normalized = normalize_config_for_save(cfg).unwrap();
            assert_eq!(
                normalized.tun.bypass_cidrs,
                vec!["10.66.0.0/24", "10.0.0.0/8"]
            );
        }
    }
}
