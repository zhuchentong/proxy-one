//! GUI 后端抽象：Linux 走 daemon 本地 IPC（[`RemoteBackend`]），
//! Windows/兼容路径走进程内引擎（[`LocalBackend`]）。
//!
//! [`IncidentalChange`] / [`ReloadInfo`] 是 daemon 与本 crate 共用的配置变更描述，
//! 定义在 `proxyone-core`，这里 re-export 以保持 `client::IncidentalChange` 路径不变。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod config_cmd;
mod local;
#[cfg(unix)]
mod remote;

pub use config_cmd::{ImportReport, export_config, import_config};
pub use local::LocalBackend;
#[cfg(unix)]
pub use remote::RemoteBackend;

use proxyone_core::config::Config;
use proxyone_core::engine::{EngineHandle, Snapshot, TimelineCell};
use proxyone_protocol::{
    ActionOutcomeWire, DaemonNoticeKind, NoticeWire, StateResponse, ToastTone, UpdateStatusWire,
};

pub use proxyone_core::{IncidentalChange, ReloadInfo};
pub use proxyone_ipc::control_socket_path;
#[cfg(unix)]
pub use remote::{
    stop_daemon_direct, tray_open_config_direct, tray_test_all_direct, tray_toggle_engine_direct,
    tray_toggle_sysproxy_direct, tray_toggle_tun_direct,
};

/// 保存配置的结果。
///
/// - `restarted`：引擎原先在运行，已按新配置重启，现有连接已断开；
/// - `applied_live`：只改了转发规则，新规则已在运行中的引擎上即时生效，没有重启；
/// - `revision`：保存后配置库里的版本号，下一次保存要以它为基线。
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub restarted: bool,
    pub applied_live: bool,
    pub revision: u64,
}

#[derive(Debug, Clone)]
pub enum SaveError {
    Conflict(String),
    VersionMismatch(String),
    Message(String),
}

#[derive(Debug, Clone)]
pub struct ActionOutcome {
    pub restarted: bool,
    pub message: Option<String>,
    pub revision: u64,
}

impl From<ActionOutcomeWire> for ActionOutcome {
    fn from(w: ActionOutcomeWire) -> Self {
        Self {
            restarted: w.restarted,
            message: w.message,
            revision: w.revision,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeSummary {
    pub daemon_version: String,
    pub daemon_instance: u64,
    pub sysproxy_on: bool,
    pub tun_cap: bool,
    pub tun_cap_disk: bool,
    pub autostart: bool,
    pub update: UpdateStatusWire,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BackendEvent {
    Connected {
        first: bool,
        version_mismatch: Option<String>,
        state: StateResponse,
    },
    Disconnected,
    ConfigChanged {
        revision: u64,
        config: Config,
        cfg_path: String,
        warnings: Vec<String>,
    },
    Toast {
        tone: ToastTone,
        message: String,
    },
    DaemonNotice {
        kind: DaemonNoticeKind,
        message: String,
    },
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
#[allow(clippy::large_enum_variant)]
pub enum Backend {
    Local(LocalBackend),
    #[cfg(unix)]
    Remote(RemoteBackend),
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
impl Backend {
    /// 本地模式：本进程同时负责引擎与配置库。`engine` 由调用方创建，
    /// 配置库、当前配置与启动提示都来自 [`proxyone_core::store::Boot`]。
    pub fn local(engine: EngineHandle, boot: proxyone_core::store::Boot) -> Self {
        Backend::Local(LocalBackend::new(engine, boot))
    }

    #[cfg(unix)]
    pub fn remote() -> Self {
        Backend::Remote(RemoteBackend::new())
    }

    pub fn is_remote(&self) -> bool {
        match self {
            Backend::Local(_) => false,
            #[cfg(unix)]
            Backend::Remote(_) => true,
        }
    }

    pub fn connected(&self) -> bool {
        match self {
            Backend::Local(_) => true,
            #[cfg(unix)]
            Backend::Remote(r) => r.connected(),
        }
    }

    pub fn version_mismatch(&self) -> Option<String> {
        match self {
            Backend::Local(_) => None,
            #[cfg(unix)]
            Backend::Remote(r) => r.version_mismatch(),
        }
    }

    pub fn initial_state(&self) -> Option<StateResponse> {
        match self {
            Backend::Local(_) => None,
            #[cfg(unix)]
            Backend::Remote(r) => r.initial_state(),
        }
    }

    pub fn runtime_summary(&self) -> Option<RuntimeSummary> {
        match self {
            Backend::Local(_) => None,
            #[cfg(unix)]
            Backend::Remote(r) => r.runtime_summary(),
        }
    }

    pub fn update_status(&self) -> UpdateStatusWire {
        match self {
            Backend::Local(_) => UpdateStatusWire::default(),
            #[cfg(unix)]
            Backend::Remote(r) => r.update_status(),
        }
    }

    /// 远程后端每帧轮询：断线重连、日志/时间线同步与事件收集。
    pub fn poll(&mut self) -> Vec<BackendEvent> {
        match self {
            Backend::Local(_) => Vec::new(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                r.poll();
                r.take_events()
            }
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        match self {
            Backend::Local(l) => l.snapshot(),
            #[cfg(unix)]
            Backend::Remote(r) => r.snapshot(),
        }
    }

    pub fn timeline_snapshot(&self) -> Vec<Vec<TimelineCell>> {
        match self {
            Backend::Local(l) => l.timeline_snapshot(),
            #[cfg(unix)]
            Backend::Remote(r) => r.timeline_snapshot(),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.snapshot().phase,
            proxyone_core::engine::Phase::Running | proxyone_core::engine::Phase::Starting
        )
    }

    pub fn start(&mut self, cfg: Config) {
        match self {
            Backend::Local(l) => l.start(cfg),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::EngineStart);
            }
        }
    }

    pub fn stop(&mut self) {
        match self {
            Backend::Local(l) => l.stop(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::EngineStop);
            }
        }
    }

    pub fn test_all(&mut self) {
        match self {
            Backend::Local(l) => l.test_all(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::TestAll);
            }
        }
    }

    pub fn test_rule(&mut self, idx: usize) {
        match self {
            Backend::Local(l) => l.test_rule(idx),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::TestRule { idx });
            }
        }
    }

    pub fn refresh_pool(&mut self) {
        match self {
            Backend::Local(l) => l.refresh_pool(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::RefreshPool);
            }
        }
    }

    pub fn clear_logs(&mut self) {
        match self {
            Backend::Local(l) => l.clear_logs(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::ClearLogs);
            }
        }
    }

    pub fn reset_stats(&mut self) {
        match self {
            Backend::Local(l) => l.reset_stats(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(proxyone_protocol::Action::ResetStats);
            }
        }
    }

    pub fn save_config(
        &mut self,
        cfg: &Config,
        restart_if_running: bool,
    ) -> Result<SaveOutcome, SaveError> {
        match self {
            Backend::Local(l) => l.save_config(cfg, restart_if_running),
            #[cfg(unix)]
            Backend::Remote(r) => r.save_config(cfg, restart_if_running),
        }
    }

    pub fn persist_incidental(&mut self, change: &IncidentalChange) -> Result<u64, String> {
        match self {
            Backend::Local(l) => l.persist_incidental(change),
            #[cfg(unix)]
            Backend::Remote(r) => r.persist_incidental(change),
        }
    }

    /// 取回后台当前的配置与版本号（配置的唯一来源是配置库，保存撞车后用它重读）。
    pub fn reload_config(&mut self) -> Result<ReloadInfo, String> {
        match self {
            Backend::Local(l) => Ok(l.reload_config()),
            #[cfg(unix)]
            Backend::Remote(r) => r.reload_config(),
        }
    }

    /// 后台等着展示的提示（配置迁移的结果、降级期间被改过的旧文件等）。
    pub fn notices(&self) -> Vec<NoticeWire> {
        match self {
            Backend::Local(l) => l.notices(),
            #[cfg(unix)]
            Backend::Remote(r) => r.initial_state().map(|s| s.notices).unwrap_or_default(),
        }
    }

    /// 确认这些提示已看过，后台据此清除。
    pub fn notice_ack(&mut self, ids: &[i64]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        match self {
            Backend::Local(l) => l.notice_ack(ids),
            #[cfg(unix)]
            Backend::Remote(r) => r.notice_ack(ids),
        }
    }

    /// 配置数据库的位置；尚未连上后台时为 `None`。
    pub fn db_path(&self) -> Option<std::path::PathBuf> {
        match self {
            Backend::Local(l) => Some(l.db_path().to_path_buf()),
            #[cfg(unix)]
            Backend::Remote(r) => r
                .initial_state()
                .map(|s| std::path::PathBuf::from(s.cfg_path)),
        }
    }

    pub fn set_sysproxy(&mut self, _on: bool) -> Result<ActionOutcome, String> {
        match self {
            Backend::Local(_) => Err("本地模式由界面直接处理系统代理".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r
                .action(Action::SetSysproxy { on: _on })
                .map(ActionOutcome::from),
        }
    }

    pub fn set_tun(&mut self, _on: bool) -> Result<ActionOutcome, String> {
        match self {
            Backend::Local(_) => Err("本地模式由界面直接处理 TUN".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r
                .action(Action::SetTun { on: _on })
                .map(ActionOutcome::from),
        }
    }

    pub fn set_autostart(&mut self, _on: bool) -> Result<(), String> {
        match self {
            Backend::Local(_) => Err("本地模式由界面直接处理开机启动".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r.action(Action::SetAutostart { on: _on }).map(|_| ()),
        }
    }

    pub fn stop_daemon(&mut self) -> Result<(), String> {
        match self {
            Backend::Local(_) => Err("后台服务模式不可用".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r.action(Action::StopDaemon).map(|_| ()),
        }
    }

    pub fn restart_daemon(&mut self) -> Result<(), String> {
        match self {
            Backend::Local(_) => Err("后台服务模式不可用".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r.action(Action::RestartDaemon).map(|_| ()),
        }
    }

    pub fn check_update(&mut self, _manual: bool) -> Result<(), String> {
        match self {
            Backend::Local(_) => Err("本地模式由界面直接检查更新".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r
                .action(Action::CheckUpdate { manual: _manual })
                .map(|_| ()),
        }
    }

    pub fn download_update(&mut self) -> Result<(), String> {
        match self {
            Backend::Local(_) => Err("本地模式由界面直接下载更新".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r.action(Action::DownloadUpdate).map(|_| ()),
        }
    }

    pub fn install_update(&mut self) -> Result<(), String> {
        match self {
            Backend::Local(_) => Err("本地模式由界面直接安装更新".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r.action(Action::InstallUpdate).map(|_| ()),
        }
    }
}

#[cfg(unix)]
use proxyone_protocol::Action;
