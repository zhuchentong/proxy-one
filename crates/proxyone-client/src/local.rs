//! 进程内后端：Windows 与兼容单进程模式使用，直接持有 [`EngineHandle`]。
//!
//! 配置的唯一来源是 SQLite 配置库（[`proxyone_core::store::Store`]），由本进程独占读写：
//! 每次保存都是一个事务，带版本检查，落盘成功后才更新内存，再按需重启引擎。

use std::path::{Path, PathBuf};

use proxyone_core::config;
use proxyone_core::engine::{
    EngineHandle, Phase, RoutePlan, Snapshot, TimelineCell, has_upstream, plan_route_with_upstreams,
};
use proxyone_core::store::{Boot, STORE_UNAVAILABLE_HINT, Store};
use proxyone_protocol::{NoticeWire, RuleLookupWire, SplitStatusWire, UpdateStatusWire};

use super::{IncidentalChange, ReloadInfo, SaveError, SaveOutcome};

pub struct LocalBackend {
    engine: EngineHandle,
    /// `None`：配置库不可用（迁移校验未通过，或由更新版本的程序创建且只读）。
    /// 此时按启动时读到的配置运行，保存会失败并提示原因。
    store: Option<Store>,
    db_path: PathBuf,
    /// 已落盘的配置，也是引擎当前使用的配置。
    persisted_cfg: config::Config,
    /// 配置库里的版本号，每次成功保存后由库返回；库不可用时恒为 0。
    revision: u64,
    /// 配置库里尚未确认的提示（每次确认后重新读取）。
    stored_notices: Vec<NoticeWire>,
    /// 只存在于内存里的提示（配置库不可用或只读时使用），id 为负数。
    mem_notices: Vec<(i64, String)>,
}

impl LocalBackend {
    pub fn new(engine: EngineHandle, boot: Boot) -> Self {
        let Boot {
            store,
            db_path,
            config,
            revision,
            log,
            warnings: _,
            pending_notices,
        } = boot;
        for line in log.iter().chain(pending_notices.iter()) {
            eprintln!("[提示] {line}");
        }
        Self::with_store(engine, store, db_path, config, revision, pending_notices)
    }

    fn with_store(
        engine: EngineHandle,
        store: Option<Store>,
        db_path: PathBuf,
        persisted_cfg: config::Config,
        revision: u64,
        pending_notices: Vec<String>,
    ) -> Self {
        let stored_notices = Self::read_notices(store.as_ref());
        let mem_notices = pending_notices
            .iter()
            .enumerate()
            .map(|(i, text)| (-(i as i64 + 1), text.clone()))
            .collect();
        Self {
            engine,
            store,
            db_path,
            persisted_cfg,
            revision,
            stored_notices,
            mem_notices,
        }
    }

    fn read_notices(store: Option<&Store>) -> Vec<NoticeWire> {
        store
            .and_then(|s| s.notices().ok())
            .map(|list| {
                list.into_iter()
                    .map(|n| NoticeWire {
                        id: n.id,
                        text: n.text,
                    })
                    .collect()
            })
            .unwrap_or_default()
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

    /// 保存配置；引擎运行中则应用新配置：只有转发规则变了就热更新，否则重启。
    pub fn save_config(
        &mut self,
        cfg: &config::Config,
        restart_if_running: bool,
    ) -> Result<SaveOutcome, SaveError> {
        let normalized =
            config::validate_split_routing(&cfg.split_routing).map_err(SaveError::Message)?;
        let mut cfg = cfg.clone();
        cfg.split_routing = normalized;
        let old = self.persisted_cfg.clone();
        let split_changed = old.split_routing != cfg.split_routing;
        let revision = self.write_config(&cfg)?;
        // 引擎运行且要求应用时，apply_config 会重载 split；其余路径（退出前只保存、
        // 引擎未运行）需要显式刷新 matcher，保证本地状态与持久化配置一致。
        if split_changed && (!restart_if_running || !self.engine.is_running()) {
            self.engine.reload_split(&cfg);
        }
        let (restarted, applied_live) = self.engine.apply_config(&old, &cfg, restart_if_running);
        Ok(SaveOutcome {
            restarted,
            applied_live,
            revision,
        })
    }

    /// 本地回退模式的只读自动分流状态：配置来自持久化快照，数据状态来自本地 matcher。
    pub fn split_status(&self) -> SplitStatusWire {
        let report = self.engine.split_matcher().snapshot().report.clone();
        SplitStatusWire {
            enabled: self.persisted_cfg.split_routing.enabled,
            auto_update: self.persisted_cfg.split_routing.auto_update,
            updating: false,
            gfwlist_loaded: report.gfwlist_loaded,
            geosite_loaded: report.geosite_loaded,
            geoip_loaded: report.geoip_loaded,
            gfwlist_entries: report.gfwlist_entries,
            geosite_entries: report.geosite_entries,
            data_version: report.data_version,
            last_update: report.last_update,
            last_attempt: None,
            last_error: None,
        }
    }

    /// 本地回退模式的选路查询：按已保存配置和当前 matcher 快照判断。
    pub fn rule_lookup(&self, host: &str, port: Option<u16>) -> Result<RuleLookupWire, String> {
        let matcher = self.engine.split_matcher();
        // 引擎运行中以运行时的启停状态为准（临时停用不写回配置）
        let live_upstream = if self.engine.is_running() {
            self.engine.snapshot().upstreams.iter().any(|u| !u.disabled)
        } else {
            has_upstream(&self.persisted_cfg)
        };
        let plan = plan_route_with_upstreams(
            &self.persisted_cfg.routes,
            &self.persisted_cfg,
            Some(&matcher),
            live_upstream,
            host,
            port.unwrap_or(443),
        );
        let (rule, action, source, detail) = match plan {
            RoutePlan::Rule { index, action } => {
                (Some(index), action, Some("manual".to_string()), None)
            }
            RoutePlan::DirectWithoutRule => (
                None,
                config::RouteAction::Direct,
                Some("no_upstream".to_string()),
                None,
            ),
            RoutePlan::Chain => (
                None,
                config::RouteAction::Proxy,
                Some("default".to_string()),
                None,
            ),
            RoutePlan::Split {
                action,
                source,
                detail,
            } => (None, action, Some(source.key().to_string()), detail),
        };
        Ok(RuleLookupWire {
            rule,
            action,
            engine_running: self.engine.is_running(),
            source,
            detail,
        })
    }

    /// 把配置写进配置库：一个事务，带版本检查。成功后才更新内存里的配置与版本号，
    /// 所以失败时引擎与界面看到的仍是上一次保存的内容。
    fn write_config(&mut self, cfg: &config::Config) -> Result<u64, SaveError> {
        let Some(store) = self.store.as_mut() else {
            return Err(SaveError::Message(STORE_UNAVAILABLE_HINT.into()));
        };
        let revision = store
            .replace_all(cfg, Some(self.revision))
            .map_err(|e| SaveError::Message(format!("保存配置失败: {e}")))?;
        self.persisted_cfg = cfg.clone();
        self.revision = revision;
        Ok(revision)
    }

    pub fn persist_incidental(&mut self, change: &IncidentalChange) -> Result<u64, String> {
        let mut snapshot = self.persisted_cfg.clone();
        // 启停开关按已保存配置的序号下发，落盘前先确认序号有效（apply_to 对越界是静默忽略的）
        if let IncidentalChange::UpstreamEnabled { index, .. } = change
            && snapshot.upstreams.get(*index).is_none()
        {
            return Err(format!(
                "上游序号 {index} 不存在（当前共 {} 个）",
                snapshot.upstreams.len()
            ));
        }
        change.apply_to(&mut snapshot);
        let old = self.persisted_cfg.clone();
        let revision = self.write_config(&snapshot).map_err(|e| match e {
            SaveError::Message(m) => m,
            other => format!("{other:?}"),
        })?;
        // 只有上游启停需要动运行中的引擎（拨开关，不重启）；其余即改即存的字段与选路无关
        if matches!(change, IncidentalChange::UpstreamEnabled { .. }) {
            self.engine.apply_config(&old, &snapshot, true);
        }
        Ok(revision)
    }

    /// 本地模式只有一个写入者，当前配置就是已落盘的配置。
    pub fn reload_config(&self) -> ReloadInfo {
        ReloadInfo {
            config: self.persisted_cfg.clone(),
            revision: self.revision,
            warnings: Vec::new(),
        }
    }

    pub fn notices(&self) -> Vec<NoticeWire> {
        let mut all = self.stored_notices.clone();
        all.extend(self.mem_notices.iter().map(|(id, text)| NoticeWire {
            id: *id,
            text: text.clone(),
        }));
        all
    }

    pub fn notice_ack(&mut self, ids: &[i64]) -> Result<(), String> {
        if let Some(store) = self.store.as_mut() {
            store
                .ack_notices(ids)
                .map_err(|e| format!("确认提示失败: {e}"))?;
            self.stored_notices = Self::read_notices(self.store.as_ref());
        }
        self.mem_notices.retain(|(id, _)| !ids.contains(id));
        Ok(())
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn update_status(&self) -> UpdateStatusWire {
        UpdateStatusWire::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxyone_core::config::Config;
    use proxyone_core::store;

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

    fn open(dir: &Path) -> (Store, PathBuf, config::Config, u64) {
        let db_path = dir.join("config.db");
        let mut store = Store::open(&db_path).unwrap();
        let store::Loaded { config, revision } = store.load().unwrap();
        (store, db_path, config, revision)
    }

    fn reopen(db_path: &Path) -> store::Loaded {
        let mut store = Store::open_readonly(db_path).unwrap();
        store.load().unwrap()
    }

    #[test]
    fn save_config_lands_in_the_database_and_bumps_the_revision() {
        let dir = temp_dir("save");
        let (store, db_path, cfg, revision) = open(&dir);
        let mut next = cfg.clone();
        next.general.theme = "light".into();
        let mut backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            Some(store),
            db_path.clone(),
            cfg,
            revision,
            Vec::new(),
        );
        let outcome = backend.save_config(&next, true).unwrap();
        // 引擎没在运行：不需要重启，也谈不上即时生效
        assert!(!outcome.restarted);
        assert!(!outcome.applied_live);
        assert_eq!(outcome.revision, revision + 1);
        drop(backend);
        let reloaded = reopen(&db_path);
        assert_eq!(reloaded.config, next);
        assert_eq!(reloaded.revision, revision + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_only_rules_updates_the_running_engine_without_a_restart() {
        let dir = temp_dir("hot");
        let (store, db_path, mut cfg, revision) = open(&dir);
        // 不碰外网：监听临时端口、没有上游、不开优选池
        cfg.general.listen = "127.0.0.1:0".into();
        cfg.upstreams.clear();
        cfg.cf_pool.enabled = false;
        let mut backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            Some(store),
            db_path.clone(),
            cfg.clone(),
            revision,
            Vec::new(),
        );
        backend.start(cfg.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backend.snapshot().phase != Phase::Running && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let listen = backend.snapshot().listen;

        let mut next = cfg.clone();
        next.routes.push(config::RouteRule {
            host: "example.com".into(),
            action: config::RouteAction::Direct,
            ..Default::default()
        });
        let outcome = backend.save_config(&next, true).unwrap();
        assert!(!outcome.restarted);
        assert!(outcome.applied_live);
        let snap = backend.snapshot();
        assert_eq!(snap.phase, Phase::Running);
        assert_eq!(snap.listen, listen, "只改规则不重启，监听地址不变");
        assert_eq!(
            snap.rules.len(),
            next.routes.len(),
            "运行中的引擎已经用上新规则表"
        );

        // 规则以外的字段也变了：照旧重启
        let mut other = next.clone();
        other.general.theme = "light".into();
        let outcome = backend.save_config(&other, true).unwrap();
        assert!(outcome.restarted);
        assert!(!outcome.applied_live);
        backend.stop();
        assert!(!backend.is_running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_incidental_uses_the_same_transaction() {
        let dir = temp_dir("incidental");
        let (store, db_path, cfg, revision) = open(&dir);
        let mut backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            Some(store),
            db_path.clone(),
            cfg.clone(),
            revision,
            Vec::new(),
        );
        let rev = backend
            .persist_incidental(&IncidentalChange::Theme("light".into()))
            .unwrap();
        assert_eq!(rev, revision + 1);
        assert_eq!(backend.reload_config().revision, rev);
        drop(backend);
        assert_eq!(
            reopen(&db_path).config.general.theme,
            "light",
            "即时保存的设置要落盘"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_revision_keeps_memory_and_database_unchanged() {
        let dir = temp_dir("stale");
        let (store, db_path, cfg, revision) = open(&dir);
        let mut backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            Some(store),
            db_path.clone(),
            cfg.clone(),
            revision,
            Vec::new(),
        );
        // 另一个连接抢先写了库（版本号前进）
        let mut other = Store::open(&db_path).unwrap();
        let mut ahead = cfg.clone();
        ahead.general.close_hint_shown = true;
        other.replace_all(&ahead, Some(revision)).unwrap();
        drop(other);
        let mut mine = cfg.clone();
        mine.general.theme = "light".into();
        let err = backend.save_config(&mine, false).unwrap_err();
        assert!(
            matches!(err, SaveError::Message(ref m) if m.starts_with("保存配置失败")),
            "{err:?}"
        );
        // 内存里的配置与版本号都没有动
        let current = backend.reload_config();
        assert_eq!(current.config, cfg);
        assert_eq!(current.revision, revision);
        let reloaded = reopen(&db_path);
        assert_eq!(reloaded.config, ahead);
        assert_eq!(reloaded.revision, revision + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_config_validates_and_normalizes_split_routing() {
        let dir = temp_dir("split-save");
        let (store, db_path, cfg, revision) = open(&dir);
        let mut backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            Some(store),
            db_path.clone(),
            cfg.clone(),
            revision,
            Vec::new(),
        );
        let mut bad = cfg.clone();
        bad.split_routing.gfwlist_url = Some("http://mirror.example/gfwlist.txt".into());
        let err = backend.save_config(&bad, false).unwrap_err();
        assert!(
            matches!(err, SaveError::Message(ref m) if m.contains("仅支持 https")),
            "{err:?}"
        );
        assert_eq!(backend.reload_config().revision, revision);

        let mut next = cfg.clone();
        next.split_routing.enabled = true;
        next.split_routing.auto_update = false;
        next.split_routing.update_interval_hours = 12;
        next.split_routing.gfwlist_url = Some("  https://mirror.example/gfwlist.txt  ".into());
        next.split_routing.country_mmdb_url = Some("   ".into());
        let outcome = backend.save_config(&next, false).unwrap();
        assert_eq!(outcome.revision, revision + 1);
        let status = backend.split_status();
        assert!(status.enabled);
        assert!(!status.auto_update);
        assert!(!status.updating);
        // 本机数据目录里可能已有历史规则文件；保存配置不应清空或加载它们，
        // 这里只断言没有触发更新尝试，不能断言 gfwlist_loaded 一定为 false。
        assert!(status.last_attempt.is_none());
        assert!(status.last_error.is_none());
        drop(backend);
        let reloaded = reopen(&db_path);
        assert_eq!(
            reloaded.config.split_routing.gfwlist_url.as_deref(),
            Some("https://mirror.example/gfwlist.txt")
        );
        assert_eq!(reloaded.config.split_routing.country_mmdb_url, None);
        assert_eq!(reloaded.config.split_routing.update_interval_hours, 12);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_rule_lookup_uses_saved_routes_and_fallbacks() {
        let dir = temp_dir("split-lookup");
        let db_path = dir.join("config.db");
        let mut cfg = Config::default();
        cfg.routes.clear();
        cfg.routes.push(config::RouteRule {
            host: "example.com".into(),
            action: config::RouteAction::Direct,
            ..Default::default()
        });
        let backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            None,
            db_path,
            cfg.clone(),
            0,
            Vec::new(),
        );
        let hit = backend.rule_lookup("example.com", Some(443)).unwrap();
        assert_eq!(hit.rule, Some(0));
        assert_eq!(hit.action, config::RouteAction::Direct);
        assert_eq!(hit.source.as_deref(), Some("manual"));
        assert!(!hit.engine_running);

        let chain = backend.rule_lookup("other.example", Some(443)).unwrap();
        assert_eq!(chain.rule, None);
        assert_eq!(chain.action, config::RouteAction::Proxy);
        assert_eq!(chain.source.as_deref(), Some("default"));

        let mut no_upstream = cfg;
        no_upstream.upstreams.clear();
        let backend = LocalBackend::with_store(
            EngineHandle::new(&no_upstream),
            None,
            dir.join("config2.db"),
            no_upstream.clone(),
            0,
            Vec::new(),
        );
        let miss = backend.rule_lookup("other.example", Some(443)).unwrap();
        assert_eq!(miss.rule, None);
        assert_eq!(miss.action, config::RouteAction::Direct);
        assert_eq!(miss.source.as_deref(), Some("no_upstream"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_database_saving_fails_and_notices_live_in_memory() {
        let dir = temp_dir("nodatabase");
        let db_path = dir.join("config.db");
        let cfg = Config::default();
        let mut backend = LocalBackend::with_store(
            EngineHandle::new(&cfg),
            None,
            db_path.clone(),
            cfg.clone(),
            0,
            vec!["已按默认配置运行".into(), "请运行 --import-config".into()],
        );
        let err = backend.save_config(&cfg, false).unwrap_err();
        assert!(matches!(err, SaveError::Message(ref m) if m == STORE_UNAVAILABLE_HINT));
        assert!(
            backend
                .persist_incidental(&IncidentalChange::CloseHintShown(true))
                .is_err()
        );
        assert_eq!(backend.db_path(), db_path);
        let ids: Vec<i64> = backend.notices().iter().map(|n| n.id).collect();
        assert_eq!(ids, [-1, -2]);
        backend.notice_ack(&[-1]).unwrap();
        let left = backend.notices();
        let left: Vec<&str> = left.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(left, ["请运行 --import-config"]);
        assert!(!db_path.exists(), "库不可用时不能顺手建出一个空库");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
