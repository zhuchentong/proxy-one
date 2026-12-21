//! 非 Linux 平台的无界面常驻模式：进程内引擎 + Ctrl+C / SIGTERM 优雅退出。

use crate::config::LoadedConfig;

/// 无界面本地常驻模式（非 Linux 兼容路径）：Ctrl+C / SIGTERM 优雅退出。
pub fn run_headless(loaded: LoadedConfig) {
    for w in &loaded.warnings {
        eprintln!("[WARN] {w}");
    }
    if let Some(e) = &loaded.parse_error {
        eprintln!("[ERROR] {}", e.message);
    }
    let cfg = loaded.config;
    let mut engine = crate::engine::EngineHandle::new(&cfg);
    engine.start(cfg);
    let rt = tokio::runtime::Runtime::new().expect("创建 tokio runtime 失败");
    rt.block_on(wait_exit_signal());
    engine.stop();
}

/// 等待退出信号：Ctrl+C 与 SIGTERM 等价（systemd/kill 默认发 TERM，此前只听
/// SIGINT 会导致 `kill <pid>` 时 TUN 路由走不到清理路径）。
/// SIGTERM 监听依赖 `tokio::signal::unix`，仅类 Unix 平台编译；其余平台只听 Ctrl+C。
async fn wait_exit_signal() {
    #[cfg(unix)]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async {
                let mut sig =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("SIGTERM handler");
                sig.recv().await;
            } => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
