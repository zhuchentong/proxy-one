//! 配置数据库（SQLite）的定位、首次迁移与导入导出。
//!
//! 数据库本体在 `proxyone-store`（这里 re-export）。本模块负责三件事：
//!
//! - 第一次运行时找到 `config.db`；没有就把同一位置的 `config.toml` 搬进数据库，
//!   原文件一个字节都不改；
//! - 降级到旧版本期间手改过 `config.toml` 的话，升级回来时给出提示；
//! - `--export-config` / `--import-config` 两个命令的实现。
//!
//! 读 TOML 一律走只读的加载流程（解析 → 清洗 → 旧排除名单转规则），从不写回文件。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use proxyone_types::config::{General, LoadError, LoadErrorKind};

use super::config::{
    Config, candidate_paths, default_config_path, migrate_legacy_bypass, sanitize,
};

pub use proxyone_store::{
    Loaded, Notice, OpenError, SCHEMA_VERSION, Store, StoreError, Updated, restrict_to_owner,
};

pub const DB_FILE: &str = "config.db";

/// 配置库不可用（迁移时回读不一致，或损坏后无法重建）时，对「保存」类请求的统一答复。
pub const STORE_UNAVAILABLE_HINT: &str =
    "配置数据库不可用（迁移校验未通过或由更新版本的程序创建），无法保存；请查看后台服务的启动输出";

/// 配置库由更新版本的程序创建、当前程序只能读时，对「保存」类请求的统一答复。
pub const READ_ONLY_HINT: &str =
    "配置数据库由更新版本的程序创建，当前程序不能写入：请升级程序后再试";

/// `meta` 表里的键。
const META_IMPORTED_FROM: &str = "imported_from";
const META_IMPORTED_AT: &str = "imported_at";
const META_NOTICED_MTIME: &str = "noticed_mtime";
const META_CREATED_AT: &str = "created_at";
const META_CREATED_VERSION: &str = "created_version";

/// 启动时打开（必要时创建并迁移）配置库的结果。
#[derive(Debug)]
pub struct Boot {
    /// 配置库。`None` 表示数据库不可用：只能按 `config` 运行，保存会失败。
    pub store: Option<Store>,
    pub db_path: PathBuf,
    /// 当前生效的配置与版本号（数据库不可用时来自 TOML，版本号为 0）。
    pub config: Config,
    pub revision: u64,
    /// 启动后写进日志的说明（规范化告警、迁移记录等）。
    pub log: Vec<String>,
    /// 启动时配置被自动修正的说明（规范化告警、旧版排除名单迁移）。
    /// 界面展示到下一次保存为止，与旧版加载 `config.toml` 时的「配置已自动修正」一致。
    pub warnings: Vec<String>,
    /// 需要由调用方在内存里保管的提示：数据库不可用或只读时，提示没法落库。
    pub pending_notices: Vec<String>,
}

#[derive(Debug)]
pub enum BootError {
    /// 所有候选位置都建不了库，附每个位置的原因。
    NoLocation(Vec<String>),
    Open {
        path: PathBuf,
        source: OpenError,
    },
    Store {
        path: PathBuf,
        source: StoreError,
    },
    Io(String),
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootError::NoLocation(reasons) => write!(
                f,
                "找不到可以存放配置数据库（{DB_FILE}）的位置：\n{}",
                reasons.join("\n")
            ),
            BootError::Open { path, source } => {
                write!(f, "打开配置数据库 {} 失败：{source}", path.display())
            }
            BootError::Store { path, source } => {
                write!(f, "读取配置数据库 {} 失败：{source}", path.display())
            }
            BootError::Io(msg) => write!(f, "配置数据库出错：{msg}"),
        }
    }
}

impl std::error::Error for BootError {}

/// 只读加载一份 TOML 的结果。
#[derive(Debug, Clone)]
pub struct ParsedToml {
    pub config: Config,
    /// 加载期清洗告警（非法规则被丢弃/降级等）。
    pub warnings: Vec<String>,
    /// 由旧版排除名单转成规则的条数。
    pub migrated: usize,
}

/// `--import-config` 的结果。
#[derive(Debug)]
pub struct ImportOutcome {
    pub db_path: PathBuf,
    /// 导入前的一致性备份（第一次建库时没有）。
    pub backup: Option<PathBuf>,
    pub config: Config,
    pub revision: u64,
    pub warnings: Vec<String>,
    pub migrated: usize,
}

/// 配置库的候选位置，顺序与 `config.toml` 一致：程序所在目录 → 用户配置目录 →
/// 数据目录 → 当前工作目录；最后补上默认位置兜底。
pub fn db_candidates() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = candidate_paths()
        .iter()
        .map(|p| p.with_file_name(DB_FILE))
        .collect();
    let preferred = default_config_path().with_file_name(DB_FILE);
    if !v.contains(&preferred) {
        v.push(preferred);
    }
    v
}

/// 打开配置库；没有就创建，并把同位置的 `config.toml` 搬进来。
pub fn bootstrap() -> Result<Boot, BootError> {
    bootstrap_in(&db_candidates(), &candidate_paths(), &default_config_path())
}

fn bootstrap_in(
    dbs: &[PathBuf],
    tomls: &[PathBuf],
    default_toml: &Path,
) -> Result<Boot, BootError> {
    if let Some(path) = dbs.iter().find(|p| p.is_file()) {
        return open_existing(path, tomls);
    }
    let toml = tomls.iter().find(|p| p.is_file()).cloned();
    let mut failures = Vec::new();
    // 有 config.toml：就在它所在目录建库并迁移。
    if let (Some(src), Some(dir)) = (&toml, toml.as_ref().and_then(|p| p.parent())) {
        let path = dir.join(DB_FILE);
        match open_fresh(&path, Some(src.clone()), |a, b| a == b) {
            Ok(boot) => return Ok(boot),
            Err(BootError::Open {
                source: OpenError::Io(m),
                ..
            }) => failures.push(format!("{}：{m}", dir.display())),
            Err(e) => return Err(e),
        }
    }
    // 否则（或那个目录写不进）：默认位置，再依次试其余候选目录。
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = default_toml.parent() {
        dirs.push(d.to_path_buf());
    }
    for d in dbs.iter().filter_map(|p| p.parent()) {
        if !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_path_buf());
        }
    }
    for dir in dirs {
        if !ensure_dir(&dir) {
            failures.push(format!("{}：无法创建目录", dir.display()));
            continue;
        }
        let path = dir.join(DB_FILE);
        match open_fresh(&path, toml.clone(), |a, b| a == b) {
            Ok(boot) => return Ok(boot),
            Err(BootError::Open {
                source: OpenError::Io(m),
                ..
            }) => failures.push(format!("{}：{m}", dir.display())),
            Err(e) => return Err(e),
        }
    }
    Err(BootError::NoLocation(failures))
}

/// 已经有库：检查完整性、按需升级，处理降级期间的修改提示。
fn open_existing(path: &Path, tomls: &[PathBuf]) -> Result<Boot, BootError> {
    let store_err = |source| BootError::Store {
        path: path.to_path_buf(),
        source,
    };
    let mut opened = match Store::open_readonly(path) {
        Ok(ro) if ro.schema_version() > SCHEMA_VERSION => Opened {
            store: ro,
            log: Vec::new(),
            warnings: Vec::new(),
            mem_notices: Vec::new(),
        },
        Ok(mut ro) => {
            let mut log = Vec::new();
            if ro.schema_version() < SCHEMA_VERSION {
                // 升级前留一份一致性备份。
                let backup = super::config::backup_path(path);
                ro.backup_to(&backup).map_err(store_err)?;
                log.push(format!(
                    "升级配置数据库结构（{} → {SCHEMA_VERSION}）前已备份到 {}",
                    ro.schema_version(),
                    backup.display()
                ));
            }
            match Store::open(path) {
                Ok(store) => Opened {
                    store,
                    log,
                    warnings: Vec::new(),
                    mem_notices: Vec::new(),
                },
                Err(OpenError::Corrupt(_)) => return rebuild(path, tomls),
                Err(source) => {
                    return Err(BootError::Open {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
        Err(OpenError::Corrupt(_)) => return rebuild(path, tomls),
        Err(source) => {
            return Err(BootError::Open {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !opened.store.is_writable() {
        opened
            .notice(format!(
                "配置数据库由更新版本的程序创建（结构版本 {}），当前程序只能读取：请升级程序，在此之前修改配置不会生效",
                opened.store.schema_version()
            ))
            .map_err(store_err)?;
    }
    // 库里的配置应该是干净的（写进来的都经过规范化，旧版排除名单也已转成规则）。
    // 和以前的加载流程一样，每次打开再过一遍；万一有出入（例如建库后立刻崩溃），
    // 就地修正并记日志。
    if opened.store.is_writable() {
        let loaded = opened.store.load().map_err(store_err)?;
        let original = loaded.config;
        let mut config = original.clone();
        let warnings = sanitize(&mut config);
        let migrated = migrate_legacy_bypass(&mut config);
        if config != original {
            opened
                .store
                .replace_all(&config, Some(loaded.revision))
                .map_err(store_err)?;
            opened.log.extend(warnings.iter().cloned());
            opened.warnings = warnings;
            if migrated > 0 {
                opened.log.push(format!(
                    "已将 {} 条旧版排除名单迁移为直连规则（置于规则表顶部）",
                    migrated
                ));
                opened
                    .warnings
                    .push(format!("已将 {migrated} 条旧版排除名单迁移为直连规则"));
            }
        }
    }
    downgrade_hint(&mut opened).map_err(store_err)?;
    opened.into_boot(path, store_err)
}

/// 库损坏：改名留存，按「有 TOML 就迁移、否则默认配置」重建。
fn rebuild(path: &Path, tomls: &[PathBuf]) -> Result<Boot, BootError> {
    let aside = set_aside(path)?;
    let src = tomls.iter().find(|p| p.is_file()).cloned();
    let mut boot = open_fresh(path, src.clone(), |a, b| a == b)?;
    let rebuilt = match &src {
        Some(t) => format!("并已按 {} 重建", t.display()),
        None => "并已用默认配置重建".to_string(),
    };
    boot.log
        .push(format!("配置数据库损坏，已改名留存为 {}", aside.display()));
    if let Some(store) = boot.store.as_mut() {
        store
            .add_notice(&format!(
                "配置数据库损坏，已改名留存为 {}，{rebuilt}；损坏之后的数据在留存文件里",
                aside.display()
            ))
            .map_err(|source| BootError::Store {
                path: path.to_path_buf(),
                source,
            })?;
    }
    Ok(boot)
}

/// 当初导入的那个 `config.toml` 在导入之后被改过（降级期间手改）：提示一次。
fn downgrade_hint(opened: &mut Opened) -> Result<(), StoreError> {
    let Some(src) = opened.store.meta_get(META_IMPORTED_FROM)? else {
        return Ok(());
    };
    if src.is_empty() {
        return Ok(());
    }
    let imported_at: u64 = opened
        .store
        .meta_get(META_IMPORTED_AT)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let Ok(meta) = std::fs::metadata(&src) else {
        return Ok(());
    };
    let Some(mtime) = mtime_secs(&meta) else {
        return Ok(());
    };
    if mtime <= imported_at {
        return Ok(());
    }
    let noticed = opened
        .store
        .meta_get(META_NOTICED_MTIME)?
        .and_then(|v| v.parse().ok());
    if noticed == Some(mtime) {
        return Ok(());
    }
    opened.notice(format!(
        "{src} 在降级到旧版本期间被修改过。如需保留这些修改，请运行 `proxyone --import-config \"{src}\"`"
    ))?;
    if opened.store.is_writable() {
        opened
            .store
            .meta_set(META_NOTICED_MTIME, &mtime.to_string())?;
    }
    Ok(())
}

struct Opened {
    store: Store,
    log: Vec<String>,
    warnings: Vec<String>,
    /// 库只读时，提示只能放在内存里。
    mem_notices: Vec<String>,
}

impl Opened {
    fn notice(&mut self, text: impl Into<String>) -> Result<(), StoreError> {
        let text = text.into();
        if self.store.is_writable() {
            self.store.add_notice(&text)?;
        } else {
            self.mem_notices.push(text);
        }
        Ok(())
    }

    fn into_boot(
        mut self,
        db_path: &Path,
        store_err: impl Fn(StoreError) -> BootError,
    ) -> Result<Boot, BootError> {
        let loaded = self.store.load().map_err(store_err)?;
        Ok(Boot {
            store: Some(self.store),
            db_path: db_path.to_path_buf(),
            config: loaded.config,
            revision: loaded.revision,
            log: self.log,
            warnings: self.warnings,
            pending_notices: self.mem_notices,
        })
    }
}

/// 新建一个库并填入内容：给定 TOML 就迁移它，否则写入默认配置。
///
/// `consistent` 用来判断「写进去再读出来」是否还是同一份配置；生产环境就是相等比较。
fn open_fresh(
    db_path: &Path,
    toml: Option<PathBuf>,
    consistent: impl Fn(&Config, &Config) -> bool,
) -> Result<Boot, BootError> {
    let open_err = |source| BootError::Open {
        path: db_path.to_path_buf(),
        source,
    };
    let store_err = |source| BootError::Store {
        path: db_path.to_path_buf(),
        source,
    };
    let mut store = Store::open(db_path).map_err(open_err)?;
    let now = unix_now();
    store
        .meta_set(META_CREATED_AT, &now.to_string())
        .map_err(store_err)?;
    store
        .meta_set(
            META_CREATED_VERSION,
            proxyone_types::version::CURRENT_VERSION,
        )
        .map_err(store_err)?;

    let mut log = Vec::new();
    let Some(src) = toml else {
        // 没有可迁移的文件：默认配置。和以前的加载流程一样，默认排除名单
        // 转成置于规则表顶部的直连规则。
        let mut cfg = Config::default();
        sanitize(&mut cfg);
        migrate_legacy_bypass(&mut cfg);
        store.replace_all(&cfg, None).map_err(store_err)?;
        return Opened {
            store,
            log,
            warnings: Vec::new(),
            mem_notices: Vec::new(),
        }
        .into_boot(db_path, store_err);
    };

    let parsed = match read_toml_file(&src, MissingBypass::LegacyDefault) {
        Ok(parsed) => parsed,
        Err(e) => {
            // 读不出来就按默认配置运行——和全新安装时写进库的那份一致。
            let mut cfg = Config::default();
            sanitize(&mut cfg);
            migrate_legacy_bypass(&mut cfg);
            store.replace_all(&cfg, None).map_err(store_err)?;
            let mut opened = Opened {
                store,
                log,
                warnings: Vec::new(),
                mem_notices: Vec::new(),
            };
            opened
                .notice(format!(
                    "{} {}。已按默认配置运行；修好这个文件后运行 `proxyone --import-config \"{}\"` 即可导入",
                    src.display(),
                    describe_load_error(&e),
                    src.display()
                ))
                .map_err(|source| BootError::Store {
                    path: db_path.to_path_buf(),
                    source,
                })?;
            return opened.into_boot(db_path, store_err);
        }
    };
    let mut warnings = parsed.warnings.clone();
    log.extend(parsed.warnings.iter().cloned());
    if parsed.migrated > 0 {
        log.push(format!(
            "已将 {} 条旧版排除名单迁移为直连规则（置于规则表顶部）",
            parsed.migrated
        ));
        warnings.push(format!(
            "已将 {} 条旧版排除名单迁移为直连规则",
            parsed.migrated
        ));
    }
    store.replace_all(&parsed.config, None).map_err(store_err)?;
    let back = store.load().map_err(store_err)?;
    if !consistent(&back.config, &parsed.config) {
        // 写进去的和读出来的对不上：不能信任这个库。删掉刚建的文件，按 TOML 运行。
        drop(store);
        remove_db_files(db_path);
        return Ok(Boot {
            store: None,
            db_path: db_path.to_path_buf(),
            config: parsed.config,
            revision: 0,
            log,
            warnings,
            pending_notices: vec![format!(
                "配置写进数据库后校验不一致，已停用数据库并按 {} 运行；保存配置不会成功，请把这个问题报告给开发者",
                src.display()
            )],
        });
    }
    store
        .meta_set(META_IMPORTED_FROM, &src.display().to_string())
        .map_err(store_err)?;
    store
        .meta_set(META_IMPORTED_AT, &now.to_string())
        .map_err(store_err)?;
    if restrict_to_owner(&src).unwrap_or(false) {
        log.push(format!("已把 {} 的权限收紧为仅本人可读写", src.display()));
    }
    let mut opened = Opened {
        store,
        log,
        warnings,
        mem_notices: Vec::new(),
    };
    opened
        .notice(format!("已从 {} 导入配置，原文件保留未改动", src.display()))
        .map_err(store_err)?;
    opened.into_boot(db_path, store_err)
}

/// 把损坏的库连同侧文件改名留存，返回新名字。
fn set_aside(path: &Path) -> Result<PathBuf, BootError> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut target = path.with_file_name(format!("{DB_FILE}.corrupt.{stamp}"));
    let mut n = 1;
    while target.exists() {
        target = path.with_file_name(format!("{DB_FILE}.corrupt.{stamp}-{n}"));
        n += 1;
    }
    std::fs::rename(path, &target)
        .map_err(|e| BootError::Io(format!("把损坏的配置库 {} 改名失败：{e}", path.display())))?;
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", path.display()));
        if side.exists() {
            let to = PathBuf::from(format!("{}{suffix}", target.display()));
            let _ = std::fs::rename(&side, to);
        }
    }
    Ok(target)
}

fn remove_db_files(db_path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
    }
}

fn ensure_dir(dir: &Path) -> bool {
    if dir.is_dir() {
        return true;
    }
    let Some(parent) = dir.parent() else {
        return false;
    };
    // 只给最后一级目录设 0700；已有的上级目录不动。
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(dir).is_ok()
    }
    #[cfg(not(unix))]
    {
        std::fs::DirBuilder::new().create(dir).is_ok()
    }
}

fn mtime_secs(meta: &std::fs::Metadata) -> Option<u64> {
    let t = meta.modified().ok()?;
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// TOML 文件里没写 `general.bypass_hosts` 时按什么处理。
///
/// 数据结构本身没写就是空名单（见 `General::bypass_hosts`，配置经 IPC 送回时不能多出东西）；
/// 读文件时由调用方按场景决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingBypass {
    /// 按 0.2.x 的读法补上旧版默认名单，随后照旧转成置顶直连规则。用于把 0.2.x 的 `config.toml`
    /// 搬进配置库：搬进来的必须是 0.2.x 启动时会加载出来的那一份，升级前后的转发行为才一致。
    LegacyDefault,
    /// 就是空名单。用于导入文件：导出时空名单整个省略，原样导回去不能多出规则。
    Empty,
}

/// TOML 文本里是否明写了 `general.bypass_hosts`（三种写法都算：表内、点号键、内联表）。
fn toml_has_bypass_key(text: &str) -> bool {
    fn inner(text: &str) -> Option<bool> {
        let table = toml::from_str::<toml::Table>(text).ok()?;
        let general = table.get("general")?.as_table()?;
        Some(general.contains_key("bypass_hosts"))
    }
    // 能解析成配置的文本一定也能解析成表；解析失败只可能是文本本身有问题，交给后面的解析报错。
    inner(text).unwrap_or(false)
}

/// 只读地解析一份 TOML 文本：解析 → 清洗 → 旧排除名单转规则。不写任何文件。
pub fn parse_toml(text: &str, missing: MissingBypass) -> Result<ParsedToml, LoadError> {
    let mut config: Config =
        toml::from_str(text).map_err(|e| LoadError::new(LoadErrorKind::Parse, e.to_string()))?;
    if missing == MissingBypass::LegacyDefault && !toml_has_bypass_key(text) {
        config.general.bypass_hosts = General::default().bypass_hosts;
    }
    let warnings = sanitize(&mut config);
    let migrated = migrate_legacy_bypass(&mut config);
    Ok(ParsedToml {
        config,
        warnings,
        migrated,
    })
}

/// 只读地加载一个 TOML 文件。文件读不了或语法错误时返回 [`LoadError`]，什么都不改。
pub fn read_toml_file(path: &Path, missing: MissingBypass) -> Result<ParsedToml, LoadError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| LoadError::new(LoadErrorKind::Read, format!("读取失败: {e}")))?;
    parse_toml(&text, missing)
}

/// 把加载错误说成一句用户能看懂的话。
pub fn describe_load_error(e: &LoadError) -> String {
    match e.kind {
        LoadErrorKind::Parse => format!("语法错误：{}", squash(&e.message)),
        _ => squash(&e.message),
    }
}

/// TOML 的解析错误是多行英文技术信息：去掉源码框，压成一行，最多留两条。
fn squash(msg: &str) -> String {
    let is_frame = |l: &str| {
        l.starts_with("in `")
            || l.starts_with('"')
            || l.starts_with('^')
            || l.starts_with('|')
            || l.starts_with('┃')
            || (l.starts_with(|c: char| c.is_ascii_digit()) && l.contains(" | "))
    };
    let mut lines = msg
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_frame(l))
        .take(2);
    let first = lines.next().unwrap_or("").to_string();
    match lines.next() {
        Some(second) => format!("{first}（{second}）"),
        None => first,
    }
}

/// 导出：把配置库读出来写成 TOML。找不到数据库时报错，什么都不创建。
pub fn export_config(to: &Path) -> Result<PathBuf> {
    let db = db_candidates()
        .into_iter()
        .find(|p| p.is_file())
        .with_context(|| {
            format!(
                "没有找到配置数据库（{DB_FILE}）：请先启动一次 proxyone，或用 `--import-config` 建库"
            )
        })?;
    export_from(&db, to)
}

pub fn export_from(db: &Path, to: &Path) -> Result<PathBuf> {
    let mut store = Store::open_readonly(db)
        .with_context(|| format!("打开配置数据库 {} 失败", db.display()))?;
    let config = store.load()?.config;
    let text = toml::to_string_pretty(&config).context("序列化配置失败")?;
    write_private(to, text.as_bytes()).with_context(|| format!("写入 {} 失败", to.display()))?;
    Ok(to.to_path_buf())
}

/// 导入：读一份 TOML 写进配置库。文件读不了或有语法错误就拒绝，什么都不改。
///
/// 调用方负责让运行中的部分用上新配置（见 daemon 的 `ImportConfig`）。
pub fn import_config(from: &Path) -> Result<ImportOutcome> {
    import_file_into(&db_candidates(), &default_config_path(), from)
}

/// [`import_config`] 的本体，候选位置由调用方给出。
pub fn import_file_into(
    dbs: &[PathBuf],
    default_toml: &Path,
    source: &Path,
) -> Result<ImportOutcome> {
    let parsed = read_toml_file(source, MissingBypass::Empty).map_err(|e| {
        anyhow::anyhow!(
            "没有导入，什么都没改：{} {}",
            source.display(),
            describe_load_error(&e)
        )
    })?;
    // 与后台执行导入时一致：监听地址不合法就拒绝，什么都不改。
    crate::util::validate_listen(&parsed.config.general.listen)
        .map_err(|m| anyhow::anyhow!("没有导入，什么都没改：{} {m}", source.display()))?;
    import_into(dbs, default_toml, source, parsed)
}

/// 把已经解析好的配置写进库：找到或新建配置库，备份后整体替换。命令行 `--import-config` 走这里；
/// 后台执行 `ImportConfig` 时库已经打开，走 [`import_parsed`]。
pub fn import_into(
    dbs: &[PathBuf],
    default_toml: &Path,
    source: &Path,
    parsed: ParsedToml,
) -> Result<ImportOutcome> {
    let existing = dbs.iter().find(|p| p.is_file()).cloned();
    let (mut store, db_path, fresh) = match existing {
        Some(path) => (
            Store::open(&path)
                .with_context(|| format!("打开配置数据库 {} 失败", path.display()))?,
            path,
            false,
        ),
        None => {
            let mut last = None;
            let mut created = None;
            for dir in default_dirs(dbs, default_toml) {
                if !ensure_dir(&dir) {
                    last = Some(format!("{}：无法创建目录", dir.display()));
                    continue;
                }
                let path = dir.join(DB_FILE);
                match Store::open(&path) {
                    Ok(store) => {
                        created = Some((store, path));
                        break;
                    }
                    Err(e) => last = Some(format!("{}：{e}", dir.display())),
                }
            }
            let (store, path) = created.ok_or_else(|| {
                anyhow::anyhow!(
                    "找不到可以存放配置数据库（{DB_FILE}）的位置：{}",
                    last.unwrap_or_default()
                )
            })?;
            (store, path, true)
        }
    };
    if !store.is_writable() {
        bail!(
            "配置数据库由更新版本的程序创建（结构版本 {}），当前程序不能写入：请升级程序后再导入",
            store.schema_version()
        );
    }
    let backup = if fresh {
        None
    } else {
        let target = super::config::backup_path(&db_path);
        store
            .backup_to(&target)
            .with_context(|| format!("备份配置数据库到 {} 失败", target.display()))?;
        Some(target)
    };
    import_parsed(&mut store, source, &parsed)?;
    let loaded = store.load()?;
    Ok(ImportOutcome {
        db_path: db_path.to_path_buf(),
        backup,
        config: loaded.config,
        revision: loaded.revision,
        warnings: parsed.warnings,
        migrated: parsed.migrated,
    })
}

/// 把已经解析好的配置写进一个已打开的库（一致性备份由调用方先做好）：
/// 整体替换，并记下来源与时间，供「降级期间手改过」的提示使用。
pub fn import_parsed(
    store: &mut Store,
    source: &Path,
    parsed: &ParsedToml,
) -> Result<(), StoreError> {
    store.replace_all(&parsed.config, None)?;
    let source_text = std::fs::canonicalize(source)
        .unwrap_or_else(|_| source.to_path_buf())
        .display()
        .to_string();
    store.meta_set(META_IMPORTED_FROM, &source_text)?;
    store.meta_set(META_IMPORTED_AT, &unix_now().to_string())?;
    // 刚导入过：这份文件的修改时间不再算「降级期间手改」。
    store.meta_set(META_NOTICED_MTIME, "")?;
    Ok(())
}

fn default_dirs(dbs: &[PathBuf], default_toml: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = default_toml
        .parent()
        .map(Path::to_path_buf)
        .into_iter()
        .collect();
    for d in dbs.iter().filter_map(|p| p.parent()) {
        if !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_path_buf());
        }
    }
    dirs
}

/// 按 0600 写文件（含上游密码）。已存在的文件写完后也收紧到 0600。
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let existed = path.exists();
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        if existed {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = existed;
        std::fs::write(path, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "proxyone-store-bootstrap-{}-{}-{}",
                tag,
                std::process::id(),
                SEQ.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 候选位置都落在临时目录里，不碰真实的用户配置。
    fn layout(tmp: &TempDir) -> (Vec<PathBuf>, Vec<PathBuf>, PathBuf) {
        let dirs: Vec<PathBuf> = ["exe", "config", "data", "cwd"]
            .iter()
            .map(|d| tmp.path().join(d))
            .collect();
        let tomls: Vec<PathBuf> = dirs.iter().map(|d| d.join("config.toml")).collect();
        let dbs: Vec<PathBuf> = dirs.iter().map(|d| d.join(DB_FILE)).collect();
        (dbs, tomls.clone(), tomls[1].clone())
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn notices(boot: &Boot) -> Vec<String> {
        boot.store
            .as_ref()
            .unwrap()
            .notices()
            .unwrap()
            .into_iter()
            .map(|n| n.text)
            .collect()
    }

    fn all_notices(boot: &Boot) -> Vec<String> {
        let mut v = notices(boot);
        v.extend(boot.pending_notices.iter().cloned());
        v
    }

    fn reopen(dbs: &[PathBuf], tomls: &[PathBuf], default_toml: &Path) -> Boot {
        bootstrap_in(dbs, tomls, default_toml).unwrap()
    }

    fn set_mtime(path: &Path, t: SystemTime) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
    }

    const GOOD: &str = "[general]\nlisten = \"127.0.0.1:18899\"\n[update]\nauto_check = false\n\n[[upstreams]]\nname = \"a\"\naddr = \"127.0.0.1:1080\"\ntype = \"socks5\"\npriority = 1\n\n[[routes]]\nhost = \"example.com\"\naction = \"direct\"\n";

    #[test]
    fn fresh_without_toml_seeds_the_same_defaults_as_before() {
        let tmp = TempDir::new("fresh");
        let (dbs, tomls, default_toml) = layout(&tmp);
        let boot = reopen(&dbs, &tomls, &default_toml);
        let mut expected = Config::default();
        sanitize(&mut expected);
        migrate_legacy_bypass(&mut expected);
        assert_eq!(boot.config, expected);
        assert_eq!(boot.config.general.bypass_hosts, Vec::<String>::new());
        assert!(
            boot.config
                .routes
                .iter()
                .all(|r| r.action == proxyone_types::config::RouteAction::Direct)
        );
        assert_eq!(boot.db_path, dbs[1]);
        assert!(boot.store.as_ref().unwrap().is_writable());
        assert!(all_notices(&boot).is_empty(), "第一次安装不需要任何提示");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777u32;
            assert_eq!(mode(&dbs[1]), 0o600u32);
            assert_eq!(mode(&tmp.path().join("config")), 0o700u32);
        }
    }

    #[test]
    fn migrates_toml_without_touching_it() {
        let tmp = TempDir::new("migrate");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(&tomls[2], GOOD);
        let before = std::fs::read(&tomls[2]).unwrap();
        let boot = reopen(&dbs, &tomls, &default_toml);
        let expected = read_toml_file(&tomls[2], MissingBypass::LegacyDefault)
            .unwrap()
            .config;
        assert_eq!(boot.config, expected);
        assert_eq!(boot.db_path, dbs[2], "库建在 config.toml 所在目录");
        assert_eq!(
            std::fs::read(&tomls[2]).unwrap(),
            before,
            "原文件一个字节都不能变"
        );
        let n = all_notices(&boot);
        assert_eq!(n.len(), 1);
        assert!(
            n[0].contains("已从") && n[0].contains(&tomls[2].display().to_string()),
            "{n:?}"
        );
        let mut store = boot.store.unwrap();
        assert_eq!(
            store.meta_get(META_IMPORTED_FROM).unwrap().as_deref(),
            Some(tomls[2].display().to_string().as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&tomls[2]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "保留的 TOML 收紧为仅本人可读写");
        }
    }

    #[test]
    fn first_candidate_wins_for_db_and_for_toml() {
        let tmp = TempDir::new("order");
        let (dbs, tomls, default_toml) = layout(&tmp);
        // 「程序所在目录 / 工作目录」只是候选表里靠前的位置：有一份 TOML 在那里就用它。
        write(&tomls[0], GOOD);
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(boot.db_path, dbs[0]);
        // 之后用户目录里也有一份：已有库优先，不再迁移。
        write(&tomls[1], "[general]\nlisten = \"127.0.0.1:19999\"\n");
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(boot.db_path, dbs[0]);
        assert_eq!(boot.config.general.listen, "127.0.0.1:18899");
    }

    #[test]
    fn legacy_bypass_list_becomes_leading_direct_rules() {
        let tmp = TempDir::new("legacy");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(
            &tomls[1],
            "[general]\nlisten = \"127.0.0.1:18899\"\nbypass_hosts = [\"localhost\", \"*.corp\"]\n\n[[routes]]\nhost = \"example.com\"\naction = \"direct\"\n",
        );
        let boot = reopen(&dbs, &tomls, &default_toml);
        let hosts: Vec<&str> = boot.config.routes.iter().map(|r| r.host.as_str()).collect();
        assert_eq!(hosts, ["localhost", "*.corp", "example.com"]);
        assert!(
            boot.config.routes[..2]
                .iter()
                .all(|r| r.action == proxyone_types::config::RouteAction::Direct)
        );
        assert!(boot.log.iter().any(|l| l.contains("旧版排除名单")));
        // 再启动一次：不会再迁移一次。
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(boot.config.routes.len(), 3);
    }

    #[test]
    fn importing_a_toml_without_a_bypass_key_does_not_get_the_old_default_list() {
        // 0.2.x 存盘时会省略空的排除名单，本程序导出的文件也是这样。这类文件导入时
        // 不能被填回旧版默认名单，否则用户早已删掉的默认直连规则会回来。
        let parsed = parse_toml(GOOD, MissingBypass::Empty).unwrap();
        assert_eq!(parsed.migrated, 0);
        assert_eq!(parsed.config.routes.len(), 1);
        assert_eq!(parsed.config.general.bypass_hosts, Vec::<String>::new());
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    }

    #[test]
    fn migrating_a_toml_without_a_bypass_key_loads_what_0_2_x_loaded() {
        use proxyone_types::config::RouteAction;

        // 0.2.x 读 config.toml 时没写这个键就是旧版默认名单，启动时转成置顶直连规则。
        // 升级迁移搬进库的必须是那一份，升级前后的转发行为才一致。
        let parsed = parse_toml(GOOD, MissingBypass::LegacyDefault).unwrap();
        assert_eq!(parsed.migrated, 4);
        let hosts: Vec<_> = parsed
            .config
            .routes
            .iter()
            .map(|r| r.host.as_str())
            .collect();
        assert_eq!(
            hosts,
            ["localhost", "127.*", "::1", "192.168.*", "example.com"]
        );
        assert!(
            parsed.config.routes[..4]
                .iter()
                .all(|r| r.action == RouteAction::Direct)
        );
        assert_eq!(parsed.config.general.bypass_hosts, Vec::<String>::new());

        // 明写着（哪怕是空名单）就按文件；已有同 host 的规则时不重复加。
        let empty = parse_toml(
            "[general]\nbypass_hosts = []\n",
            MissingBypass::LegacyDefault,
        )
        .unwrap();
        assert_eq!(empty.migrated, 0);
        assert!(empty.config.routes.is_empty());
        let inline = parse_toml(
            "general = { bypass_hosts = [] }\n",
            MissingBypass::LegacyDefault,
        )
        .unwrap();
        assert_eq!(inline.migrated, 0);
        let dotted = parse_toml(
            "general.bypass_hosts = []\n[[routes]]\nhost = \"localhost\"\naction = \"direct\"\n",
            MissingBypass::LegacyDefault,
        )
        .unwrap();
        assert_eq!(dotted.migrated, 0);
        assert_eq!(dotted.config.routes.len(), 1);
    }

    #[test]
    fn upgrade_from_a_toml_without_the_bypass_key_keeps_the_rules_0_2_x_loaded() {
        let tmp = TempDir::new("legacy-default");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(&tomls[1], "[general]\nlisten = \"127.0.0.1:18899\"\n");
        let boot = reopen(&dbs, &tomls, &default_toml);
        let hosts: Vec<_> = boot.config.routes.iter().map(|r| r.host.clone()).collect();
        assert_eq!(hosts, ["localhost", "127.*", "::1", "192.168.*"]);
        assert!(
            boot.log.iter().any(|l| l.contains("4 条旧版排除名单")),
            "{:?}",
            boot.log
        );
        assert!(
            !std::fs::read_to_string(&tomls[1])
                .unwrap()
                .contains("routes")
        );

        // 之后以库为准：删掉这几条规则再启动，不会回来（0.2.x 每次启动都会补回来）。
        let mut store = boot.store.unwrap();
        let mut config = store.load().unwrap().config;
        config.routes.clear();
        store.replace_all(&config, None).unwrap();
        drop(store);
        let again = reopen(&dbs, &tomls, &default_toml);
        assert!(again.config.routes.is_empty());
    }

    #[test]
    fn sanitization_warnings_go_to_the_log_and_the_cleaned_config_is_stored() {
        let tmp = TempDir::new("sanitize");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(
            &tomls[1],
            "[general]\nlisten = \"127.0.0.1:18899\"\n\n[[routes]]\nhost = \"EXAMPLE.com.\"\naction = \"what\"\n",
        );
        let boot = reopen(&dbs, &tomls, &default_toml);
        // 没写排除名单的旧文件按 0.2.x 的读法补上默认名单，转出来的直连规则排在前面。
        assert!(
            boot.config.routes.iter().any(|r| r.host == "example.com"),
            "{:?}",
            boot.config.routes
        );
        assert!(
            boot.log.iter().any(|l| l.contains("未知动作")),
            "{:?}",
            boot.log
        );
        assert_eq!(
            boot.config,
            read_toml_file(&tomls[1], MissingBypass::LegacyDefault)
                .unwrap()
                .config
        );
    }

    #[test]
    fn broken_toml_runs_on_defaults_and_says_how_to_import() {
        let tmp = TempDir::new("broken");
        let (dbs, tomls, default_toml) = layout(&tmp);
        let broken = "[general]\nlisten = \"127.0.0.1:18899\nthis is not toml = =\n";
        write(&tomls[1], broken);
        let mut boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(std::fs::read_to_string(&tomls[1]).unwrap(), broken);
        let mut expected = Config::default();
        sanitize(&mut expected);
        migrate_legacy_bypass(&mut expected);
        assert_eq!(boot.config, expected);
        let n = all_notices(&boot);
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(
            n[0].contains("语法错误") && n[0].contains("--import-config"),
            "{n:?}"
        );
        // 提示确认后就不再出现。
        let mut store = boot.store.take().unwrap();
        let ids: Vec<i64> = store.notices().unwrap().into_iter().map(|n| n.id).collect();
        store.ack_notices(&ids).unwrap();
        assert!(store.notices().unwrap().is_empty());
    }

    #[test]
    fn readback_mismatch_disables_the_database_and_keeps_the_toml() {
        let tmp = TempDir::new("mismatch");
        let (dbs, tomls, _) = layout(&tmp);
        write(&tomls[1], GOOD);
        let boot = open_fresh(&dbs[1], Some(tomls[1].clone()), |_, _| false).unwrap();
        assert!(boot.store.is_none());
        assert!(!dbs[1].exists(), "校验不过的库不能留下");
        assert_eq!(
            boot.config,
            read_toml_file(&tomls[1], MissingBypass::LegacyDefault)
                .unwrap()
                .config
        );
        assert_eq!(std::fs::read_to_string(&tomls[1]).unwrap(), GOOD);
        assert!(
            boot.pending_notices[0].contains("校验不一致"),
            "{:?}",
            boot.pending_notices
        );
    }

    #[test]
    fn existing_database_wins_over_a_later_toml_edit_but_hints_once() {
        let tmp = TempDir::new("downgrade");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(&tomls[1], GOOD);
        let boot = reopen(&dbs, &tomls, &default_toml);
        boot.store.unwrap();
        // 降级期间手改：修改时间晚于导入时间。
        write(&tomls[1], "[general]\nlisten = \"127.0.0.1:19999\"\n");
        set_mtime(
            &tomls[1],
            SystemTime::now() + std::time::Duration::from_secs(5),
        );
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(
            boot.config.general.listen, "127.0.0.1:18899",
            "数据库优先，不自动合并"
        );
        let hints: Vec<String> = all_notices(&boot)
            .into_iter()
            .filter(|n| n.contains("降级到旧版本期间被修改过"))
            .collect();
        assert_eq!(hints.len(), 1, "{hints:?}");
        drop(boot);
        // 同一处修改只提示一次。
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(
            all_notices(&boot)
                .iter()
                .filter(|n| n.contains("降级到旧版本期间被修改过"))
                .count(),
            1
        );
        // 用户确认过提示。
        let mut boot = reopen(&dbs, &tomls, &default_toml);
        let mut store = boot.store.take().unwrap();
        let ids: Vec<i64> = store.notices().unwrap().into_iter().map(|n| n.id).collect();
        store.ack_notices(&ids).unwrap();
        drop(store);
        assert!(
            reopen(&dbs, &tomls, &default_toml)
                .store
                .as_ref()
                .unwrap()
                .notices()
                .unwrap()
                .is_empty()
        );
        // 导入之后不再提示。
        set_mtime(
            &tomls[1],
            SystemTime::now() - std::time::Duration::from_secs(3600),
        );
        let outcome = import_file_into(&dbs, &default_toml, &tomls[1]).unwrap();
        assert!(outcome.backup.is_some(), "导入前要备份");
        assert_eq!(outcome.config.general.listen, "127.0.0.1:19999");
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(boot.config.general.listen, "127.0.0.1:19999");
        assert!(all_notices(&boot).is_empty(), "{:?}", all_notices(&boot));
    }

    #[test]
    fn corrupt_database_is_set_aside_and_rebuilt_from_toml() {
        let tmp = TempDir::new("corrupt");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(&tomls[1], GOOD);
        drop(reopen(&dbs, &tomls, &default_toml));
        std::fs::write(&dbs[1], b"this is definitely not a sqlite file").unwrap();
        let boot = reopen(&dbs, &tomls, &default_toml);
        assert_eq!(
            boot.config,
            read_toml_file(&tomls[1], MissingBypass::LegacyDefault)
                .unwrap()
                .config
        );
        let aside: Vec<_> = std::fs::read_dir(tmp.path().join("config"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("config.db.corrupt."))
            .collect();
        assert_eq!(aside.len(), 1, "损坏的库要改名留存");
        let n = all_notices(&boot);
        assert!(
            n.iter()
                .any(|x| x.contains("损坏") && x.contains(&aside[0])),
            "{n:?}"
        );
        assert!(
            boot.log.iter().any(|l| l.contains("损坏")),
            "{:?}",
            boot.log
        );
    }

    #[test]
    fn schema_from_the_future_is_read_only_with_a_notice() {
        let tmp = TempDir::new("future");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(&tomls[1], GOOD);
        drop(reopen(&dbs, &tomls, &default_toml));
        let conn = rusqlite::Connection::open(&dbs[1]).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);
        let boot = reopen(&dbs, &tomls, &default_toml);
        let store = boot.store.as_ref().unwrap();
        assert!(!store.is_writable());
        assert_eq!(store.schema_version(), SCHEMA_VERSION + 1);
        assert_eq!(boot.config.general.listen, "127.0.0.1:18899");
        assert!(
            boot.pending_notices
                .iter()
                .any(|n| n.contains("更新版本的程序创建")),
            "{:?}",
            boot.pending_notices
        );
    }

    #[test]
    fn export_then_import_round_trips() {
        let tmp = TempDir::new("export");
        let (dbs, tomls, default_toml) = layout(&tmp);
        write(&tomls[1], GOOD);
        let boot = reopen(&dbs, &tomls, &default_toml);
        let original = boot.config.clone();
        drop(boot);
        let out = tmp.path().join("out.toml");
        export_from(&dbs[1], &out).unwrap();
        let exported = std::fs::read_to_string(&out).unwrap();
        assert!(
            exported.contains("listen = \"127.0.0.1:18899\""),
            "{exported}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // 空库导入导出的文件，得到同一份配置。
        let empty = layout(&TempDir::new("export-empty"));
        let outcome = import_into(
            &empty.0,
            &empty.2,
            &out,
            read_toml_file(&out, MissingBypass::Empty).unwrap(),
        )
        .unwrap();
        assert!(outcome.backup.is_none(), "第一次建库没有东西可备份");
        assert_eq!(outcome.config, original);
        // 已有库再导入：先备份。
        let again = import_into(
            &dbs,
            &default_toml,
            &out,
            read_toml_file(&out, MissingBypass::Empty).unwrap(),
        )
        .unwrap();
        let backup = again.backup.unwrap();
        assert!(
            backup.exists() && backup.to_string_lossy().contains("config.db.bak"),
            "{}",
            backup.display()
        );
        assert_eq!(again.config, original);
        // 语法错误的文件：拒绝导入，库不变。
        let bad = tmp.path().join("bad.toml");
        write(&bad, "listen = [");
        let err = import_file_into(&dbs, &default_toml, &bad)
            .unwrap_err()
            .to_string();
        assert!(err.contains("没有导入"), "{err}");
        assert_eq!(
            Store::open(&dbs[1]).unwrap().load().unwrap().config,
            original,
            "导入被拒绝时库不能变"
        );
    }

    #[test]
    fn export_without_a_database_is_an_error_and_creates_nothing() {
        let tmp = TempDir::new("no-export");
        let out = tmp.path().join("out.toml");
        let err = export_from(&tmp.path().join("missing.db"), &out)
            .unwrap_err()
            .to_string();
        assert!(err.contains("打开配置数据库"), "{err}");
        assert!(!out.exists(), "导出失败不能留下文件");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn nothing_is_writable_is_reported_with_every_location() {
        let tmp = TempDir::new("nowhere");
        // 用一个普通文件当「目录」，谁都建不了库。
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let dbs = vec![blocker.join(DB_FILE), blocker.join("sub").join(DB_FILE)];
        let tomls = vec![blocker.join("config.toml")];
        let default_toml = blocker.join("config.toml");
        let err = bootstrap_in(&dbs, &tomls, &default_toml).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("找不到可以存放配置数据库"), "{text}");
        assert!(text.contains("blocker"), "{text}");
    }

    #[test]
    fn load_errors_are_described_in_one_line() {
        let e = read_toml_file(
            Path::new("/definitely/missing/config.toml"),
            MissingBypass::Empty,
        )
        .unwrap_err();
        assert_eq!(e.kind, LoadErrorKind::Read);
        assert!(describe_load_error(&e).starts_with("读取失败"));
        let e = parse_toml("listen = [\n", MissingBypass::Empty).unwrap_err();
        assert_eq!(e.kind, LoadErrorKind::Parse);
        let d = describe_load_error(&e);
        assert!(d.starts_with("语法错误") && !d.contains('\n'), "{d}");
    }
}
