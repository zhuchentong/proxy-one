//! Linux 后台常驻 daemon：`proxyone --daemon` 由 systemd 用户服务托管。
//!
//! 架构：
//! - [`DaemonCore`] 独占配置、引擎、系统代理、TUN 运行态、日志代次与更新流程；
//! - action worker 串行执行配置保存/引擎重启/更新安装等长动作；
//! - IPC server 连接线程从共享缓存 [`StateResponse`] 即时应答 `GetState` /
//!   `GetLogs` / `GetTimeline`，不因 `EngineHandle::stop()` 最长 8 秒阻塞；
//! - 广播线程向已订阅 GUI 推送 1Hz `StateEvent` 与动作后的即时状态。
//!
//! 仅 Linux：其余平台整 crate 为空（不提供 daemon），根二进制也只在 Linux 依赖本 crate。
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use proxyone_core::config::{self, Config, LoadError, LoadErrorKind, LoadedConfig};
use proxyone_core::engine::{EngineHandle, LogEntry, Phase, Snapshot};
use proxyone_core::update;
use proxyone_core::{IncidentalChange, ReloadInfo};
use proxyone_protocol::{
    Action, ActionOutcomeWire, ClientMessage, DaemonNoticeKind, ErrorCode, PROTO_VERSION,
    ProtocolError, RuntimeView, SaveOutcomeWire, ServerMessage, StateResponse, ToastTone,
    UpdateStatusWire, UpdateUiWire, timeline_to_wire,
};

/// systemd 托管下更新/显式重启使用的非零退出码，`Restart=on-failure` 拉起新进程。
pub const RESTART_EXIT_CODE: i32 = 42;

static SHUTDOWN_SIGNAL: AtomicBool = AtomicBool::new(false);
extern "C" fn on_shutdown_signal(_: libc::c_int) {
    SHUTDOWN_SIGNAL.store(true, Ordering::SeqCst);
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

struct Subscriber {
    id: u64,
    writer: Arc<Mutex<UnixStream>>,
}

struct Shared {
    daemon_instance: u64,
    cache: Mutex<StateResponse>,
    logs_cache: Mutex<LogsCache>,
    timeline: Mutex<Vec<Vec<proxyone_protocol::TimelineCellWire>>>,
    subscribers: Mutex<Vec<Subscriber>>,
    update: Mutex<UpdateRuntime>,
    state_dirty: AtomicBool,
    exit_requested: AtomicBool,
    exit_code: AtomicI32,
    shutdown_requested: AtomicBool,
    next_sub_id: AtomicU64,
}

impl Shared {
    fn new(daemon_instance: u64, cfg_path: &Path) -> Self {
        let snapshot = Snapshot {
            phase: Phase::Stopped,
            listen: String::new(),
            error: None,
            upstreams: Vec::new(),
            active: None,
            logs: Vec::new(),
            pool: Default::default(),
            rules: Vec::new(),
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
        };
        let state = StateResponse {
            runtime_view: view,
            config: Config::default(),
            cfg_path: cfg_path.to_string_lossy().into_owned(),
            warnings: Vec::new(),
            parse_error: None,
            config_revision: 0,
            log_epoch: 1,
        };
        Self {
            daemon_instance,
            cache: Mutex::new(state),
            logs_cache: Mutex::new(LogsCache::default()),
            timeline: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Vec::new()),
            update: Mutex::new(UpdateRuntime::default()),
            state_dirty: AtomicBool::new(false),
            exit_requested: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            shutdown_requested: AtomicBool::new(false),
            next_sub_id: AtomicU64::new(1),
        }
    }

    fn mark_dirty(&self) {
        self.state_dirty.store(true, Ordering::SeqCst);
    }

    fn set_exit(&self, code: i32) {
        self.exit_code.store(code, Ordering::SeqCst);
        self.exit_requested.store(true, Ordering::SeqCst);
    }

    fn broadcast(&self, msg: ServerMessage) {
        let Ok(mut line) = serde_json::to_string(&msg) else {
            return;
        };
        line.push('\n');
        let targets: Vec<(u64, Arc<Mutex<UnixStream>>)> = self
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

fn write_line(writer: &Arc<Mutex<UnixStream>>, line: &str) -> bool {
    let Ok(mut w) = writer.lock() else {
        return false;
    };
    w.write_all(line.as_bytes()).and_then(|_| w.flush()).is_ok()
}

fn send_msg(writer: &Arc<Mutex<UnixStream>>, msg: &ServerMessage) -> bool {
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
    sysproxy_on: bool,
    sysproxy_active: bool,
    tun_cap: bool,
    tun_cap_disk: bool,
    autostart: bool,
    config_revision: u64,
    log_epoch: u64,
}

// ---------- 配置文件状态（自写抑制） ----------

#[derive(Clone, PartialEq, Eq)]
struct FileState {
    mtime: Option<SystemTime>,
    len: u64,
    hash: [u8; 32],
}

fn file_state(path: &Path) -> Option<FileState> {
    let meta = std::fs::metadata(path).ok()?;
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    Some(FileState {
        mtime: meta.modified().ok(),
        len: bytes.len() as u64,
        hash,
    })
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

// ---------- DaemonCore ----------

pub struct DaemonCore {
    engine: EngineHandle,
    config: Config,
    cfg_path: PathBuf,
    warnings: Vec<String>,
    parse_error: Option<LoadError>,
    config_revision: u64,
    config_file: Option<FileState>,
    log_epoch: u64,
    logs_tracker: Vec<LogEntry>,
    log_seq: u64,
    logs_pending_reset: bool,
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

impl DaemonCore {
    fn new(loaded: LoadedConfig, is_systemd: bool, exe_path: PathBuf) -> Self {
        let cfg = loaded.config;
        let cfg_path = loaded.path;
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
        let config_file = file_state(&cfg_path);
        let mut core = Self {
            engine: EngineHandle::new(&cfg),
            config: cfg,
            cfg_path,
            warnings: loaded.warnings,
            parse_error: loaded.parse_error,
            config_revision: 0,
            config_file,
            log_epoch: 1,
            logs_tracker: Vec::new(),
            log_seq: 0,
            logs_pending_reset: true,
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

    fn cfg_path_string(&self) -> String {
        self.cfg_path.to_string_lossy().into_owned()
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
            cfg_path: self.cfg_path_string(),
            warnings: self.warnings.clone(),
            parse_error: self.parse_error.clone(),
        });
    }

    /// 写入配置文件（含自写抑制状态更新）并递增 revision、广播 ConfigChanged。
    /// `restart` 为 true 且引擎运行中时停/启引擎应用新配置。
    fn commit_config(
        &mut self,
        shared: &Shared,
        new_cfg: Config,
        restart: bool,
    ) -> Result<(bool, u64), ProtocolError> {
        config::save(&self.cfg_path, &new_cfg)
            .map_err(|e| ProtocolError::failed(format!("保存配置失败: {e:#}")))?;
        self.config_file = file_state(&self.cfg_path);
        self.config = new_cfg;
        self.parse_error = None;
        self.warnings.clear();
        self.config_revision += 1;
        self.broadcast_config_changed(shared);
        let mut restarted = false;
        if restart && self.engine.is_running() {
            self.engine.stop();
            self.engine.start(self.config.clone());
            self.bump_log_epoch();
            restarted = true;
        }
        Ok((restarted, self.config_revision))
    }

    fn save_config(
        &mut self,
        shared: &Shared,
        base_revision: u64,
        cfg: &Config,
        confirm_overwrite: bool,
        restart_if_running: bool,
    ) -> Result<SaveOutcomeWire, ProtocolError> {
        proxyone_core::util::validate_listen(&cfg.general.listen)
            .map_err(|m| ProtocolError::new(ErrorCode::InvalidConfig, m))?;
        if base_revision != self.config_revision {
            return Err(ProtocolError::new(
                ErrorCode::Conflict,
                format!(
                    "配置已被后台或外部修改（当前 revision {}，请求基线 {}），请重新加载或确认覆盖",
                    self.config_revision, base_revision
                ),
            ));
        }
        if self.parse_error.is_some() && !confirm_overwrite {
            return Err(ProtocolError::new(
                ErrorCode::NeedsConfirm,
                "配置文件解析失败，需要确认覆盖并备份",
            ));
        }
        let backup = if self
            .parse_error
            .as_ref()
            .is_some_and(|e| e.kind == LoadErrorKind::Parse)
            && self.cfg_path.exists()
        {
            Some(
                config::backup_file(&self.cfg_path)
                    .map_err(|e| ProtocolError::failed(format!("备份原配置失败: {e:#}")))?,
            )
        } else {
            None
        };
        let (restarted, revision) = self.commit_config(shared, cfg.clone(), restart_if_running)?;
        Ok(SaveOutcomeWire {
            backup: backup.map(|p| p.to_string_lossy().into_owned()),
            restarted,
            revision,
        })
    }

    fn persist_incidental(
        &mut self,
        shared: &Shared,
        change: &IncidentalChange,
        restart: bool,
    ) -> Result<(bool, u64), ProtocolError> {
        if self.parse_error.is_some() {
            return Err(ProtocolError::failed(
                "配置尚未修复，请先使用「保存并应用」完成覆盖",
            ));
        }
        let mut cfg = self.config.clone();
        change.apply_to(&mut cfg);
        self.commit_config(shared, cfg, restart)
    }

    /// 读取磁盘配置并应用（外部修改/显式 ReloadConfig）。
    fn apply_disk_config(&mut self, shared: &Shared, toast: Option<&str>) -> ReloadInfo {
        let text = match std::fs::read_to_string(&self.cfg_path) {
            Ok(t) => t,
            Err(e) => {
                let err = LoadError::new(LoadErrorKind::Read, format!("读取配置文件失败: {e}"));
                self.config_file = file_state(&self.cfg_path);
                self.parse_error = Some(err.clone());
                self.broadcast_config_changed(shared);
                return ReloadInfo {
                    config: self.config.clone(),
                    revision: self.config_revision,
                    warnings: self.warnings.clone(),
                    parse_error: Some(err),
                };
            }
        };
        let mut cfg: Config = match toml::from_str(&text) {
            Ok(c) => c,
            Err(e) => {
                let err = LoadError::new(LoadErrorKind::Parse, format!("解析配置失败: {e}"));
                self.config_file = file_state(&self.cfg_path);
                self.parse_error = Some(err.clone());
                self.broadcast_config_changed(shared);
                return ReloadInfo {
                    config: self.config.clone(),
                    revision: self.config_revision,
                    warnings: self.warnings.clone(),
                    parse_error: Some(err),
                };
            }
        };
        let warnings = config::sanitize(&mut cfg);
        let changed = cfg != self.config;
        self.config = cfg;
        self.warnings = warnings;
        self.parse_error = None;
        self.config_file = file_state(&self.cfg_path);
        self.config_revision += 1;
        self.broadcast_config_changed(shared);
        if changed && self.engine.is_running() {
            self.engine.stop();
            self.engine.start(self.config.clone());
            self.bump_log_epoch();
        }
        if let Some(msg) = toast {
            shared.broadcast(ServerMessage::Toast {
                tone: ToastTone::Ok,
                message: msg.into(),
            });
        }
        ReloadInfo {
            config: self.config.clone(),
            revision: self.config_revision,
            warnings: self.warnings.clone(),
            parse_error: None,
        }
    }

    fn poll_config_external(&mut self, shared: &Shared) {
        let cur = file_state(&self.cfg_path);
        if cur == self.config_file {
            return;
        }
        if let (Some(old), Some(new)) = (&self.config_file, &cur)
            && old.hash == new.hash
        {
            // 仅 mtime 变化（内容未变）：更新状态，不自触发重载。
            self.config_file = cur;
            return;
        }
        let info = self.apply_disk_config(shared, None);
        match &info.parse_error {
            None => shared.broadcast(ServerMessage::Toast {
                tone: ToastTone::Ok,
                message: "配置已被外部修改，已重新加载".into(),
            }),
            Some(e) => shared.broadcast(ServerMessage::Toast {
                tone: ToastTone::Warn,
                message: format!(
                    "配置文件已被外部修改但无法加载，已保留旧配置: {}",
                    e.message
                ),
            }),
        }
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
                    if self.parse_error.is_none() {
                        let mut cfg = self.config.clone();
                        cfg.general.sysproxy = false;
                        if self.commit_config(shared, cfg, false).is_ok() {
                            shared.broadcast(ServerMessage::Toast {
                                tone: ToastTone::Warn,
                                message: "系统代理已被其他程序接管，已自动关闭系统代理开关".into(),
                            });
                        }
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
            self.poll_config_external(shared);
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
        let raw = self.engine.snapshot();
        let current_logs = raw.logs.clone();
        self.sync_logs(shared, &current_logs);

        let timeline_due = self
            .last_timeline_flush
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1));
        if timeline_due {
            self.last_timeline_flush = Some(now);
            let wire = timeline_to_wire(self.engine.timeline_snapshot());
            *shared.timeline.lock().unwrap() = wire;
        }

        let mut snapshot = raw;
        snapshot.logs.clear();
        let update_wire = shared.update.lock().unwrap().wire();
        if self.last_update_wire.as_ref() != Some(&update_wire) {
            self.last_update_wire = Some(update_wire.clone());
            shared.broadcast(ServerMessage::UpdateProgress {
                update: update_wire.clone(),
            });
        }
        let sysproxy_active =
            proxyone_core::platform::sysproxy::is_active(&self.config.general.listen);
        let sig = ViewSig {
            phase: snapshot.phase,
            error: snapshot.error.clone(),
            active: snapshot.active.clone(),
            pool_job_seq: snapshot.pool.job_seq,
            pool_busy: snapshot.pool.busy,
            update: update_wire.clone(),
            sysproxy_on: self.sysproxy_on,
            sysproxy_active,
            tun_cap: self.tun_cap,
            tun_cap_disk: self.tun_cap_disk,
            autostart: self.autostart,
            config_revision: self.config_revision,
            log_epoch: self.log_epoch,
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
        };
        let state = StateResponse {
            runtime_view: view,
            config: self.config.clone(),
            cfg_path: self.cfg_path_string(),
            warnings: self.warnings.clone(),
            parse_error: self.parse_error.clone(),
            config_revision: self.config_revision,
            log_epoch: self.log_epoch,
        };
        *shared.cache.lock().unwrap() = state;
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
                            message: format!("v{tag} 已下载就绪，重启后生效"),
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
        if self.config.general.sysproxy != on && self.parse_error.is_some() {
            return Err(ProtocolError::failed(
                "配置尚未修复，请先使用「保存并应用」完成覆盖",
            ));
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
            let (_, rev) = self.commit_config(shared, cfg, false)?;
            rev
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
                return Err(ProtocolError::failed("TUN 模式仅支持 Linux"));
            }
            self.tun_cap = proxyone_core::platform::tun_embed::has_cap_net_admin();
            self.tun_cap_disk = proxyone_core::platform::tun_auth::file_has_tun_cap(&self.exe_path);
            if !self.tun_cap {
                let msg = if self.tun_cap_disk {
                    "已授予 cap_net_admin，请先重启后台服务（停止代理服务后再启动或重启系统服务）再开启 TUN 模式"
                } else {
                    "缺少 cap_net_admin：请先在设置页授权 TUN 权限并重启后台服务"
                };
                return Err(ProtocolError::failed(msg));
            }
        }
        if self.parse_error.is_some() {
            return Err(ProtocolError::failed(
                "配置尚未修复，请先使用「保存并应用」完成覆盖",
            ));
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
            Ok((restarted, revision)) => {
                if sysproxy_disabled {
                    self.sysproxy_on = false;
                    self.last_sysproxy_sync = Some(Instant::now());
                }
                Ok(ActionOutcomeWire {
                    restarted,
                    message: None,
                    revision,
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
                Ok((noop(self.config_revision), None))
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
                let (_, rev) =
                    self.persist_incidental(shared, &IncidentalChange::Theme(theme), false)?;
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
                let (_, rev) = self.persist_incidental(
                    shared,
                    &IncidentalChange::CloseHintShown(shown),
                    false,
                )?;
                Ok((
                    ActionOutcomeWire {
                        restarted: false,
                        message: None,
                        revision: rev,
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
                confirm_overwrite,
                restart_if_running,
                ..
            } => match self.save_config(
                shared,
                base_revision,
                &config,
                confirm_overwrite,
                restart_if_running,
            ) {
                Ok(outcome) => (ServerMessage::ConfigSaved { id, outcome }, None),
                Err(error) => (ServerMessage::Error { id, error }, None),
            },
            ClientMessage::ReloadConfig { .. } => {
                let info = self.apply_disk_config(shared, Some("已重新加载配置"));
                (
                    ServerMessage::Reloaded {
                        id,
                        config_revision: info.revision,
                        config: info.config,
                        warnings: info.warnings,
                        parse_error: info.parse_error,
                    },
                    None,
                )
            }
            ClientMessage::Action { action, .. } => match self.action(shared, action) {
                Ok((outcome, exit_code)) => (ServerMessage::ActionDone { id, outcome }, exit_code),
                Err(error) => (ServerMessage::Error { id, error }, None),
            },
            _ => (
                ServerMessage::Error {
                    id,
                    error: ProtocolError::new(ErrorCode::BadRequest, "不支持的请求类型"),
                },
                None,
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
        let dirty = shared.state_dirty.swap(false, Ordering::SeqCst);
        let due = now.duration_since(last) >= Duration::from_secs(1);
        if dirty || due {
            last = now;
            let view = shared.cache.lock().unwrap().runtime_view.clone();
            shared.broadcast(ServerMessage::StateEvent { view });
        }
    }
}

fn peer_uid_allowed(stream: &UnixStream) -> bool {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if ret != 0 {
        return false;
    }
    let my_uid = unsafe { libc::geteuid() };
    cred.uid == my_uid
}

fn handle_connection(
    read_stream: UnixStream,
    writer: Arc<Mutex<UnixStream>>,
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
                let _ = send_msg(
                    &writer,
                    &ServerMessage::Error {
                        id: 0,
                        error: ProtocolError::new(
                            ErrorCode::BadRequest,
                            format!("请求 JSON 无法解析: {e}"),
                        ),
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
                    },
                );
            }
            ClientMessage::Ping { id } => {
                let _ = send_msg(&writer, &ServerMessage::Pong { id });
            }
            ClientMessage::GetState { id } => {
                let state = shared.cache.lock().unwrap().clone();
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
            | ClientMessage::Action { .. } => {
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

fn accept_loop(listener: UnixListener, shared: Arc<Shared>, jobs: Sender<Job>) {
    loop {
        if shared.exit_requested.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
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

/// daemon 主入口：调用方已获取单实例锁与加载配置，返回进程退出码。
pub fn run(loaded: LoadedConfig, is_systemd: bool) -> i32 {
    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("proxyone"));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let daemon_instance = nanos ^ ((std::process::id() as u64) << 32);
    let cfg_path = loaded.path.clone();
    let shared = Arc::new(Shared::new(daemon_instance, &cfg_path));
    let mut core = DaemonCore::new(loaded, is_systemd, exe_path);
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
    if let Some(parent) = sock_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("[ERROR] 创建 IPC 目录 {} 失败: {e}", parent.display());
            shared.set_exit(1);
            return 1;
        }
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::remove_file(&sock_path);
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[ERROR] 绑定 IPC socket {} 失败: {e}", sock_path.display());
            shared.set_exit(1);
            return 1;
        }
    };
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
    let _ = std::fs::remove_file(&sock_path);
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

    #[test]
    fn file_state_hash_detects_content_change_and_ignores_mtime_only() {
        let dir = std::env::temp_dir().join(format!(
            "proxyone-daemon-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "hello").unwrap();
        let first = file_state(&path).unwrap();
        let again = file_state(&path).unwrap();
        assert_eq!(first.hash, again.hash);
        std::fs::write(&path, "hello2").unwrap();
        let changed = file_state(&path).unwrap();
        assert_ne!(first.hash, changed.hash);
        assert_ne!(first.len, changed.len);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
