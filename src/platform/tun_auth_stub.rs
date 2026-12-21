//! TUN 权限检查与授权的非 Linux stub（TUN 数据面仅 Linux 支持）。

pub fn supported() -> bool {
    false
}

pub fn binary_has_tun_cap() -> bool {
    false
}

pub fn file_has_tun_cap(_path: &std::path::Path) -> bool {
    false
}

pub fn grant_hint() -> String {
    String::new()
}

pub fn grant_tun_cap_at(_exe: &std::path::Path) -> Result<(), String> {
    Err("TUN 模式仅支持 Linux".to_string())
}

pub fn regrant_exe(_exe: &std::path::Path) -> Result<(), String> {
    Err("TUN 模式仅支持 Linux".to_string())
}
