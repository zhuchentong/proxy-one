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
    if std::env::args().any(|a| a == "--check-tun-cap") {
        std::process::exit(check_tun_cap());
    }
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

/// `--check-tun-cap`：检查当前二进制/进程是否具备 TUN 所需的 `cap_net_admin`。
///
/// 退出码 0=当前进程可用；1=未授权、需重启或平台不支持（供安装脚本/排障脚本判断）。
fn check_tun_cap() -> i32 {
    if !platform::tun_auth::supported() {
        println!("TUN 模式仅支持 Linux，当前平台不可用");
        return 1;
    }
    if platform::tun_embed::has_cap_net_admin() {
        println!("cap_net_admin 已授权，可启用 TUN 模式");
        0
    } else if platform::tun_auth::binary_has_tun_cap() {
        println!("可执行文件已带 cap_net_admin，但当前进程未生效：请重新启动 proxyone");
        1
    } else {
        println!("未授权 cap_net_admin，TUN 模式不可用");
        println!("授权命令: {}", platform::tun_auth::grant_hint());
        println!(
            "提示: 自动更新替换可执行文件后需要重新授权（也可在应用内「设置 → TUN 权限」授权）"
        );
        1
    }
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
