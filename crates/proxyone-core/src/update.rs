//! 自动更新：GitHub Releases 版本检查、经网关优先的下载与原子替换。
//!
//! - 更新源 = `CARGO_PKG_REPOSITORY` 指向仓库的 latest release（不含预发布），
//!   资产为裸 `proxyone.exe` / `proxyone-linux-x64` + 对应 `.sha256`
//!   （见 .github/workflows/ci.yml）。
//! - 版本检查先问 GitHub API；API 不可用（最常见是未认证限额 60 次/时/IP 被共享
//!   出口用尽，返回 403）时改走发布页跳转，不占 API 限额（见 [`latest_release`]）。
//! - HTTPS 走 [`crate::httpc`]（native-tls，证书校验用系统信任库）。
//! - 下载通道优先经本网关自身（享受上游故障切换），失败回退直连。
//! - 替换利用「Windows 允许改名运行中的 exe」：校验通过的字节先写成
//!   `<exe>.new`，再 当前 exe → `.old`、`.new` → 当前名、分离重启；
//!   `.old`/`.new` 残留由下次启动清理。

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::httpc::{get_follow, get_no_follow};

/// 自动检查节流：更新源不是本程序独占的配额，24h 一次足够
pub const CHECK_INTERVAL_SECS: u64 = 24 * 3600;
/// 版本号单一来源：`proxyone_types::version::CURRENT_VERSION`（workspace 版本继承）。
pub use proxyone_types::version::CURRENT_VERSION;
/// Release 资产名（见 .github/workflows/ci.yml，按平台筛选）
#[cfg(windows)]
const EXE_ASSET: &str = "proxyone.exe";
#[cfg(windows)]
const SHA_ASSET: &str = "proxyone.exe.sha256";
#[cfg(not(windows))]
const EXE_ASSET: &str = "proxyone-linux-x64";
#[cfg(not(windows))]
const SHA_ASSET: &str = "proxyone-linux-x64.sha256";

// ---------- 版本比较 ----------

/// "v0.1.0"/"0.2" → (0,1,0)/(0,2,0)；预发布后缀（如 0.3.0-rc.1）无法解析为
/// 纯数字 → None，被视为「不可比较」，因此预发布版本永远不会推给正式版用户。
fn parse_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let t = tag.trim().trim_start_matches(['v', 'V']);
    if t.is_empty() {
        return None;
    }
    let mut parts = t.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Ok(0), |s| s.parse()).ok()?;
    let patch = parts.next().map_or(Ok(0), |s| s.parse()).ok()?;
    Some((major, minor, patch))
}

/// remote 是否比当前版本新
pub fn is_newer(remote: &str) -> bool {
    match (parse_tag(remote), parse_tag(CURRENT_VERSION)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

/// 仓库标识 `owner/repo`（更新源固定来自 `CARGO_PKG_REPOSITORY` 指向的仓库）。
fn repo_slug() -> &'static str {
    let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
    repo.rsplit_once("github.com/").map_or(repo, |(_, s)| s)
}

fn api_url() -> String {
    format!(
        "https://api.github.com/repos/{}/releases/latest",
        repo_slug()
    )
}

/// 发布页的「最新版本」入口：302 跳到 `releases/tag/<tag>`，普通网页请求，不占 API 限额。
fn releases_page() -> String {
    format!("https://github.com/{}/releases/latest", repo_slug())
}

/// Release 资产的固定下载地址（资产名见 .github/workflows/ci.yml）。
fn asset_url(tag: &str, name: &str) -> String {
    format!(
        "https://github.com/{}/releases/download/{tag}/{name}",
        repo_slug()
    )
}

// ---------- GitHub API ----------

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    assets: Vec<GhAsset>,
}

/// 可更新版本：exe 与 sha256 两个裸资产必须同时存在
#[derive(Clone)]
pub struct Release {
    pub tag: String,
    pub(crate) exe_url: String,
    pub(crate) sha_url: String,
    pub size: u64,
}

fn pick_assets(rel: &GhRelease) -> Option<Release> {
    let exe = rel.assets.iter().find(|a| a.name == EXE_ASSET)?;
    let sha = rel.assets.iter().find(|a| a.name == SHA_ASSET)?;
    Some(Release {
        tag: rel.tag_name.clone(),
        exe_url: exe.browser_download_url.clone(),
        sha_url: sha.browser_download_url.clone(),
        size: exe.size,
    })
}

/// 查询最新 release。Ok(None) = 仓库尚无发布（404）或资产不全；
/// 其余视为更新源不可用。
///
/// 先问 GitHub API（能确认两个资产齐全并拿到大小）。API 不可用时改走发布页
/// 跳转：未认证限额是 60 次/时/IP，经共享代理出口出去的请求很容易被别人用光
/// （403）；`releases/latest` 的跳转目标里就带着最新 tag，资产地址按 CI 的固定
/// 命名拼出（大小未知，记 0，下载界面按不确定总量显示）。
pub fn latest_release(gateway: Option<&str>) -> Result<Option<Release>> {
    match api_latest(gateway) {
        Ok(rel) => Ok(rel),
        Err(e) => web_latest(gateway).with_context(|| format!("{e:#}；改走发布页跳转也失败")),
    }
}

fn api_latest(gateway: Option<&str>) -> Result<Option<Release>> {
    let (status, _, body) = get_follow(
        gateway,
        &api_url(),
        "Accept: application/vnd.github+json\r\n",
        None,
    )?;
    if status == 404 {
        return Ok(None);
    }
    if status != 200 {
        bail!("GitHub API 返回 HTTP {status}");
    }
    let rel: GhRelease = serde_json::from_slice(&body).with_context(|| {
        let n = body.len().min(120);
        format!(
            "解析 GitHub 响应失败（HTTP {status}，响应体前 {n} 字节：{:?}）",
            String::from_utf8_lossy(&body[..n])
        )
    })?;
    Ok(pick_assets(&rel))
}

/// 经发布页跳转取最新版本：读 302 的 `Location`，不跟随。
fn web_latest(gateway: Option<&str>) -> Result<Option<Release>> {
    let (status, headers, _) = get_no_follow(gateway, &releases_page(), "")?;
    match status {
        301 | 302 => {}
        404 => return Ok(None),
        status => bail!("发布页返回 HTTP {status}"),
    }
    let location = headers
        .iter()
        .find(|(k, _)| k == "location")
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow!("发布页跳转缺少 Location"))?;
    let tag = tag_from_location(location)
        .ok_or_else(|| anyhow!("无法从跳转地址识别版本号：{location}"))?;
    Ok(Some(release_from_tag(tag)))
}

/// 从 `https://github.com/<repo>/releases/tag/<tag>` 取出 `<tag>`。纯函数，便于单测。
fn tag_from_location(location: &str) -> Option<&str> {
    let (_, rest) = location.split_once("/releases/tag/")?;
    let tag = rest.trim_end_matches('/');
    (!tag.is_empty() && !tag.contains('/')).then_some(tag)
}

fn release_from_tag(tag: &str) -> Release {
    Release {
        tag: tag.to_owned(),
        exe_url: asset_url(tag, EXE_ASSET),
        sha_url: asset_url(tag, SHA_ASSET),
        size: 0,
    }
}

// ---------- 下载与校验 ----------

/// 下载进度：UI 直接读取，下载线程按块刷新
#[derive(Default)]
pub struct Progress {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    fn reset(&self) {
        self.downloaded.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
    }
}

/// 后台线程 → UI 的更新事件
pub enum Msg {
    /// Ok(None) = 无新版本
    Checked(Result<Option<Release>>),
    /// 下载与校验完成，待用户确认重启应用
    Ready(Result<String>),
}

/// 下载并三重校验（长度 / sha256 / MZ 头），通过后写入 `<exe>.new`，返回版本号。
/// 不触碰当前 exe，任何失败都保持现状可回退。
pub fn download(gateway: Option<&str>, rel: &Release, progress: &Progress) -> Result<String> {
    progress.reset();
    let (_, _, sha_body) = get_follow(gateway, &rel.sha_url, "", Some(&progress.downloaded))?;
    let expect = parse_sha256(&sha_body)?;

    progress.total.store(rel.size, Ordering::Relaxed);
    progress.downloaded.store(0, Ordering::Relaxed);
    let (status, headers, exe) = get_follow(gateway, &rel.exe_url, "", Some(&progress.downloaded))?;
    if status != 200 {
        bail!("下载返回 HTTP {status}");
    }
    if let Some((_, v)) = headers.iter().find(|(k, _)| k == "content-length")
        && let Ok(cl) = v.parse::<u64>()
        && cl != exe.len() as u64
    {
        bail!("下载不完整：{}/{} 字节", exe.len(), cl);
    }
    #[cfg(windows)]
    if !exe.starts_with(b"MZ") {
        bail!("下载内容不是 Windows 可执行文件");
    }
    #[cfg(not(windows))]
    if !exe.starts_with(&[0x7f, b'E', b'L', b'F']) {
        bail!("下载内容不是 Linux 可执行文件");
    }
    let actual = format!("{:x}", Sha256::digest(&exe));
    if !actual.eq_ignore_ascii_case(&expect) {
        bail!("sha256 校验失败：预期 {expect}，实际 {actual}");
    }
    write_new(&exe)?;
    Ok(rel.tag.clone())
}

fn parse_sha256(text: &[u8]) -> Result<String> {
    let line = String::from_utf8_lossy(text);
    let tok = line
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if tok.len() == 64 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(tok)
    } else {
        bail!(".sha256 内容格式异常")
    }
}

// ---------- 替换与清理 ----------

fn exe_path() -> Result<std::path::PathBuf> {
    std::env::current_exe().context("定位当前 exe 失败")
}

fn exe_sibling(suffix: &str) -> Result<PathBuf> {
    let cur = exe_path()?;
    let dir = cur.parent().ok_or_else(|| anyhow!("exe 路径异常"))?;
    let name = cur.file_name().ok_or_else(|| anyhow!("exe 路径异常"))?;
    Ok(dir.join(format!("{}{suffix}", name.to_string_lossy())))
}

fn write_new(bytes: &[u8]) -> Result<()> {
    let new_path = exe_sibling(".new")?;
    std::fs::write(&new_path, bytes).with_context(|| {
        format!(
            "写入 {} 失败（exe 目录可能只读，请手动下载更新）",
            new_path.display()
        )
    })?;
    // install() 靠 rename 原子替换（权限位随文件走），这里必须补上可执行位，
    // 否则 Linux 上 spawn 新版本报 Permission denied。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new_path, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("设置 {} 可执行位失败", new_path.display()))?;
    }
    Ok(())
}

/// Linux/Unix 侧原子替换：rename 覆盖当前 exe；若旧 exe 带 TUN 权限，尽力在
/// 替换后重新授予（filecap 属于文件 inode，新下载文件不带）。
#[cfg(not(windows))]
fn replace_exe(cur: &std::path::Path, new_path: &std::path::Path) -> Result<()> {
    let had_tun_cap = {
        #[cfg(target_os = "linux")]
        {
            crate::platform::tun_embed::has_cap_net_admin()
                || crate::platform::tun_auth::file_has_tun_cap(cur)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    };
    std::fs::rename(new_path, cur).with_context(|| format!("替换 {} 失败", cur.display()))?;
    #[cfg(target_os = "linux")]
    if had_tun_cap && let Err(e) = crate::platform::tun_auth::regrant_exe(cur) {
        eprintln!("更新后重新授予 TUN 权限失败: {e}");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = had_tun_cap;
    Ok(())
}

/// 仅原子替换当前可执行文件（不启动新进程），返回安装路径 `cur`。
///
/// Linux 允许对运行中的二进制做 rename 原子替换（旧 inode 由运行中的进程
/// 保活）；自动更新会换成没有 filecap 的新文件，原先有 `cap_net_admin`
/// 时尝试非交互重新授予（失败不阻断更新，新实例可在设置页内授权）。
/// Windows 先改名腾出目标名，再换入新版，任一步失败回滚改名。
pub fn install_replace() -> Result<std::path::PathBuf> {
    let cur = exe_path()?;
    let new_path = exe_sibling(".new")?;
    if !new_path.exists() {
        bail!("未找到已下载的更新文件");
    }
    #[cfg(windows)]
    {
        let old_path = exe_sibling(".old")?;
        let _ = std::fs::remove_file(&old_path);
        std::fs::rename(&cur, &old_path).with_context(|| format!("改名 {} 失败", cur.display()))?;
        if let Err(e) = std::fs::rename(&new_path, &cur) {
            let _ = std::fs::rename(&old_path, &cur);
            return Err(anyhow!(e)).context("替换 exe 失败");
        }
    }
    #[cfg(not(windows))]
    {
        replace_exe(&cur, &new_path)?;
    }
    Ok(cur)
}

/// 原子替换并分离启动新版本（新实例带 `--updated` 延迟启动，避开监听端口
/// 交接竞态）。成功返回后调用方应尽快退出本进程。
pub fn install() -> Result<()> {
    let cur = install_replace()?;
    std::process::Command::new(&cur)
        .arg("--updated")
        .spawn()
        .context("启动新版本失败")?;
    Ok(())
}

/// 启动时清理上一代替换残留（旧进程可能尚未退出，删除失败忽略）。
pub fn cleanup_stale() {
    let _ = std::fs::remove_file(exe_sibling(".new").unwrap_or_default());
    let _ = std::fs::remove_file(exe_sibling(".old").unwrap_or_default());
}

// ---------- 检查状态（节流与版本变化提示） ----------
// （最小 HTTPS 客户端已拆至 crate::httpc）

#[derive(Serialize, Deserialize, Default)]
struct UpdateState {
    /// 上次成功检查的 UNIX 秒
    last_check: u64,
    /// 上次启动时的版本号（变化即提示「已更新」）
    last_version: String,
}

fn state_path() -> Option<PathBuf> {
    crate::platform::dirs::data_dir().map(|d| d.join("update-state.toml"))
}

fn load_state() -> UpdateState {
    state_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(st: &UpdateState) {
    let Some(p) = state_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = toml::to_string_pretty(st) {
        let _ = std::fs::write(p, s);
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn should_auto_check() -> bool {
    let st = load_state();
    st.last_check == 0 || now_unix().saturating_sub(st.last_check) >= CHECK_INTERVAL_SECS
}

/// 成功触达更新源后记录时间；失败不记录，下次启动会重试
pub fn mark_checked() {
    let mut st = load_state();
    st.last_check = now_unix();
    save_state(&st);
}

/// 写入当前版本并返回上一个版本（不同即说明发生过升级/降级）
pub fn take_version_change() -> Option<String> {
    let mut st = load_state();
    let prev = st.last_version.clone();
    st.last_version = CURRENT_VERSION.to_string();
    save_state(&st);
    (!prev.is_empty() && prev != CURRENT_VERSION).then_some(prev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_parsing_handles_v_prefix_and_missing_parts() {
        assert_eq!(parse_tag("v0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_tag("0.2"), Some((0, 2, 0)));
        assert_eq!(parse_tag("V1.0.0"), Some((1, 0, 0)));
        assert_eq!(parse_tag(""), None);
        // 预发布无法解析为纯数字 → 不可比较 → 不推送
        assert_eq!(parse_tag("0.3.0-rc.1"), None);
    }

    #[test]
    fn newer_only_for_strictly_greater_versions() {
        // 与 Cargo 版本解耦：相对编译期注入的 CURRENT_VERSION 做断言，
        // 升版本号不再需要回来改测试
        let (maj, min, pat) = parse_tag(CURRENT_VERSION).expect("Cargo 版本必须可解析");
        let v = |a: u64, b: u64, c: u64| format!("v{a}.{b}.{c}");

        // 任一位严格更大才提示
        assert!(is_newer(&v(maj + 1, min, pat)));
        assert!(is_newer(&v(maj, min + 1, pat)));
        assert!(is_newer(&v(maj, min, pat + 1)));

        // 相同版本不提示；更小的已发布版本不提示（0.0.2 早于任何后续发布）
        assert!(!is_newer(&v(maj, min, pat)));
        assert!(!is_newer("v0.0.2"));
        // 预发布跳过，即便版本号本身更大
        assert!(!is_newer(&format!("v{}.{}.{}-beta", maj + 1, min, pat)));
    }

    #[test]
    fn api_url_uses_repository_slug() {
        assert!(api_url().contains("/repos/zhuchentong/proxy-one/releases/latest"));
        assert_eq!(
            releases_page(),
            "https://github.com/zhuchentong/proxy-one/releases/latest"
        );
    }

    /// 联网核对发布页跳转路径（只读）。本机网关在运行时经网关访问——与界面里的
    /// 更新检查同一条路；否则直连。
    /// `cargo test -p proxyone-core live_web_latest -- --ignored --nocapture`
    #[test]
    #[ignore = "访问 GitHub"]
    fn live_web_latest_resolves_latest_tag() {
        const GATEWAY: &str = "127.0.0.1:8888";
        let via_gateway = std::net::TcpStream::connect_timeout(
            &GATEWAY.parse().unwrap(),
            std::time::Duration::from_millis(500),
        )
        .is_ok();
        let rel = web_latest(via_gateway.then_some(GATEWAY))
            .expect("发布页跳转")
            .expect("仓库已有发布");
        println!(
            "latest tag via redirect ({}): {} → {}",
            if via_gateway { "经网关" } else { "直连" },
            rel.tag,
            rel.exe_url
        );
        assert!(parse_tag(&rel.tag).is_some(), "tag 无法解析：{}", rel.tag);
    }

    #[test]
    fn release_is_built_from_the_redirect_target_when_api_is_unavailable() {
        // GitHub 的 releases/latest 跳转目标
        let loc = "https://github.com/zhuchentong/proxy-one/releases/tag/v9.9.9";
        assert_eq!(tag_from_location(loc), Some("v9.9.9"));
        assert_eq!(tag_from_location(&format!("{loc}/")), Some("v9.9.9"));
        // 不是 tag 页 / 缺 tag / 带更多路径
        assert_eq!(
            tag_from_location("https://github.com/zhuchentong/proxy-one/releases"),
            None
        );
        assert_eq!(
            tag_from_location("https://github.com/zhuchentong/proxy-one/releases/tag/"),
            None
        );
        assert_eq!(
            tag_from_location("https://github.com/zhuchentong/proxy-one/releases/tag/a/b"),
            None
        );

        let rel = release_from_tag("v9.9.9");
        assert_eq!(rel.tag, "v9.9.9");
        assert_eq!(
            rel.exe_url,
            format!(
                "https://github.com/zhuchentong/proxy-one/releases/download/v9.9.9/{EXE_ASSET}"
            )
        );
        assert_eq!(
            rel.sha_url,
            format!(
                "https://github.com/zhuchentong/proxy-one/releases/download/v9.9.9/{SHA_ASSET}"
            )
        );
        // 发布页拿不到资产大小：下载界面按不确定总量显示
        assert_eq!(rel.size, 0);
    }

    #[test]
    #[cfg(unix)]
    fn downloaded_new_file_is_executable() {
        // 自动更新链路：write_new → install() 直接 rename 覆盖当前 exe，
        // rename 保留权限位——.new 不带可执行位，spawn 新版本必报 EACCES。
        let p = exe_sibling(".new").unwrap();
        let _ = std::fs::remove_file(&p);
        write_new(b"bytes").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0, ".new 应带可执行位");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    #[cfg(all(unix, target_os = "linux"))]
    fn replace_exe_restores_tun_filecap_when_explicitly_enabled() {
        if std::env::var_os("PROXYONE_TEST_SETCAP").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("proxyone-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("proxyone");
        let new = dir.join("proxyone.new");
        std::fs::write(&cur, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        // 旧版本文件带 cap_net_admin,cap_net_raw
        crate::platform::tun_auth::regrant_exe(&cur).unwrap();
        assert!(crate::platform::tun_auth::file_has_tun_cap(&cur));
        assert!(crate::platform::tun_auth::file_has_icmp_raw_cap(&cur));
        // 模拟下载的新文件（无 cap）原子替换后自动恢复 filecap
        replace_exe(&cur, &new).unwrap();
        assert_eq!(std::fs::read(&cur).unwrap(), b"new");
        assert!(crate::platform::tun_auth::file_has_tun_cap(&cur));
        assert!(crate::platform::tun_auth::file_has_icmp_raw_cap(&cur));

        // 旧文件本就没有 cap 时不额外授予
        let cur2 = dir.join("proxyone2");
        let new2 = dir.join("proxyone2.new");
        std::fs::write(&cur2, b"old").unwrap();
        std::fs::write(&new2, b"new").unwrap();
        replace_exe(&cur2, &new2).unwrap();
        assert!(!crate::platform::tun_auth::file_has_tun_cap(&cur2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_line_takes_first_hex_token() {
        let line =
            b"ABCdef0123456789ABCdef0123456789ABCdef0123456789ABCdef0123456789  proxyone.exe\n";
        assert_eq!(
            parse_sha256(line).unwrap(),
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        );
        assert!(parse_sha256(b"short").is_err());
    }

    #[test]
    fn release_requires_both_raw_assets() {
        let mk = |name: &str| GhAsset {
            name: name.to_string(),
            size: 1,
            browser_download_url: format!("https://x/{name}"),
        };
        let full = GhRelease {
            tag_name: "v9.9.9".to_string(),
            assets: vec![mk(EXE_ASSET), mk(SHA_ASSET)],
        };
        let got = pick_assets(&full).unwrap();
        assert_eq!(got.tag, "v9.9.9");
        assert_eq!(got.size, 1);
        let missing = GhRelease {
            tag_name: "v9.9.9".to_string(),
            assets: vec![mk(EXE_ASSET)],
        };
        assert!(pick_assets(&missing).is_none());
    }
}
