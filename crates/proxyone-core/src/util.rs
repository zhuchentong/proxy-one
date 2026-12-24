//! 与平台和 UI 都无关的小工具函数。

/// 字节数人性化展示（B / KB / MB / GB）。
///
/// 自 ui::widgets 收编：托盘菜单、卡片等处共用，不属于任何 UI 组件。
pub fn fmt_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let v = n as f64;
    if v >= GB {
        format!("{:.2} GB", v / GB)
    } else if v >= MB {
        format!("{:.1} MB", v / MB)
    } else if v >= KB {
        format!("{:.1} KB", v / KB)
    } else {
        format!("{n} B")
    }
}

/// 校验监听地址：形如 `host:port` 且可解析为套接字地址（与引擎 bind 同语义）。
///
/// 主机名形式（如 `localhost:8888`）走系统解析器验证；仅在保存动作时调用，
/// 会做一次阻塞 DNS 查询，不用于逐帧渲染路径。
pub fn validate_listen(s: &str) -> Result<(), String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("监听地址不能为空".into());
    }
    use std::net::ToSocketAddrs;
    match s.to_socket_addrs() {
        Ok(mut addrs) => {
            if addrs.next().is_some() {
                Ok(())
            } else {
                Err(format!("「{s}」未解析出任何地址"))
            }
        }
        Err(e) => Err(format!("「{s}」无法解析为 host:port（{e}）")),
    }
}

#[cfg(test)]
mod tests {
    use super::{fmt_bytes, validate_listen};

    #[test]
    fn fmt_bytes_human_readable() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KB");
        assert_eq!(fmt_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(fmt_bytes(3 * 1024 * 1024 * 1024 + 7), "3.00 GB");
    }

    #[test]
    fn validate_listen_accepts_socket_addrs_and_hostname() {
        assert!(validate_listen("127.0.0.1:8888").is_ok());
        assert!(validate_listen("0.0.0.0:1080").is_ok());
        assert!(validate_listen("[::1]:8888").is_ok());
        assert!(validate_listen("localhost:8888").is_ok());
        assert!(validate_listen(" 127.0.0.1:8888 ").is_ok());
    }

    #[test]
    fn validate_listen_rejects_empty_and_unparseable() {
        assert!(validate_listen("").is_err());
        assert!(validate_listen("   ").is_err());
        assert!(validate_listen("127.0.0.1").is_err()); // 缺端口
        assert!(validate_listen("127.0.0.1:99999").is_err()); // 端口越界
        assert!(validate_listen("127.0.0.1:notaport").is_err()); // 端口非数字
        assert!(validate_listen("127.0.0.1:").is_err()); // 空端口
        // 不测「无法解析的域名」：TUN/fake-IP 等环境会把任意域名合成解析成功，
        // 这类断言依赖真实 DNS 行为，会随运行环境波动。
    }
}
