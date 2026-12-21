//! 进程内后端：Windows 与兼容单进程模式使用，直接持有 [`EngineHandle`]。
#![allow(dead_code)]

use std::path::PathBuf;

use proxyone_core::config;
use proxyone_core::engine::{EngineHandle, Phase, Snapshot, TimelineCell};
use proxyone_protocol::UpdateStatusWire;

use super::{IncidentalChange, SaveError, SaveOutcome};

pub struct LocalBackend {
    engine: EngineHandle,
    cfg_path: PathBuf,
    persisted_cfg: config::Config,
    parse_error: Option<config::LoadError>,
    parse_backup: Option<PathBuf>,
    revision: u64,
}

impl LocalBackend {
    pub fn new(
        engine: EngineHandle,
        cfg_path: PathBuf,
        persisted_cfg: config::Config,
        parse_error: Option<config::LoadError>,
    ) -> Self {
        Self {
            engine,
            cfg_path,
            persisted_cfg,
            parse_error,
            parse_backup: None,
            revision: 0,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.engine.snapshot()
    }

    pub fn timeline_snapshot(&self) -> Vec<Vec<TimelineCell>> {
        self.engine.timeline_snapshot()
    }

    pub fn start(&mut self, cfg: config::Config) {
        self.engine.start(cfg);
    }

    pub fn stop(&mut self) {
        self.engine.stop();
    }

    pub fn test_all(&mut self) {
        self.engine.test_all();
    }

    pub fn test_rule(&mut self, idx: usize) {
        self.engine.test_rule(idx);
    }

    pub fn refresh_pool(&mut self) {
        self.engine.refresh_pool();
    }

    pub fn clear_logs(&mut self) {
        self.engine.clear_logs();
    }

    pub fn reset_stats(&mut self) {
        self.engine.reset_stats();
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.engine.snapshot().phase,
            Phase::Running | Phase::Starting
        )
    }

    pub fn save_config(
        &mut self,
        cfg: &config::Config,
        confirm_overwrite: bool,
        restart_if_running: bool,
    ) -> Result<SaveOutcome, SaveError> {
        if self.parse_error.is_some() && !confirm_overwrite {
            return Err(SaveError::NeedsConfirm);
        }
        let mut backup = None;
        if self
            .parse_error
            .as_ref()
            .is_some_and(|e| e.kind == config::LoadErrorKind::Parse)
            && self.parse_backup.is_none()
            && self.cfg_path.exists()
        {
            let path = config::backup_file(&self.cfg_path)
                .map_err(|e| SaveError::Message(format!("备份原配置失败: {e:#}")))?;
            self.parse_backup = Some(path.clone());
            backup = Some(path);
        }
        config::save(&self.cfg_path, cfg).map_err(|e| SaveError::Message(format!("{e:#}")))?;
        self.persisted_cfg = cfg.clone();
        self.parse_error = None;
        self.parse_backup = None;
        self.revision += 1;
        let mut restarted = false;
        if restart_if_running && self.engine.is_running() {
            self.engine.stop();
            self.engine.start(cfg.clone());
            restarted = true;
        }
        Ok(SaveOutcome {
            backup,
            restarted,
            revision: self.revision,
        })
    }

    pub fn persist_incidental(&mut self, change: &IncidentalChange) -> Result<u64, String> {
        if self.parse_error.is_some() {
            return Err("配置尚未修复，请先使用「保存并应用」完成覆盖".into());
        }
        let mut snapshot = self.persisted_cfg.clone();
        change.apply_to(&mut snapshot);
        config::save(&self.cfg_path, &snapshot).map_err(|e| format!("保存设置失败: {e:#}"))?;
        self.persisted_cfg = snapshot;
        self.revision += 1;
        Ok(self.revision)
    }

    pub fn update_status(&self) -> UpdateStatusWire {
        UpdateStatusWire::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxyone_core::config::{Config, LoadError, LoadErrorKind};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "proxyone-local-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_config_requires_confirm_then_backs_up_and_bumps_revision() {
        let dir = temp_dir("confirm");
        let path = dir.join("config.toml");
        std::fs::write(&path, "not = valid toml [").unwrap();
        let cfg = Config::default();
        let parse_err = Some(LoadError::new(LoadErrorKind::Parse, "bad toml"));
        let mut backend = LocalBackend::new(
            EngineHandle::new(&cfg),
            path.clone(),
            cfg.clone(),
            parse_err,
        );
        assert!(matches!(
            backend.save_config(&cfg, false, false),
            Err(SaveError::NeedsConfirm)
        ));
        let outcome = backend.save_config(&cfg, true, false).unwrap();
        assert!(outcome.backup.as_ref().is_some_and(|p| p.exists()));
        assert_eq!(outcome.revision, 1);
        assert!(!outcome.restarted);
        // 已修复后无需再次确认，且即时保存继续递增 revision 并落盘
        let mut persisted = cfg.clone();
        persisted.general.theme = "light".into();
        let rev = backend
            .persist_incidental(&IncidentalChange::Theme("light".into()))
            .unwrap();
        assert_eq!(rev, 2);
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains("light"));
        let again = backend.save_config(&cfg, false, false).unwrap();
        assert_eq!(again.revision, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_incidental_rejects_when_config_unrepaired() {
        let dir = temp_dir("reject");
        let path = dir.join("config.toml");
        let cfg = Config::default();
        let parse_err = Some(LoadError::new(LoadErrorKind::Parse, "bad"));
        let mut backend = LocalBackend::new(EngineHandle::new(&cfg), path, cfg.clone(), parse_err);
        let err = backend
            .persist_incidental(&IncidentalChange::CloseHintShown(true))
            .unwrap_err();
        assert!(err.contains("配置尚未修复"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
