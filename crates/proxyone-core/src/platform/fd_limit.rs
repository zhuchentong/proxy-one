//! 进程 fd 上限探测：启动时给出与连接上限匹配的建议与告警。

/// 当前进程可打开文件描述符的软上限；平台不支持或读取失败返回 None。
#[cfg(target_os = "linux")]
pub fn soft_nofile_limit() -> Option<u64> {
    // SAFETY: getrlimit 仅写入调用方提供的 rlimit 结构。
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
            Some(lim.rlim_cur as u64)
        } else {
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn soft_nofile_limit() -> Option<u64> {
    None
}

/// 按连接上限估算建议的 fd 软上限：每条隧道约占用客户端+上游两个 fd，另留余量。
pub fn suggested_nofile_limit(max_connections: usize) -> u64 {
    (max_connections as u64)
        .saturating_mul(2)
        .saturating_add(256)
}

/// 返回需要提示的告警文本；未设置上限或平台无法读取时不告警。
pub fn fd_limit_warning(max_connections: usize, soft_limit: Option<u64>) -> Option<String> {
    let soft = soft_limit?;
    if max_connections == 0 {
        return None;
    }
    let suggested = suggested_nofile_limit(max_connections);
    (soft < suggested).then(|| {
        format!(
            "当前 RLIMIT_NOFILE 软上限为 {soft}，低于 max_connections={max_connections} 建议值 {suggested}；高并发时可能因 fd 不足失败，请提高 systemd LimitNOFILE/ulimit"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_only_when_limit_below_budget() {
        assert!(fd_limit_warning(0, Some(1024)).is_none());
        assert!(fd_limit_warning(4096, Some(65_536)).is_none());
        let w = fd_limit_warning(4096, Some(1024)).expect("should warn");
        assert!(w.contains("1024"));
        assert!(fd_limit_warning(4096, None).is_none());
    }
}
