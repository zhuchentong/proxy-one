//! TUN 权限（`cap_net_admin,cap_net_raw`）检查与按需授权（Linux）。
//!
//! - 当前进程是否具备能力：由 [`super::tun_embed::has_cap_net_admin`] 实测；
//! - 可执行文件是否带 filecap：直接读 `security.capability` xattr，供 UI 在
//!   授权后提示「重启生效」；
//! - 授权：对当前可执行文件执行 `setcap cap_net_admin,cap_net_raw+eip`（root
//!   直接执行，否则依次尝试免密 `sudo -n` 与图形化 `pkexec`）。`cap_net_raw`
//!   用于非特权 ping socket 不可用时的 ICMP raw socket 回退；缺少它时 TUN 仍可
//!   正常工作，但 ICMP 直连转发自动降级为合成应答。

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CAP_SPEC: &str = "cap_net_admin,cap_net_raw+eip";
const CAP_NET_ADMIN_BIT: u32 = 12;
const CAP_NET_RAW_BIT: u32 = 13;

pub fn supported() -> bool {
    true
}

/// 当前可执行文件是否带 `cap_net_admin` 的 filecap（未重启也能查看）。
pub fn binary_has_tun_cap() -> bool {
    std::env::current_exe().is_ok_and(|p| file_has_tun_cap(&p))
}

/// 指定路径的可执行文件是否带 `cap_net_admin` 的 filecap。
pub fn file_has_tun_cap(path: &Path) -> bool {
    cap_xattr(path).is_some_and(|buf| xattr_has_cap(&buf, CAP_NET_ADMIN_BIT))
}

/// 指定路径的可执行文件是否带 `cap_net_raw` 的 filecap（ICMP raw 回退能力）。
pub fn file_has_icmp_raw_cap(path: &Path) -> bool {
    cap_xattr(path).is_some_and(|buf| xattr_has_cap(&buf, CAP_NET_RAW_BIT))
}

fn cap_xattr(path: &Path) -> Option<Vec<u8>> {
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = [0u8; 64];
    let name = c"security.capability";
    let n = unsafe {
        libc::getxattr(
            cpath.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return None;
    }
    Some(buf[..n as usize].to_vec())
}

/// 解析 `security.capability` xattr：要求有效位（effective）与指定 capability 的
/// permitted 位同时置位。
fn xattr_has_cap(buf: &[u8], bit: u32) -> bool {
    if buf.len() < 20 {
        return false;
    }
    let magic = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
    let rev = magic & 0xff00_0000;
    let effective = magic & 1 != 0;
    if !effective || (rev != 0x0200_0000 && rev != 0x0300_0000) {
        return false;
    }
    let permitted = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
    permitted & (1 << bit) != 0
}

#[cfg(test)]
fn xattr_has_tun_cap(buf: &[u8]) -> bool {
    xattr_has_cap(buf, CAP_NET_ADMIN_BIT)
}

/// 用户可复制的授权命令。
pub fn grant_hint() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<proxyone 路径>".into());
    format!("sudo setcap {CAP_SPEC} {exe}")
}

fn find_in_path(name: &str, absolute: &[&str]) -> Option<PathBuf> {
    absolute
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|d| d.join(name))
                    .find(|p| p.is_file())
            })
        })
}

fn find_setcap() -> Option<PathBuf> {
    find_in_path(
        "setcap",
        &[
            "/usr/sbin/setcap",
            "/usr/bin/setcap",
            "/sbin/setcap",
            "/bin/setcap",
        ],
    )
}

fn find_pkexec() -> Option<PathBuf> {
    find_in_path("pkexec", &["/usr/bin/pkexec", "/usr/local/bin/pkexec"])
}

fn run_capture(cmd: &mut Command, what: &str) -> Result<(), String> {
    let out = cmd.output().map_err(|e| format!("执行 {what} 失败: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            Err(format!("{what} 退出码 {:?}", out.status.code()))
        } else {
            Err(format!("{what} 失败: {detail}"))
        }
    }
}

fn grant_direct(setcap: &Path, exe: &Path) -> Result<(), String> {
    run_capture(Command::new(setcap).arg(CAP_SPEC).arg(exe), "setcap")
}

fn clean_env(cmd: &mut Command) {
    // sudo/pkexec 均会走各自的安全策略；这里不额外传递环境变量。
    cmd.env("LC_ALL", "C");
}

fn verify(exe: &Path) -> Result<(), String> {
    if file_has_tun_cap(exe) && file_has_icmp_raw_cap(exe) {
        Ok(())
    } else {
        Err(format!(
            "setcap 已执行但文件仍未带完整能力 {CAP_SPEC}（文件系统可能不支持扩展属性）"
        ))
    }
}

/// 对指定安装路径授权（GUI 启动时缓存路径，避免二进制被替换后
/// `current_exe()` 返回带 ` (deleted)` 的失效路径）。
pub fn grant_tun_cap_at(exe: &Path) -> Result<(), String> {
    if file_has_tun_cap(exe) && file_has_icmp_raw_cap(exe) {
        return Ok(());
    }
    let setcap = find_setcap().ok_or_else(|| {
        "未找到 setcap 命令（请安装 libcap，例如 sudo pacman -S libcap）".to_string()
    })?;

    if unsafe { libc::geteuid() } == 0 {
        grant_direct(&setcap, exe)?;
        return verify(exe);
    }

    let mut errors: Vec<String> = Vec::new();

    // 1) 免密 sudo（不弹窗，最小打扰）
    if let Some(sudo) = find_in_path("sudo", &["/usr/bin/sudo", "/bin/sudo"]) {
        let mut cmd = Command::new(sudo);
        cmd.args(["-n"]).arg(&setcap).arg(CAP_SPEC).arg(exe);
        clean_env(&mut cmd);
        match run_capture(&mut cmd, "sudo -n setcap") {
            Ok(()) => return verify(exe),
            Err(e) => errors.push(e),
        }
    }

    // 2) 图形化 pkexec（桌面会话内弹 polkit 授权框）
    let graphical =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if graphical && let Some(pkexec) = find_pkexec() {
        let mut cmd = Command::new(pkexec);
        cmd.arg(&setcap).arg(CAP_SPEC).arg(exe);
        clean_env(&mut cmd);
        match run_capture(&mut cmd, "pkexec setcap") {
            Ok(()) => return verify(exe),
            Err(e) => errors.push(e),
        }
    }

    Err(format!(
        "授权失败（{}）；请手动执行: {}",
        errors.join("；"),
        grant_hint()
    ))
}

/// 自动更新替换可执行文件后尝试非交互重新授权（只用 root 或免密 sudo，
/// 不弹窗；失败时由新实例在设置页提示用户手动授权）。
pub fn regrant_exe(exe: &Path) -> Result<(), String> {
    if file_has_tun_cap(exe) && file_has_icmp_raw_cap(exe) {
        return Ok(());
    }
    let setcap = find_setcap().ok_or_else(|| "未找到 setcap 命令".to_string())?;
    if unsafe { libc::geteuid() } == 0 {
        grant_direct(&setcap, exe)?;
        return verify(exe);
    }
    if let Some(sudo) = find_in_path("sudo", &["/usr/bin/sudo", "/bin/sudo"]) {
        let mut cmd = Command::new(sudo);
        cmd.args(["-n"]).arg(&setcap).arg(CAP_SPEC).arg(exe);
        clean_env(&mut cmd);
        run_capture(&mut cmd, "sudo -n setcap")?;
        return verify(exe);
    }
    Err("没有可用的非交互提权方式".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_buf(magic: u32, permitted: u32) -> [u8; 20] {
        let mut b = [0u8; 20];
        b[0..4].copy_from_slice(&magic.to_ne_bytes());
        b[4..8].copy_from_slice(&permitted.to_ne_bytes());
        b
    }

    #[test]
    fn xattr_parser_requires_effective_and_net_admin() {
        let good = cap_buf(0x0200_0001, 1 << CAP_NET_ADMIN_BIT);
        assert!(xattr_has_tun_cap(&good));
        // 无 effective 位
        let no_eff = cap_buf(0x0200_0000, 1 << CAP_NET_ADMIN_BIT);
        assert!(!xattr_has_tun_cap(&no_eff));
        // 没有 CAP_NET_ADMIN
        let other = cap_buf(0x0200_0001, 1 << 10);
        assert!(!xattr_has_tun_cap(&other));
        // CAP_NET_ADMIN + CAP_NET_RAW
        let both = cap_buf(
            0x0200_0001,
            (1 << CAP_NET_ADMIN_BIT) | (1 << CAP_NET_RAW_BIT),
        );
        assert!(xattr_has_cap(&both, CAP_NET_ADMIN_BIT));
        assert!(xattr_has_cap(&both, CAP_NET_RAW_BIT));
        assert!(!xattr_has_cap(&good, CAP_NET_RAW_BIT));
        // 旧版/未知 magic
        let bad = cap_buf(0x0100_0001, 1 << CAP_NET_ADMIN_BIT);
        assert!(!xattr_has_tun_cap(&bad));
        // 过短
        assert!(!xattr_has_tun_cap(&[0u8; 4]));
    }

    #[test]
    fn grant_hint_mentions_setcap_and_capability() {
        let h = grant_hint();
        assert!(h.contains("sudo setcap"));
        assert!(h.contains(CAP_SPEC));
    }

    /// 真实 setcap 往返测试：默认跳过（CI 无免密 sudo），本机设
    /// `PROXYONE_TEST_SETCAP=1` 可验证自动更新后重新授权链路。
    #[test]
    fn regrant_exe_sets_filecap_when_explicitly_enabled() {
        if std::env::var_os("PROXYONE_TEST_SETCAP").is_none() {
            return;
        }
        let p = std::env::temp_dir().join(format!("proxyone-setcap-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, b"dummy").unwrap();
        assert!(!file_has_tun_cap(&p));
        regrant_exe(&p).unwrap();
        assert!(file_has_tun_cap(&p));
        assert!(file_has_icmp_raw_cap(&p));
        let _ = std::fs::remove_file(&p);
    }
}
