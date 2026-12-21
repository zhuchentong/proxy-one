#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 代理故障切换网关：混合 HTTP/SOCKS5 入口 + 多上游优先级故障切换 + egui GUI。

mod config;
mod engine;
mod httpc;
mod platform;
mod ui;
mod update;
mod util;

use config::LoadedConfig;

fn main() -> eframe::Result<()> {
    config::migrate_legacy_data_dir();
    let headless = std::env::args().any(|a| a == "--headless");
    let minimized = std::env::args().any(|a| a == "--minimized");
    let updated = std::env::args().any(|a| a == "--updated");
    if updated {
        // 自动更新交接：等旧进程退出并释放监听端口后再绑定
        std::thread::sleep(std::time::Duration::from_millis(1200));
    }
    // 单实例锁：--updated 交接时旧进程可能尚未完全退出，最多重试 4s
    let _instance = match acquire_instance(updated) {
        Some(guard) => guard,
        None => {
            eprintln!("[ERROR] proxyone 已在运行（单实例锁被占用），本次启动退出");
            return Ok(());
        }
    };
    let loaded = config::load_or_create();
    let dark = loaded.config.general.theme != "light";

    if headless {
        run_headless(loaded);
        return Ok(());
    }
    run_gui(loaded, dark, minimized)
}

/// 获取单实例锁；`patient` 为 true 时旧进程尚未退出就轮询等待（更新交接）。
fn acquire_instance(patient: bool) -> Option<platform::instance::InstanceGuard> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        match platform::instance::acquire("proxyone") {
            Ok(guard) => return Some(guard),
            Err(()) if patient && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(()) => return None,
        }
    }
}

/// 无界面常驻模式：Ctrl+C / SIGTERM 优雅退出。
fn run_headless(loaded: LoadedConfig) {
    for w in &loaded.warnings {
        eprintln!("[WARN] {w}");
    }
    if let Some(e) = &loaded.parse_error {
        eprintln!("[ERROR] {}", e.message);
    }
    let cfg = loaded.config;
    let mut engine = engine::EngineHandle::new(&cfg);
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

/// 桌面模式：加载中文字体与主题后进入 GUI。
fn run_gui(loaded: LoadedConfig, dark: bool, minimized: bool) -> eframe::Result<()> {
    let win = ui::window_state::load();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([win.w, win.h])
            .with_maximized(win.maximized)
            .with_min_inner_size([480.0, 560.0])
            .with_icon(eframe::egui::IconData {
                width: 32,
                height: 32,
                rgba: platform::tray::app_icon_rgba(),
            }),
        ..Default::default()
    };
    eframe::run_native(
        "proxyone · 代理故障切换网关",
        options,
        Box::new(move |cc| {
            ui::install_fonts(&cc.egui_ctx);
            ui::apply_theme(&cc.egui_ctx, dark);
            // SVG 图标（侧边栏 Lucide 图标）按显示尺寸光栅化所需
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut app = ui::App::new(loaded);
            let has_tray = match platform::tray::TrayHandle::new(cc.egui_ctx.clone()) {
                Ok(t) => {
                    app.set_tray(t);
                    true
                }
                Err(e) => {
                    eprintln!("托盘初始化失败: {e:#}");
                    false
                }
            };
            if minimized {
                if has_tray {
                    cc.egui_ctx
                        .send_viewport_cmd(eframe::egui::ViewportCommand::Visible(false));
                } else {
                    eprintln!("托盘不可用，忽略 --minimized，保持窗口可见");
                }
            }
            Ok(Box::new(app))
        }),
    )
}
