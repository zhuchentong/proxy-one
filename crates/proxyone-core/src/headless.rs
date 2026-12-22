//! 非 Linux 平台的无界面常驻模式：进程内引擎 + Ctrl+C / SIGTERM 优雅退出。

use crate::store::Boot;

/// 无界面本地常驻模式（非 Linux 兼容路径）：Ctrl+C / SIGTERM 优雅退出。
///
/// 这个模式不写配置：数据库由 `--import-config` 这类命令行工具直接改，改完要重启才生效。
pub fn run_headless(mut boot: Boot) {
    for line in boot.log.iter().chain(&boot.pending_notices) {
        eprintln!("[提示] {line}");
    }
    // 库里尚未确认的提示同样打进日志。
    if let Some(store) = boot.store.as_mut()
        && let Ok(notices) = store.notices()
    {
        for notice in notices {
            eprintln!("[提示] {}", notice.text);
        }
    }
    let cfg = boot.config;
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
