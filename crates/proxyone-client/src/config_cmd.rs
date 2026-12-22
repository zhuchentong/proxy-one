//! 命令行导入 / 导出配置的编排（`proxyone --import-config` / `--export-config`）。
//!
//! 后台服务是配置库的写入者：Linux 上它连得上就交给它做，导入后由它按「保存并
//! 应用」的路径生效；连不上才由命令行进程直接写库。直接写库之后再看单实例锁，
//! 提示是否有后台进程还拿着旧配置。Windows 没有后台服务，界面程序与无界面模式
//! 共用一把 `proxyone` 单实例锁，所以导入期间由命令行进程持有它。

use std::path::{Path, PathBuf};

use proxyone_core::store;
use proxyone_protocol::SaveOutcomeWire;

/// 导入的结果，供命令行打印。
#[derive(Debug)]
pub struct ImportReport {
    /// 被写入的配置库。
    pub db_path: PathBuf,
    /// 导入前留下的一致性备份。
    pub backup: Option<PathBuf>,
    pub revision: u64,
    pub warnings: Vec<String>,
    /// 只改了转发规则，已在运行中的引擎上即时生效。
    pub applied_live: bool,
    /// 引擎原先在运行，已按新配置重启。
    pub restarted: bool,
    /// 有后台进程正拿着旧配置在运行，重启后才生效。
    pub background_running: bool,
}

/// 导出：把配置库读出来写成 TOML，返回写好的文件。
pub fn export_config(to: &Path) -> Result<PathBuf, String> {
    store::export_config(to).map_err(|e| format!("{e:#}"))
}

/// 导入：交给后台服务（它在运行）或直接写配置库。
pub fn import_config(from: &Path) -> Result<ImportReport, String> {
    let from = absolute(from)?;
    import_config_at(&from)
}

/// 转成绝对路径：文件由后台服务进程读取，两边的工作目录可能不同。
fn absolute(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::path::absolute(path).map_err(|e| format!("无法确定 {} 的绝对路径：{e}", path.display()))
}

fn from_daemon(
    db_path: PathBuf,
    outcome: SaveOutcomeWire,
    warnings: Vec<String>,
    backup: Option<String>,
) -> ImportReport {
    ImportReport {
        db_path,
        backup: backup.map(PathBuf::from),
        revision: outcome.revision,
        warnings,
        applied_live: outcome.applied_live,
        restarted: outcome.restarted,
        background_running: false,
    }
}

/// 直接写配置库。`background_running` 由调用方判断（见各平台的 `import_config_at`）。
fn local_import(
    from: &Path,
    background_running: impl FnOnce() -> bool,
) -> Result<ImportReport, String> {
    let outcome = store::import_config(from).map_err(|e| format!("{e:#}"))?;
    let background_running = background_running();
    Ok(ImportReport {
        db_path: outcome.db_path,
        backup: outcome.backup,
        revision: outcome.revision,
        warnings: outcome.warnings,
        applied_live: false,
        restarted: false,
        background_running,
    })
}

#[cfg(unix)]
fn import_config_at(from: &Path) -> Result<ImportReport, String> {
    use proxyone_ipc::DirectClient;
    use proxyone_protocol::{ClientMessage, ServerMessage};

    if !daemon_is_listening() {
        // 后台服务没在跑：本进程直接写库；写完看单实例锁是否被某个后台进程占着。
        return local_import(from, || {
            proxyone_core::platform::instance::acquire("proxyone").is_none()
        });
    }

    // 后台服务在跑：只有它能让新配置生效，连不上或没确认结果都不退回直接写库。
    let mut client = DirectClient::connect().map_err(|e| {
        format!(
            "后台服务正在运行但无法通信，没有导入：{e}；请重启后台服务后重试（systemctl --user restart proxyone.service）"
        )
    })?;
    let db_path = client
        .state()
        .map(|s| PathBuf::from(s.cfg_path))
        .map_err(|e| format!("后台服务正在运行但无法通信，没有导入：{e}"))?;
    let reply = client.request(|id| ClientMessage::ImportConfig {
        id,
        path: from.to_string_lossy().into_owned(),
    });
    match reply {
        Ok(ServerMessage::Imported {
            outcome,
            warnings,
            backup,
            ..
        }) => Ok(from_daemon(db_path, outcome, warnings, backup)),
        Ok(ServerMessage::Error { error, .. }) => Err(error.message),
        Ok(_) => Err("后台服务返回了意外的响应，导入结果未知".into()),
        Err(e) => Err(format!("后台服务没有确认导入结果：{e}")),
    }
}

#[cfg(unix)]
fn daemon_is_listening() -> bool {
    std::os::unix::net::UnixStream::connect(proxyone_ipc::control_socket_path()).is_ok()
}

#[cfg(not(unix))]
fn import_config_at(from: &Path) -> Result<ImportReport, String> {
    // 界面程序与无界面模式共用 `proxyone` 单实例锁：拿不到说明有实例在运行。
    let _lock = proxyone_core::platform::instance::acquire("proxyone")
        .ok_or_else(|| String::from("proxyone 正在运行，请先退出后再导入配置"))?;
    local_import(from, || false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(restarted: bool, applied_live: bool) -> SaveOutcomeWire {
        SaveOutcomeWire {
            restarted,
            applied_live,
            revision: 7,
        }
    }

    #[test]
    fn daemon_report_carries_backup_and_how_the_config_took_effect() {
        let report = from_daemon(
            PathBuf::from("/data/config.db"),
            wire(false, true),
            vec!["已修正监听地址".into()],
            Some("/data/config.db.bak-1".into()),
        );
        assert_eq!(report.revision, 7);
        assert!(report.applied_live && !report.restarted);
        assert!(!report.background_running);
        assert_eq!(
            report.backup.as_deref(),
            Some(Path::new("/data/config.db.bak-1"))
        );
        assert_eq!(report.warnings, ["已修正监听地址"]);
    }

    #[test]
    fn daemon_report_without_a_backup_is_allowed() {
        let report = from_daemon(
            PathBuf::from("/data/config.db"),
            wire(true, false),
            vec![],
            None,
        );
        assert!(report.restarted);
        assert!(report.backup.is_none());
    }

    #[test]
    fn relative_paths_are_made_absolute() {
        let abs = absolute(Path::new("configs/backup.toml")).unwrap();
        assert!(abs.is_absolute(), "not absolute: {}", abs.display());
        assert!(
            abs.ends_with("configs/backup.toml"),
            "unexpected: {}",
            abs.display()
        );
    }

    #[test]
    fn absolute_paths_stay_as_given() {
        let given = Path::new(if cfg!(windows) {
            "C:\\cfg.toml"
        } else {
            "/etc/cfg.toml"
        });
        assert_eq!(absolute(given).unwrap(), given);
    }
}
