#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 代理故障切换网关：混合 HTTP/SOCKS5 入口 + 多上游优先级故障切换 + egui GUI。
//!
//! 本文件只做 CLI 分发：Linux 后台常驻交给 `proxyone-daemon`，非 Linux 的无界面
//! 模式与配置 / 单实例锁来自 `proxyone-core`，桌面界面交给 `proxyone-gui`。

fn main() -> proxyone_gui::eframe::Result<()> {
    if std::env::args().any(|a| a == "--check-tun-cap") {
        std::process::exit(check_tun_cap());
    }
    proxyone_core::config::migrate_legacy_data_dir();
    let args: Vec<String> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless");
    let minimized = args.iter().any(|a| a == "--minimized");
    let updated = args.iter().any(|a| a == "--updated");
    if updated {
        // 自动更新交接：等旧进程退出并释放监听端口后再绑定
        std::thread::sleep(std::time::Duration::from_millis(1200));
    }

    #[cfg(target_os = "linux")]
    {
        let daemon_mode = args.iter().any(|a| a == "--daemon") || headless;
        if daemon_mode {
            let is_systemd = std::env::var_os("INVOCATION_ID").is_some()
                || std::env::var("PROXYONE_DAEMON_SYSTEMD")
                    .is_ok_and(|v| !v.is_empty() && v != "0");
            let _instance = match acquire_instance(updated) {
                Some(guard) => guard,
                None => {
                    eprintln!("[ERROR] proxyone 后台服务已在运行（单实例锁被占用），本次启动退出");
                    return Ok(());
                }
            };
            let loaded = proxyone_core::config::load_or_create();
            let code = proxyone_daemon::run(loaded, is_systemd);
            std::process::exit(code);
        }

        // Linux 桌面 GUI：独立单实例锁 + 激活通道；不加载/写入配置文件与引擎。
        let _gui_lock = match acquire_named("proxyone-gui", updated) {
            Some(guard) => guard,
            None => {
                if !proxyone_gui::gui_activation::notify_existing() {
                    eprintln!("[WARN] 已有 GUI 实例运行，但无法通过激活通道唤起窗口");
                }
                return Ok(());
            }
        };
        let activation_listener = match proxyone_gui::gui_activation::bind() {
            Ok(listener) => Some(listener),
            Err(e) => {
                eprintln!("[WARN] GUI 激活通道初始化失败: {e}");
                None
            }
        };
        let exe_path =
            std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("proxyone"));
        let backend = proxyone_client::Backend::remote();
        let dark = backend
            .initial_state()
            .map(|s| s.config.general.theme != "light")
            .unwrap_or(true);
        proxyone_gui::run_gui_remote(backend, dark, minimized, exe_path, activation_listener)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _instance = match acquire_instance(updated) {
            Some(guard) => guard,
            None => {
                eprintln!("[ERROR] proxyone 已在运行（单实例锁被占用），本次启动退出");
                return Ok(());
            }
        };
        if headless {
            let loaded = proxyone_core::config::load_or_create();
            proxyone_core::run_headless(loaded);
            return Ok(());
        }
        let loaded = proxyone_core::config::load_or_create();
        let dark = loaded.config.general.theme != "light";
        proxyone_gui::run_gui_local(loaded, dark, minimized)
    }
}

/// `--check-tun-cap`：检查当前二进制/进程是否具备 TUN 所需的 `cap_net_admin`。
///
/// 退出码 0=当前进程可用；1=未授权、需重启或平台不支持（供安装脚本/排障脚本判断）。
fn check_tun_cap() -> i32 {
    if !proxyone_core::platform::tun_auth::supported() {
        println!("TUN 模式仅支持 Linux，当前平台不可用");
        return 1;
    }
    if proxyone_core::platform::tun_embed::has_cap_net_admin() {
        println!("cap_net_admin 已授权，可启用 TUN 模式");
        0
    } else if proxyone_core::platform::tun_auth::binary_has_tun_cap() {
        println!(
            "可执行文件已带 cap_net_admin，但当前进程未生效：请重新启动当前进程（后台服务执行 systemctl --user restart proxyone.service）"
        );
        1
    } else {
        println!("未授权 cap_net_admin，TUN 模式不可用");
        println!(
            "授权命令: {}",
            proxyone_core::platform::tun_auth::grant_hint()
        );
        println!(
            "提示: 自动更新替换可执行文件后需要重新授权（也可在应用内「设置 → TUN 权限」授权）"
        );
        1
    }
}

/// 获取单实例锁；`patient` 为 true 时旧进程尚未退出就轮询等待（更新交接）。
fn acquire_instance(patient: bool) -> Option<proxyone_core::platform::instance::InstanceGuard> {
    acquire_named("proxyone", patient)
}

fn acquire_named(
    name: &str,
    patient: bool,
) -> Option<proxyone_core::platform::instance::InstanceGuard> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        match proxyone_core::platform::instance::acquire(name) {
            Some(guard) => return Some(guard),
            None if patient && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            None => return None,
        }
    }
}
