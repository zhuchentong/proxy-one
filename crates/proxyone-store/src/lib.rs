//! 配置存储：把整份 [`Config`] 持久化到一个 SQLite 数据库文件。
//!
//! 数据库是配置的唯一事实来源；运行时各方读的仍是内存里的副本，由调用方在写入
//! 成功后同步。
//!
//! - `rules` / `upstreams`：一行一条，`position` 从 0 起连续，内容是 JSON；
//! - `settings`：常规、健康检查、更新、CF 优选池、TUN，每段一条 JSON；
//! - `meta`：键值（配置版本号、导入来源、迁移时间……）；
//! - `notices`：待界面展示、确认后清除的提示。
//!
//! 每次写入都是一个 `IMMEDIATE` 事务，配置版本号（`meta.revision`）在同一事务里
//! 递增。带版本号的写入在版本不符时整体失败（[`StoreError::Conflict`]），不会部分
//! 落盘；进程在事务提交前崩溃，重开后库仍是上一次提交的内容。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proxyone_types::config::{
    CfPool, Config, General, Health, RouteRule, SplitRouting, TunConfig, UpdateCfg, UpstreamConfig,
};
use rusqlite::OptionalExtension;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};

/// 库结构版本，记在 `user_version`；比它新的库只读打开。
pub const SCHEMA_VERSION: i32 = 1;

/// 另一个进程正好在写时最多等这么久（导出命令会在后台运行时读同一个库）。
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SETTINGS_SECTIONS: [&str; 6] = [
    "general",
    "health",
    "update",
    "cf_pool",
    "tun",
    "split_routing",
];

const SCHEMA_SQL: &str = "
CREATE TABLE rules (
    position INTEGER PRIMARY KEY,
    value    TEXT NOT NULL
);
CREATE TABLE upstreams (
    position INTEGER PRIMARY KEY,
    value    TEXT NOT NULL
);
CREATE TABLE settings (
    section TEXT PRIMARY KEY,
    value   TEXT NOT NULL
);
CREATE TABLE meta (
    name  TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE notices (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    text       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
";

/// 打开配置库失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// 文件存在，但不是完好的数据库：内容损坏、根本不是数据库，或结构版本为 0 却已有表。
    Corrupt(String),
    Io(String),
    Sqlite(String),
}

/// 读写配置库失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// 带来的版本号与库里的不符：库里已是 `actual`，调用方应重读后重试。
    Conflict {
        expected: u64,
        actual: u64,
    },
    /// 规则序号超出范围；`len` 是当前规则条数。
    NoRule {
        index: usize,
        len: usize,
    },
    /// 库不可写：结构版本比程序新，或是只读打开的。
    ReadOnly(String),
    /// 库里的内容解析不回配置类型。
    BadData(String),
    /// 等过 [`BUSY_TIMEOUT`] 仍被占用。
    Busy,
    Sqlite(String),
    Io(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Corrupt(why) => write!(f, "配置库已损坏（{why}）"),
            OpenError::Io(why) => write!(f, "访问配置库失败：{why}"),
            OpenError::Sqlite(why) => write!(f, "打开配置库失败：{why}"),
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Conflict { expected, actual } => write!(
                f,
                "配置刚被其他操作修改（期望版本 {expected}，当前 {actual}），请重读后重试"
            ),
            StoreError::NoRule { index, len } => {
                write!(f, "规则序号 {index} 不存在（当前共 {len} 条）")
            }
            StoreError::ReadOnly(why) => write!(f, "配置库不可写：{why}"),
            StoreError::BadData(why) => write!(f, "配置库内容无法解析：{why}"),
            StoreError::Busy => write!(f, "配置库正被占用，请稍后重试"),
            StoreError::Sqlite(why) => write!(f, "配置库操作失败：{why}"),
            StoreError::Io(why) => write!(f, "访问配置库失败：{why}"),
        }
    }
}

impl std::error::Error for OpenError {}
impl std::error::Error for StoreError {}

/// 从库里读出的一份配置，连同读到的版本号。
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub config: Config,
    pub revision: u64,
}

/// 一次写入之后的新规则表与新版本号。
#[derive(Debug, Clone, PartialEq)]
pub struct Updated {
    pub rules: Vec<RouteRule>,
    pub revision: u64,
}

/// 一条待展示的提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: i64,
    pub text: String,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
}

/// 一个打开的配置库。
///
/// 写入都经 `&mut self`，所以跨线程共享时由调用方放进互斥锁；每个连接各自持有
/// SQLite 的连接对象，不带内部锁（`NO_MUTEX`）。
pub struct Store {
    conn: Connection,
    path: PathBuf,
    /// 结构版本比程序新时为 `false`：可以读，不能写。
    writable: bool,
    schema_version: i32,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("writable", &self.writable)
            .field("schema_version", &self.schema_version)
            .finish()
    }
}

impl Store {
    /// 打开（必要时创建）配置库：设好日志模式，做完整性检查，按需建表或升级结构。
    ///
    /// 文件不存在时先建一个仅属主可读写的空文件再交给 SQLite，库文件从创建起
    /// 就是 0600（仅类 Unix）。已存在但权限更宽的文件会被收紧。
    pub fn open(path: &Path) -> Result<Store, OpenError> {
        create_private_file(path).map_err(open_io)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(path, flags).map_err(open_sql)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(open_sql)?;
        // WAL：读不阻塞写。导出命令会在后台运行时只读打开同一个库。
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .map_err(open_sql)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(OpenError::Sqlite(format!(
                "无法启用 WAL 日志模式（当前为 {mode}）"
            )));
        }
        // 每次提交都落盘：配置写入不频繁，值得换断电也不丢最后一次保存。
        conn.execute_batch("PRAGMA synchronous=FULL;")
            .map_err(open_sql)?;
        let check: String = conn
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(open_sql)?;
        if check != "ok" {
            return Err(OpenError::Corrupt(format!("完整性检查未通过：{check}")));
        }
        let has_tables: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table')",
                [],
                |r| r.get(0),
            )
            .map_err(open_sql)?;
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(open_sql)?;
        let version = match (version, has_tables) {
            (0, false) => {
                create_schema(&mut conn)?;
                SCHEMA_VERSION
            }
            (0, true) => {
                return Err(OpenError::Corrupt("结构版本为 0，但库里已有表".into()));
            }
            (version, _) => version,
        };
        let writable = if version > SCHEMA_VERSION {
            false
        } else {
            upgrade_schema(&mut conn, version)?;
            true
        };
        // 侧文件（-wal / -shm）此时可能已由 SQLite 建好，一并收紧。
        tighten_sidecars(path).map_err(open_io)?;
        Ok(Store {
            conn,
            path: path.to_path_buf(),
            writable,
            schema_version: version,
        })
    }

    /// 只读打开一个已存在的配置库。导出命令用；结构版本比程序新的库也只能这样读。
    pub fn open_readonly(path: &Path) -> Result<Store, OpenError> {
        if !path.is_file() {
            return Err(OpenError::Io(format!("{} 不存在", path.display())));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(open_sql)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(open_sql)?;
        let schema_version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(open_sql)?;
        Ok(Store {
            conn,
            path: path.to_path_buf(),
            writable: false,
            schema_version,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `false` 表示库只读（结构版本比程序新，或以只读方式打开）：能读，写入会失败。
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    pub fn schema_version(&self) -> i32 {
        self.schema_version
    }

    /// 库里的配置版本号；新库为 0。
    pub fn revision(&self) -> Result<u64, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row("SELECT value FROM meta WHERE name = 'revision'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(sql)?;
        Ok(raw.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    /// 读出整份配置。版本号与内容取自同一事务，两者一定对得上。
    pub fn load(&mut self) -> Result<Loaded, StoreError> {
        let tx = self.conn.transaction().map_err(sql)?;
        let config = read_config(&tx)?;
        let revision = read_revision(&tx)?;
        Ok(Loaded { config, revision })
    }

    /// 整份替换（桌面端「保存并应用」、迁移与导入）。
    pub fn replace_all(&mut self, config: &Config, base: Option<u64>) -> Result<u64, StoreError> {
        let tx = self.write_tx(base)?;
        write_settings(&tx, config)?;
        write_values(&tx, "upstreams", &json_upstreams(&config.upstreams)?)?;
        write_rules(&tx, &config.routes)?;
        let revision = bump_revision(&tx)?;
        tx.commit().map_err(sql)?;
        Ok(revision)
    }

    /// 改设置段（主题、系统代理开关这类小改动）。规则与上游另有入口，不会被这里动到。
    pub fn update_settings(
        &mut self,
        base: Option<u64>,
        edit: impl FnOnce(&mut Config),
    ) -> Result<(Config, u64), StoreError> {
        let tx = self.write_tx(base)?;
        let mut config = read_config(&tx)?;
        // 规则与上游只能走各自的入口：回调即使改了它们也不落盘，
        // 所以返回的是库里实际的内容。
        let (routes, upstreams) = (config.routes.clone(), config.upstreams.clone());
        edit(&mut config);
        config.routes = routes;
        config.upstreams = upstreams;
        write_settings(&tx, &config)?;
        let revision = bump_revision(&tx)?;
        tx.commit().map_err(sql)?;
        Ok((config, revision))
    }

    pub fn rules(&mut self) -> Result<Vec<RouteRule>, StoreError> {
        let tx = self.conn.transaction().map_err(sql)?;
        read_rules(&tx)
    }

    /// 在 `position` 插入一条规则；`None` 表示最前。序号超出范围时截到末尾。
    pub fn rule_insert(
        &mut self,
        position: Option<usize>,
        rule: &RouteRule,
        base: u64,
    ) -> Result<Updated, StoreError> {
        self.edit_rules(base, move |rules| {
            let at = position.unwrap_or(0).min(rules.len());
            rules.insert(at, rule.clone());
            Ok(())
        })
    }

    pub fn rule_update(
        &mut self,
        index: usize,
        rule: &RouteRule,
        base: u64,
    ) -> Result<Updated, StoreError> {
        let rule = rule.clone();
        self.edit_single_rule(base, index, move |rules| {
            check_index(rules, index)?;
            rules[index] = rule;
            Ok(())
        })
    }

    pub fn rule_delete(&mut self, index: usize, base: u64) -> Result<Updated, StoreError> {
        self.edit_rules(base, move |rules| {
            check_index(rules, index)?;
            rules.remove(index);
            Ok(())
        })
    }

    /// 把 `from` 位置的规则移到 `to`（按移除之后的序号计，超出范围时截到末尾）。
    pub fn rule_move(&mut self, from: usize, to: usize, base: u64) -> Result<Updated, StoreError> {
        self.edit_rules(base, move |rules| {
            check_index(rules, from)?;
            let rule = rules.remove(from);
            let at = to.min(rules.len());
            rules.insert(at, rule);
            Ok(())
        })
    }

    pub fn rule_set_enabled(
        &mut self,
        index: usize,
        on: bool,
        base: u64,
    ) -> Result<Updated, StoreError> {
        self.edit_single_rule(base, index, move |rules| {
            check_index(rules, index)?;
            rules[index].enabled = on;
            Ok(())
        })
    }

    /// 只更新一条规则的行（启用切换、单条编辑），避免整表 DELETE/重插。
    fn edit_single_rule(
        &mut self,
        base: u64,
        index: usize,
        edit: impl FnOnce(&mut Vec<RouteRule>) -> Result<(), StoreError>,
    ) -> Result<Updated, StoreError> {
        let tx = self.write_tx(Some(base))?;
        let mut rules = read_rules(&tx)?;
        edit(&mut rules)?;
        let value = encode_rule(&rules[index])?;
        tx.execute(
            "UPDATE rules SET value = ?1 WHERE position = ?2",
            params![value, index as i64],
        )
        .map_err(sql)?;
        let revision = bump_revision(&tx)?;
        tx.commit().map_err(sql)?;
        Ok(Updated { rules, revision })
    }

    fn edit_rules(
        &mut self,
        base: u64,
        edit: impl FnOnce(&mut Vec<RouteRule>) -> Result<(), StoreError>,
    ) -> Result<Updated, StoreError> {
        let tx = self.write_tx(Some(base))?;
        let mut rules = read_rules(&tx)?;
        edit(&mut rules)?;
        write_rules(&tx, &rules)?;
        let revision = bump_revision(&tx)?;
        tx.commit().map_err(sql)?;
        Ok(Updated { rules, revision })
    }

    pub fn notices(&self) -> Result<Vec<Notice>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, text, created_at FROM notices ORDER BY id")
            .map_err(sql)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Notice {
                    id: r.get(0)?,
                    text: r.get(1)?,
                    created_at: r.get(2)?,
                })
            })
            .map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql)?);
        }
        Ok(out)
    }

    /// 记一条提示，返回它的编号。不动配置版本号。
    pub fn add_notice(&mut self, text: &str) -> Result<i64, StoreError> {
        self.require_writable()?;
        let created_at = unix_now();
        self.conn
            .execute(
                "INSERT INTO notices(text, created_at) VALUES(?1, ?2)",
                params![text, created_at],
            )
            .map_err(sql)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// 清除已确认的提示。不动配置版本号。
    pub fn ack_notices(&mut self, ids: &[i64]) -> Result<(), StoreError> {
        self.require_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        for id in ids {
            tx.execute("DELETE FROM notices WHERE id = ?1", params![id])
                .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(())
    }

    pub fn meta_get(&mut self, name: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql)
    }

    /// 写一个键值。不动配置版本号：这里只放导入来源、迁移时间这类簿记信息。
    pub fn meta_set(&mut self, name: &str, value: &str) -> Result<(), StoreError> {
        self.require_writable()?;
        self.conn
            .execute(
                "INSERT INTO meta(name, value) VALUES(?1, ?2)
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value",
                params![name, value],
            )
            .map_err(sql)?;
        Ok(())
    }

    /// 做一份一致性备份：`path` 必须尚不存在。备份文件同样仅属主可读写。
    pub fn backup_to(&mut self, path: &Path) -> Result<(), StoreError> {
        if !self.conn.is_autocommit() {
            return Err(StoreError::Sqlite("备份不能在事务里进行".into()));
        }
        let target = path.to_string_lossy().into_owned();
        self.conn
            .execute("VACUUM INTO ?1", params![target])
            .map_err(sql)?;
        restrict_to_owner(path).map_err(io_err)?;
        Ok(())
    }

    /// 开一个写事务并核对版本号；不符时返回 [`StoreError::Conflict`]，事务随之回滚。
    fn write_tx(&mut self, base: Option<u64>) -> Result<Transaction<'_>, StoreError> {
        self.require_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        if let Some(expected) = base {
            let actual = read_revision(&tx)?;
            if expected != actual {
                return Err(StoreError::Conflict { expected, actual });
            }
        }
        Ok(tx)
    }

    fn require_writable(&self) -> Result<(), StoreError> {
        if self.writable {
            Ok(())
        } else if self.schema_version > SCHEMA_VERSION {
            Err(StoreError::ReadOnly(format!(
                "配置库的结构版本是 {}，本程序最高支持 {}，请升级程序",
                self.schema_version, SCHEMA_VERSION
            )))
        } else {
            Err(StoreError::ReadOnly("配置库是以只读方式打开的".into()))
        }
    }
}

/// 把文件权限收紧为「仅属主可读写」；已经更严时不动。返回是否修改了权限。
///
/// 仅类 Unix 有效；其他平台恒返回 `Ok(false)`。
pub fn restrict_to_owner(path: &Path) -> Result<bool, std::io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)?;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            return Ok(false);
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}

fn create_schema(conn: &mut Connection) -> Result<(), OpenError> {
    let defaults = Config::default();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(open_sql)?;
    tx.execute_batch(SCHEMA_SQL).map_err(open_sql)?;
    tx.execute("INSERT INTO meta(name, value) VALUES('revision', '0')", [])
        .map_err(open_sql)?;
    // 新库直接放一份完整的默认配置：读出来的永远是可直接运行的配置，
    // 不会出现「上游为空」这种半成品状态。
    let seeded = write_settings(&tx, &defaults)
        .and_then(|()| write_values(&tx, "upstreams", &json_upstreams(&defaults.upstreams)?))
        .and_then(|()| write_rules(&tx, &defaults.routes));
    seeded.map_err(|e| OpenError::Sqlite(e.to_string()))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(open_sql)?;
    tx.commit().map_err(open_sql)?;
    Ok(())
}

/// 结构版本低于程序：逐级升级，每级一个事务，级末写入新的 `user_version`。
///
/// 目前只有版本 1，循环体为空；新增版本时在这里补上对应步骤。
fn upgrade_schema(conn: &mut Connection, from: i32) -> Result<(), OpenError> {
    for version in from..SCHEMA_VERSION {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(open_sql)?;
        match version {
            // 0 → 1：首个版本，建表在 create_schema 里完成。
            0 => {}
            _ => unreachable!("未知的结构升级起点 {version}"),
        }
        tx.pragma_update(None, "user_version", version + 1)
            .map_err(open_sql)?;
        tx.commit().map_err(open_sql)?;
    }
    Ok(())
}

fn read_config(tx: &Transaction<'_>) -> Result<Config, StoreError> {
    let mut config = Config::default();
    for (section, value) in read_pairs(tx, "SELECT section, value FROM settings")? {
        apply_section(&mut config, &section, &value)?;
    }
    config.upstreams = read_upstreams(tx)?;
    config.routes = read_rules(tx)?;
    Ok(config)
}

fn read_rules(tx: &Transaction<'_>) -> Result<Vec<RouteRule>, StoreError> {
    let mut stmt = tx
        .prepare("SELECT value FROM rules ORDER BY position")
        .map_err(sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        let value = row.map_err(sql)?;
        out.push(
            serde_json::from_str(&value)
                .map_err(|e| StoreError::BadData(format!("rules 表有一行无法解析：{e}")))?,
        );
    }
    Ok(out)
}

fn read_revision(tx: &Transaction<'_>) -> Result<u64, StoreError> {
    let raw: Option<String> = tx
        .query_row("SELECT value FROM meta WHERE name = 'revision'", [], |r| {
            r.get(0)
        })
        .optional()
        .map_err(sql)?;
    raw.map(|v| {
        v.parse::<u64>()
            .map_err(|_| StoreError::BadData(format!("配置版本号不是整数：{v}")))
    })
    .transpose()
    .map(|v| v.unwrap_or(0))
}

fn bump_revision(tx: &Transaction<'_>) -> Result<u64, StoreError> {
    let current = read_revision(tx)?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| StoreError::BadData("配置版本号已溢出".into()))?;
    let used = tx
        .execute(
            "UPDATE meta SET value = ?1 WHERE name = 'revision'",
            params![next.to_string()],
        )
        .map_err(sql)?;
    if used == 0 {
        return Err(StoreError::BadData("库里缺少配置版本号".into()));
    }
    Ok(next)
}

fn write_settings(tx: &Transaction<'_>, config: &Config) -> Result<(), StoreError> {
    let existing: std::collections::HashMap<String, String> =
        read_pairs(tx, "SELECT section, value FROM settings")?
            .into_iter()
            .collect();
    let mut stmt = tx
        .prepare(
            "INSERT INTO settings(section, value) VALUES(?1, ?2)
             ON CONFLICT(section) DO UPDATE SET value = excluded.value",
        )
        .map_err(sql)?;
    for section in SETTINGS_SECTIONS {
        let value = section_json(config, section)?;
        if existing.get(section) == Some(&value) {
            continue;
        }
        stmt.execute(params![section, value]).map_err(sql)?;
    }
    Ok(())
}

fn encode_rule(rule: &RouteRule) -> Result<String, StoreError> {
    serde_json::to_string(rule).map_err(|e| StoreError::BadData(format!("规则无法编码：{e}")))
}

fn write_rules(tx: &Transaction<'_>, rules: &[RouteRule]) -> Result<(), StoreError> {
    let values = rules
        .iter()
        .map(encode_rule)
        .collect::<Result<Vec<_>, _>>()?;
    write_values(tx, "rules", &values)
}

fn json_upstreams(items: &[UpstreamConfig]) -> Result<Vec<String>, StoreError> {
    items
        .iter()
        .map(|item| {
            serde_json::to_string(item)
                .map_err(|e| StoreError::BadData(format!("上游无法编码：{e}")))
        })
        .collect()
}

fn write_values(tx: &Transaction<'_>, table: &str, values: &[String]) -> Result<(), StoreError> {
    let clear = format!("DELETE FROM {table}");
    tx.execute(&clear, []).map_err(sql)?;
    let insert = format!("INSERT INTO {table}(position, value) VALUES(?1, ?2)");
    let mut stmt = tx.prepare(&insert).map_err(sql)?;
    for (position, value) in values.iter().enumerate() {
        stmt.execute(params![position as i64, value]).map_err(sql)?;
    }
    Ok(())
}

fn read_upstreams(tx: &Transaction<'_>) -> Result<Vec<UpstreamConfig>, StoreError> {
    let mut stmt = tx
        .prepare("SELECT value FROM upstreams ORDER BY position")
        .map_err(sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        let value = row.map_err(sql)?;
        out.push(
            serde_json::from_str(&value)
                .map_err(|e| StoreError::BadData(format!("upstreams 表有一行无法解析：{e}")))?,
        );
    }
    Ok(out)
}

fn read_pairs(tx: &Transaction<'_>, sql_text: &str) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = tx.prepare(sql_text).map_err(sql)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(sql)?);
    }
    Ok(out)
}

fn section_json(config: &Config, section: &str) -> Result<String, StoreError> {
    let bad = |e: serde_json::Error| StoreError::BadData(format!("{section} 段无法编码：{e}"));
    let value = match section {
        "general" => serde_json::to_string(&config.general),
        "health" => serde_json::to_string(&config.health),
        "update" => serde_json::to_string(&config.update),
        "cf_pool" => serde_json::to_string(&config.cf_pool),
        "tun" => serde_json::to_string(&config.tun),
        "split_routing" => serde_json::to_string(&config.split_routing),
        _ => unreachable!("未知的设置段 {section}"),
    };
    value.map_err(bad)
}

fn apply_section(config: &mut Config, section: &str, value: &str) -> Result<(), StoreError> {
    let bad = |e: serde_json::Error| StoreError::BadData(format!("{section} 段无法解析：{e}"));
    match section {
        "general" => config.general = serde_json::from_str::<General>(value).map_err(bad)?,
        "health" => config.health = serde_json::from_str::<Health>(value).map_err(bad)?,
        "update" => config.update = serde_json::from_str::<UpdateCfg>(value).map_err(bad)?,
        "cf_pool" => config.cf_pool = serde_json::from_str::<CfPool>(value).map_err(bad)?,
        "tun" => config.tun = serde_json::from_str::<TunConfig>(value).map_err(bad)?,
        "split_routing" => {
            config.split_routing = serde_json::from_str::<SplitRouting>(value).map_err(bad)?;
        }
        // 不认识的段留给更新的程序：读的时候当它不存在，写的时候也不碰它。
        _ => {}
    }
    Ok(())
}

fn check_index(rules: &[RouteRule], index: usize) -> Result<(), StoreError> {
    if rules.get(index).is_none() {
        return Err(StoreError::NoRule {
            index,
            len: rules.len(),
        });
    }
    Ok(())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 文件不存在时建一个仅属主可读写的空文件，交给 SQLite 当新库。
#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// 把库文件和它的侧文件（`-wal` / `-shm`）收紧到 0600。
#[cfg(unix)]
fn tighten_sidecars(path: &Path) -> std::io::Result<()> {
    restrict_to_owner(path)?;
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let side = PathBuf::from(name);
        if side.exists() {
            restrict_to_owner(&side)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_sidecars(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn open_sql(e: rusqlite::Error) -> OpenError {
    // SQLITE_CORRUPT = 11，SQLITE_NOTADB（「不是一个数据库」）= 26。
    if let Some(f) = e.sqlite_error() {
        let primary = f.extended_code.get() & 0xff;
        if primary == 11 || primary == 26 {
            return OpenError::Corrupt(e.to_string());
        }
    }
    OpenError::Sqlite(e.to_string())
}

fn open_io(e: std::io::Error) -> OpenError {
    OpenError::Io(e.to_string())
}

fn sql(e: rusqlite::Error) -> StoreError {
    // SQLITE_BUSY = 5。
    if let Some(f) = e.sqlite_error()
        && f.extended_code.get() & 0xff == 5
    {
        return StoreError::Busy;
    }
    StoreError::Sqlite(e.to_string())
}

fn io_err(e: std::io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxyone_types::config::{RouteAction, RouteStrategy, UpstreamKind};
    use std::process::Command;

    /// 每个测试用例一个独立的临时目录。
    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "proxyone-store-{}-{name}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open(dir: &Path) -> Store {
        Store::open(&dir.join("config.db")).unwrap()
    }

    fn rule(host: &str) -> RouteRule {
        RouteRule {
            host: host.into(),
            ..RouteRule::default()
        }
    }

    /// 每一段都带上非默认值，保证往返比较有意义。
    fn sample() -> Config {
        let mut config = Config::default();
        config.general.theme = "dark".into();
        config.general.sysproxy = true;
        config.general.close_hint_shown = true;
        config.general.forward_log = !config.general.forward_log;
        config.upstreams = vec![
            UpstreamConfig {
                name: "a".into(),
                addr: "127.0.0.1:1080".into(),
                kind: UpstreamKind::Socks5,
                priority: 1,
                username: Some("user".into()),
                password: Some("secret".into()),
                enabled: true,
            },
            UpstreamConfig {
                name: "b".into(),
                addr: "127.0.0.1:8080".into(),
                kind: UpstreamKind::Auto,
                priority: 2,
                username: None,
                password: None,
                enabled: true,
            },
        ];
        config.split_routing.enabled = true;
        config.split_routing.update_interval_hours = 6;
        config.split_routing.gfwlist_url = Some("https://example.test/gfwlist.txt".into());
        config.routes = vec![
            RouteRule {
                action: RouteAction::Direct,
                ..rule("example.com")
            },
            RouteRule {
                port: Some(443),
                action: RouteAction::Cf,
                strategy: Some(RouteStrategy::Throughput),
                candidates: vec!["1.1.1.1".into(), "2606:4700::6810:84e5".into()],
                ..rule("api.example.com")
            },
            RouteRule {
                action: RouteAction::Proxy,
                upstream: "a".into(),
                enabled: false,
                ..rule("*.cdn.example.com")
            },
        ];
        config.tun.enabled = true;
        config.cf_pool.enabled = false;
        config
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn fresh_database_holds_defaults() {
        let dir = temp_dir("fresh");
        let mut store = open(&dir);
        assert_eq!(
            store.load().unwrap(),
            Loaded {
                config: Config::default(),
                revision: 0
            }
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn roundtrips_every_section() {
        let dir = temp_dir("roundtrip");
        let config = sample();
        let mut store = open(&dir);
        store.replace_all(&config, Some(0)).unwrap();
        drop(store);
        let mut store = open(&dir);
        assert_eq!(
            store.load().unwrap(),
            Loaded {
                config,
                revision: 1
            }
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn revision_conflict_leaves_data_untouched() {
        let dir = temp_dir("conflict");
        let mut store = open(&dir);
        store.replace_all(&sample(), Some(0)).unwrap();
        let other = Config::default();
        assert_eq!(
            store.replace_all(&other, Some(0)),
            Err(StoreError::Conflict {
                expected: 0,
                actual: 1
            })
        );
        assert_eq!(store.load().unwrap().config, sample());
        assert_eq!(store.replace_all(&other, Some(1)), Ok(2));
        // 不带版本号：无条件覆盖（迁移、导入走这条）。
        assert_eq!(store.replace_all(&sample(), None), Ok(3));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rule_operations_keep_positions_dense() {
        let dir = temp_dir("rules");
        let base = sample();
        let mut store = open(&dir);
        store.replace_all(&base, None).unwrap();
        let mut revision = 1;

        // 新规则默认插到最前。
        let added = rule("new.example");
        let updated = store.rule_insert(None, &added, revision).unwrap();
        assert_eq!(updated.rules[0], added);
        assert_eq!(updated.rules.len(), 4);
        revision = updated.revision;

        // 序号超出范围时截到末尾。
        let tail = rule("tail.example");
        let updated = store.rule_insert(Some(99), &tail, revision).unwrap();
        assert_eq!(updated.rules[4], tail);
        revision = updated.revision;

        let changed = RouteRule {
            port: Some(8443),
            ..rule("changed.example")
        };
        let updated = store.rule_update(1, &changed, revision).unwrap();
        assert_eq!(updated.rules[1], changed);
        revision = updated.revision;

        let updated = store.rule_move(0, 2, revision).unwrap();
        let hosts: Vec<&str> = updated.rules.iter().map(|r| r.host.as_str()).collect();
        assert_eq!(
            hosts,
            [
                "changed.example",
                "api.example.com",
                "new.example",
                "*.cdn.example.com",
                "tail.example"
            ]
        );
        revision = updated.revision;

        let updated = store.rule_set_enabled(4, false, revision).unwrap();
        assert!(!updated.rules[4].enabled);
        revision = updated.revision;

        let updated = store.rule_delete(0, revision).unwrap();
        assert_eq!(updated.rules.len(), 4);
        assert_eq!(updated.rules[0].host, "api.example.com");
        assert!(!updated.rules[3].enabled);
        assert_eq!(updated.revision, revision + 1);

        // 重开之后顺序与内容都保持，设置段没有被碰。
        drop(store);
        let mut store = open(&dir);
        let loaded = store.load().unwrap();
        assert_eq!(loaded.config.routes, updated.rules);
        assert_eq!(loaded.config.general, base.general);
        assert_eq!(loaded.config.upstreams, base.upstreams);
        assert_eq!(loaded.revision, updated.revision);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_rule_index_and_stale_revision_change_nothing() {
        let dir = temp_dir("bad-index");
        let mut store = open(&dir);
        store.replace_all(&sample(), None).unwrap();
        let revision = store.revision().unwrap();

        assert_eq!(
            store.rule_delete(7, revision),
            Err(StoreError::NoRule { index: 7, len: 3 })
        );
        assert_eq!(
            store.rule_update(3, &rule("x"), revision),
            Err(StoreError::NoRule { index: 3, len: 3 })
        );
        assert_eq!(
            store.rule_move(0, 0, revision + 5),
            Err(StoreError::Conflict {
                expected: revision + 5,
                actual: revision
            })
        );
        assert!(matches!(
            store.rule_insert(None, &rule("x"), revision + 5),
            Err(StoreError::Conflict { .. })
        ));
        assert_eq!(
            store.load().unwrap(),
            Loaded {
                config: sample(),
                revision
            }
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn update_settings_only_rewrites_settings() {
        let dir = temp_dir("settings");
        let base = sample();
        let mut store = open(&dir);
        store.replace_all(&base, None).unwrap();
        let (config, revision) = store
            .update_settings(Some(1), |config| config.general.theme = "light".into())
            .unwrap();
        assert_eq!(config.general.theme, "light");
        assert_eq!(config.routes, base.routes);
        assert_eq!(config.upstreams, base.upstreams);
        assert_eq!(revision, 2);

        // 回调即使动了规则或上游，也不会落盘：它们只能走各自的入口。
        let (config, _) = store
            .update_settings(None, |config| {
                config.routes.clear();
                config.upstreams.clear();
            })
            .unwrap();
        assert_eq!(config.routes, base.routes);
        assert_eq!(config.upstreams, base.upstreams);

        assert_eq!(
            store.update_settings(Some(1), |_| {}),
            Err(StoreError::Conflict {
                expected: 1,
                actual: 3
            })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn notices_survive_restart_until_acknowledged() {
        let dir = temp_dir("notices");
        let mut store = open(&dir);
        let first = store.add_notice("已从 config.toml 导入").unwrap();
        let second = store.add_notice("第二条").unwrap();
        assert_eq!(store.revision().unwrap(), 0, "提示不动配置版本号");
        drop(store);
        let mut store = open(&dir);
        let notices = store.notices().unwrap();
        assert_eq!(
            notices.iter().map(|n| n.id).collect::<Vec<_>>(),
            [first, second]
        );
        assert_eq!(notices[0].text, "已从 config.toml 导入");
        store.ack_notices(&[first]).unwrap();
        assert_eq!(store.notices().unwrap().len(), 1);
        store.ack_notices(&[first]).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn meta_roundtrip() {
        let dir = temp_dir("meta");
        let mut store = open(&dir);
        assert_eq!(store.meta_get("imported_from").unwrap(), None);
        store
            .meta_set("imported_from", "/home/u/.config/proxyone/config.toml")
            .unwrap();
        store
            .meta_set("imported_from", "/elsewhere/config.toml")
            .unwrap();
        assert_eq!(store.revision().unwrap(), 0);
        assert_eq!(
            store.meta_get("imported_from").unwrap().as_deref(),
            Some("/elsewhere/config.toml")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backup_is_an_identical_private_copy() {
        let dir = temp_dir("backup");
        let mut store = open(&dir);
        store.replace_all(&sample(), None).unwrap();
        let backup = dir.join("config.db.bak-1");
        store.backup_to(&backup).unwrap();
        assert!(backup.is_file());
        #[cfg(unix)]
        assert_eq!(mode(&backup), 0o600);
        let mut copy = Store::open_readonly(&backup).unwrap();
        assert_eq!(copy.load().unwrap().config, sample());
        // 目标已存在：失败，且不覆盖原文件。
        assert!(store.backup_to(&backup).is_err());
        assert!(matches!(
            Store::open_readonly(&dir.join("missing.db")),
            Err(OpenError::Io(_))
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn schema_from_the_future_is_readable_but_not_writable() {
        let dir = temp_dir("future");
        let path = dir.join("config.db");
        let mut store = open(&dir);
        store.replace_all(&sample(), None).unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);

        let mut store = open(&dir);
        assert!(!store.is_writable());
        assert_eq!(store.schema_version(), SCHEMA_VERSION + 1);
        assert_eq!(store.load().unwrap().config, sample());
        assert_eq!(
            store.replace_all(&Config::default(), None),
            Err(StoreError::ReadOnly(format!(
                "配置库的结构版本是 {}，本程序最高支持 {SCHEMA_VERSION}，请升级程序",
                SCHEMA_VERSION + 1
            )))
        );
        assert!(matches!(
            store.add_notice("x"),
            Err(StoreError::ReadOnly(_))
        ));
        assert!(matches!(
            store.rule_delete(0, 0),
            Err(StoreError::ReadOnly(_))
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_file_is_reported_as_corrupt() {
        let dir = temp_dir("corrupt");
        let path = dir.join("config.db");
        std::fs::write(&path, vec![0x5a; 4096]).unwrap();
        assert!(matches!(Store::open(&path), Err(OpenError::Corrupt(_))));
        // 空文件就是一个全新的库。
        std::fs::write(&path, []).unwrap();
        assert!(Store::open(&path).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_general_json_with_removed_keys_still_loads() {
        let dir = temp_dir("legacy-general");
        let path = dir.join("config.db");
        {
            let mut store = open(&dir);
            let config = Config {
                routes: vec![rule("localhost")],
                ..Config::default()
            };
            store.replace_all(&config, None).unwrap();
            // 模拟 0.5.5 及更早版本写下的 general 段（含已删除的 bypass_hosts）。
            store
                .conn
                .execute(
                    "UPDATE settings SET value = ?1 WHERE section = 'general'",
                    [r#"{"listen":"127.0.0.1:8888","bypass_hosts":["old.example"]}"#],
                )
                .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let loaded = store.load().unwrap().config;
        assert_eq!(loaded.general.listen, "127.0.0.1:8888");
        assert_eq!(loaded.routes, vec![rule("localhost")]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_owner_only_from_creation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let path = dir.join("config.db");
        let mut store = open(&dir);
        assert_eq!(mode(&path), 0o600);
        store.replace_all(&sample(), None).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{suffix}", path.display()));
            assert!(side.exists(), "{} 应已创建", side.display());
            assert_eq!(mode(&side), 0o600, "{} 应仅属主可读写", side.display());
        }
        drop(store);
        // 已存在但权限过宽：打开时收紧。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _store = open(&dir);
        assert_eq!(mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn restrict_to_owner_only_tightens() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("restrict");
        let path = dir.join("config.toml");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(restrict_to_owner(&path).unwrap());
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(!restrict_to_owner(&path).unwrap());
        assert_eq!(mode(&path), 0o400);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 子进程把一个写事务写到一半就 abort：重开后仍是上一次提交的内容。
    #[test]
    fn crash_before_commit_keeps_previous_data() {
        let dir = temp_dir("crash");
        let path = dir.join("config.db");
        let mut store = open(&dir);
        store.replace_all(&Config::default(), None).unwrap();
        drop(store);

        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::crash_child", "--nocapture"])
            .env("PROXYONE_STORE_CRASH_DB", &path)
            .env("PROXYONE_STORE_CRASH_BASE", "1")
            .status()
            .unwrap();
        assert!(!status.success(), "子进程应当以 abort 结束");

        let mut store = open(&dir);
        assert_eq!(
            store.load().unwrap(),
            Loaded {
                config: Config::default(),
                revision: 1
            }
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 只由 `crash_before_commit_keeps_previous_data` 拉起；平时直接通过。
    #[test]
    fn crash_child() {
        let Ok(path) = std::env::var("PROXYONE_STORE_CRASH_DB") else {
            return;
        };
        let base: u64 = std::env::var("PROXYONE_STORE_CRASH_BASE")
            .unwrap()
            .parse()
            .unwrap();
        let mut store = Store::open(Path::new(&path)).unwrap();
        let tx = store.write_tx(Some(base)).unwrap();
        write_settings(&tx, &sample()).unwrap();
        write_rules(&tx, &sample().routes).unwrap();
        bump_revision(&tx).unwrap();
        std::process::abort();
    }
}
