//! TUN 权限（Windows 分支）：Windows 没有 setcap/cap_net_admin 的等价物，
//! 权限判定与授予都归结为「管理员令牌」。
//!
//! 数据面按设计由按需 UAC 提升的辅助进程（tun-worker）承载（见
//! docs/superpowers/specs/2026-12-23-windows-tun-design.md §4），本模块先提供
//! 与 Linux 同名的状态/提示 API；worker 进程模型落地后由其替换 grant/regrant。

use super::tun_embed;

pub fn supported() -> bool {
    true
}

/// 进程当前是否具备 TUN 能力（= 管理员令牌）。
pub fn binary_has_tun_cap() -> bool {
    tun_embed::has_cap_net_admin()
}

/// Windows 上能力是进程级的，文件级查询与进程级等价。
pub fn file_has_tun_cap(_path: &std::path::Path) -> bool {
    tun_embed::has_cap_net_admin()
}

pub fn grant_hint() -> String {
    if tun_embed::has_cap_net_admin() {
        String::new()
    } else {
        "Windows 下启用 TUN 需要管理员权限：请以管理员身份运行，或使用提权的 TUN 辅助进程"
            .to_string()
    }
}

/// Windows 无 per-file 能力可设；S1 占位，tun-worker 落地后由其接管。
pub fn grant_tun_cap_at(_exe: &std::path::Path) -> Result<(), String> {
    Err(grant_hint())
}

/// 自动更新后无需重新授权（Windows 没有会因更新丢失的能力位）。
pub fn regrant_exe(_exe: &std::path::Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_and_probe_safe() {
        assert!(supported());
        // 结果依环境而定（CI 通常未提权），只验证探测安全
        let _ = binary_has_tun_cap();
    }

    #[test]
    fn regrant_is_noop_on_windows() {
        // Windows 的能力不随更新丢失
        assert!(regrant_exe(std::path::Path::new("whatever")).is_ok());
    }
}
