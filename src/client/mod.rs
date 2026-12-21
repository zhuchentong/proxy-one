//! GUI 后端抽象：Linux 走 daemon 本地 IPC（[`RemoteBackend`]），
//! Windows/兼容路径走进程内引擎（[`LocalBackend`]）。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod local;
#[cfg(unix)]
mod remote;

pub use local::LocalBackend;
#[cfg(unix)]
pub use remote::RemoteBackend;

use std::path::PathBuf;

use crate::config::{Config, LoadError};
use crate::engine::{EngineHandle, Snapshot, TimelineCell};
use crate::protocol::{
    ActionOutcomeWire, DaemonNoticeKind, StateResponse, ToastTone, UpdateStatusWire,
};

#[cfg(unix)]
pub use remote::{
    control_socket_path, stop_daemon_direct, tray_open_config_direct, tray_test_all_direct,
    tray_toggle_engine_direct, tray_toggle_sysproxy_direct, tray_toggle_tun_direct,
};

#[cfg(not(unix))]
pub fn control_socket_path() -> std::path::PathBuf {
    crate::config::default_config_path()
        .parent()
        .map(|p| p.join("control.sock"))
        .unwrap_or_else(|| std::path::PathBuf::from("control.sock"))
}

/// 即改即存的配置字段：由 App 映射为 daemon action 或 LocalBackend 落盘。
#[derive(Debug, Clone)]
pub enum IncidentalChange {
    Theme(String),
    Sysproxy(bool),
    Tun(bool),
    CloseHintShown(bool),
}

impl IncidentalChange {
    pub fn apply_to(&self, cfg: &mut Config) {
        match self {
            IncidentalChange::Theme(v) => cfg.general.theme = v.clone(),
            IncidentalChange::Sysproxy(v) => cfg.general.sysproxy = *v,
            IncidentalChange::Tun(v) => cfg.tun.enabled = *v,
            IncidentalChange::CloseHintShown(v) => cfg.general.close_hint_shown = *v,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub backup: Option<PathBuf>,
    pub restarted: bool,
    pub revision: u64,
}

#[derive(Debug, Clone)]
pub enum SaveError {
    NeedsConfirm,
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
pub struct ReloadInfo {
    pub config: Config,
    pub revision: u64,
    pub warnings: Vec<String>,
    pub parse_error: Option<LoadError>,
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
        parse_error: Option<LoadError>,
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
    pub fn local(
        engine: EngineHandle,
        cfg_path: PathBuf,
        persisted_cfg: Config,
        parse_error: Option<LoadError>,
    ) -> Self {
        Backend::Local(LocalBackend::new(
            engine,
            cfg_path,
            persisted_cfg,
            parse_error,
        ))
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
            crate::engine::Phase::Running | crate::engine::Phase::Starting
        )
    }

    pub fn start(&mut self, cfg: Config) {
        match self {
            Backend::Local(l) => l.start(cfg),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::EngineStart);
            }
        }
    }

    pub fn stop(&mut self) {
        match self {
            Backend::Local(l) => l.stop(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::EngineStop);
            }
        }
    }

    pub fn test_all(&mut self) {
        match self {
            Backend::Local(l) => l.test_all(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::TestAll);
            }
        }
    }

    pub fn test_rule(&mut self, idx: usize) {
        match self {
            Backend::Local(l) => l.test_rule(idx),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::TestRule { idx });
            }
        }
    }

    pub fn refresh_pool(&mut self) {
        match self {
            Backend::Local(l) => l.refresh_pool(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::RefreshPool);
            }
        }
    }

    pub fn clear_logs(&mut self) {
        match self {
            Backend::Local(l) => l.clear_logs(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::ClearLogs);
            }
        }
    }

    pub fn reset_stats(&mut self) {
        match self {
            Backend::Local(l) => l.reset_stats(),
            #[cfg(unix)]
            Backend::Remote(r) => {
                let _ = r.action(crate::protocol::Action::ResetStats);
            }
        }
    }

    pub fn save_config(
        &mut self,
        cfg: &Config,
        confirm_overwrite: bool,
        restart_if_running: bool,
    ) -> Result<SaveOutcome, SaveError> {
        match self {
            Backend::Local(l) => l.save_config(cfg, confirm_overwrite, restart_if_running),
            #[cfg(unix)]
            Backend::Remote(r) => r.save_config(cfg, confirm_overwrite, restart_if_running),
        }
    }

    pub fn persist_incidental(&mut self, change: &IncidentalChange) -> Result<u64, String> {
        match self {
            Backend::Local(l) => l.persist_incidental(change),
            #[cfg(unix)]
            Backend::Remote(r) => r.persist_incidental(change),
        }
    }

    pub fn reload_config(&mut self) -> Result<ReloadInfo, String> {
        match self {
            Backend::Local(_) => Err("本地模式无需重载".into()),
            #[cfg(unix)]
            Backend::Remote(r) => r.reload_config(),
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
use crate::protocol::Action;
