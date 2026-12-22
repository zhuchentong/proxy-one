//! GUI 进程入口：组装 eframe 窗口、主题、字体与托盘后进入事件循环。
//!
//! CLI 参数解析、单实例锁与激活通道的绑定在根二进制（`proxyone` 的 `main`）完成；
//! 这里只接收现成的后端 / 配置与监听器。

#[cfg(not(target_os = "linux"))]
use proxyone_core::store::Boot;

/// 桌面模式（本地进程内引擎后端）：加载中文字体与主题后进入 GUI。
/// Windows 上仅作 `--local-backend` 紧急回退路径；默认走 [`run_gui_remote`]。
#[cfg(not(target_os = "linux"))]
pub fn run_gui_local(boot: Boot, dark: bool, minimized: bool) -> eframe::Result<()> {
    let win = crate::ui::window_state::load();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([win.w, win.h])
            .with_maximized(win.maximized)
            .with_min_inner_size([480.0, 560.0])
            .with_icon(eframe::egui::IconData {
                width: 32,
                height: 32,
                rgba: crate::platform::tray::app_icon_rgba(),
            }),
        ..Default::default()
    };
    eframe::run_native(
        "proxyone · 代理故障切换网关",
        options,
        Box::new(move |cc| {
            crate::ui::install_fonts(&cc.egui_ctx);
            crate::ui::apply_theme(&cc.egui_ctx, dark);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut app = crate::ui::App::new(boot);
            let has_tray = match crate::platform::tray::TrayHandle::new(cc.egui_ctx.clone()) {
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

/// 桌面 GUI：连接后台 daemon；daemon 不可用时保持窗口可见显示连接错误页。
#[cfg(any(target_os = "linux", windows))]
pub fn run_gui_remote(
    backend: proxyone_client::Backend,
    dark: bool,
    minimized: bool,
    exe_path: std::path::PathBuf,
    activation_listener: Option<proxyone_ipc::transport::LocalListener>,
) -> eframe::Result<()> {
    let win = crate::ui::window_state::load();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([win.w, win.h])
            .with_maximized(win.maximized)
            .with_min_inner_size([480.0, 560.0])
            .with_icon(eframe::egui::IconData {
                width: 32,
                height: 32,
                rgba: crate::platform::tray::app_icon_rgba(),
            }),
        ..Default::default()
    };
    let (act_tx, act_rx) = std::sync::mpsc::channel::<()>();
    eframe::run_native(
        "proxyone · 代理故障切换网关",
        options,
        Box::new(move |cc| {
            crate::ui::install_fonts(&cc.egui_ctx);
            crate::ui::apply_theme(&cc.egui_ctx, dark);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut app = crate::ui::App::new_remote(backend, minimized, exe_path);
            app.set_activation_rx(act_rx);
            if let Some(listener) = activation_listener {
                let tx = act_tx;
                let act_ctx = cc.egui_ctx.clone();
                let show_ctx = cc.egui_ctx.clone();
                crate::platform::gui_activation::serve(listener, move || {
                    crate::platform::window_control::show(&show_ctx);
                    let _ = tx.send(());
                    act_ctx.request_repaint();
                });
            }
            let has_tray = match crate::platform::tray::TrayHandle::new(cc.egui_ctx.clone()) {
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
                if has_tray && app.engine.connected() {
                    app.schedule_startup_hide();
                } else if !app.engine.connected() {
                    eprintln!("后台服务未连接，忽略 --minimized，保持窗口可见");
                } else {
                    eprintln!("托盘不可用，忽略 --minimized，保持窗口可见");
                }
            }
            Ok(Box::new(app))
        }),
    )
}
