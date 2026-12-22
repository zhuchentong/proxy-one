#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 代理故障切换网关：混合 HTTP/SOCKS5 入口 + 多上游优先级故障切换 + egui GUI。
//!
//! 本文件只做 CLI 分发：后台常驻（Linux 与 Windows）交给 `proxyone-daemon`；
//! 配置库 / 单实例锁来自 `proxyone-core`，桌面界面交给 `proxyone-gui`，
//! `--export-config` / `--import-config` 的编排来自 `proxyone-client`。
//!
//! Windows：GUI 不再内嵌引擎，启动时确保每用户后台 daemon 在运行后走远程后端；
//! `--headless` 是 `--daemon` 的别名；`--local-backend` 保留为紧急回退路径。

use std::path::{Path, PathBuf};

use proxyone_core::platform::console;
use proxyone_core::store::Boot;

fn main() -> proxyone_gui::eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--check-tun-cap") {
        std::process::exit(check_tun_cap());
    }
    proxyone_core::config::migrate_legacy_data_dir();

    // 配置库的导出 / 导入：处理完就退出，不拿单实例锁、不起引擎和界面。
    match parse_config_command(&args[1..]) {
        Ok(None) => {}
        Ok(Some(command)) => std::process::exit(config_command(command)),
        Err(usage) => {
            console::print_error(usage);
            std::process::exit(2);
        }
    }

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
            let boot = open_config_store();
            let code = proxyone_daemon::run(boot, is_systemd);
            std::process::exit(code);
        }

        // Linux 桌面 GUI：独立单实例锁 + 激活通道；不打开配置库、不启动引擎。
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

    #[cfg(windows)]
    {
        let daemon_mode = args.iter().any(|a| a == "--daemon") || headless;
        if daemon_mode {
            // 迁移保护：旧版（v0.3-）GUI 持有机器级锁 `Global\proxyone` 且内嵌引擎；
            // 它仍在运行时拒绝启动，避免新旧两个引擎抢监听端口。
            let _legacy = match acquire_legacy_instance(updated) {
                Some(guard) => guard,
                None => {
                    eprintln!(
                        "[ERROR] 旧版本 proxyone 仍在运行（持有旧单实例锁），请先退出它再启动后台服务"
                    );
                    std::process::exit(1);
                }
            };
            let _instance = match acquire_instance(updated) {
                Some(guard) => guard,
                None => {
                    eprintln!("[ERROR] proxyone 后台服务已在运行（单实例锁被占用），本次启动退出");
                    return Ok(());
                }
            };
            let boot = open_config_store();
            let code = proxyone_daemon::run(boot, false);
            std::process::exit(code);
        }

        // 紧急回退：进程内引擎 + 界面（与 v0.3 行为一致，使用旧机器级锁）。
        if args.iter().any(|a| a == "--local-backend") {
            let _instance = match acquire_legacy_instance(updated) {
                Some(guard) => guard,
                None => {
                    eprintln!("[ERROR] proxyone 已在运行（单实例锁被占用），本次启动退出");
                    return Ok(());
                }
            };
            let boot = open_config_store();
            let dark = boot.config.general.theme != "light";
            return proxyone_gui::run_gui_local(boot, dark, minimized);
        }

        // 桌面 GUI：独立单实例锁 + 激活通道；不打开配置库、不启动引擎。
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
        if let Err(message) = ensure_daemon_running(updated) {
            eprintln!("[WARN] {message}");
        }
        let exe_path =
            std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("proxyone.exe"));
        let backend = proxyone_client::Backend::remote();
        let dark = backend
            .initial_state()
            .map(|s| s.config.general.theme != "light")
            .unwrap_or(true);
        proxyone_gui::run_gui_remote(backend, dark, minimized, exe_path, activation_listener)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _instance = match acquire_instance(updated) {
            Some(guard) => guard,
            None => {
                eprintln!("[ERROR] proxyone 已在运行（单实例锁被占用），本次启动退出");
                return Ok(());
            }
        };
        let boot = open_config_store();
        if headless {
            proxyone_core::run_headless(boot);
            return Ok(());
        }
        let dark = boot.config.general.theme != "light";
        proxyone_gui::run_gui_local(boot, dark, minimized)
    }
}

/// Windows：确保每用户后台 daemon 在运行——没在监听就拉起，最多等 5 秒就绪。
/// 失败只返回说明（界面会以断线页展示，用户可手动「启动后台服务」）。
#[cfg(windows)]
fn ensure_daemon_running(updated: bool) -> Result<(), String> {
    use std::time::{Duration, Instant};
    if proxyone_client::daemon_is_listening() {
        return Ok(());
    }
    let extra: &[&str] = if updated { &["--updated"] } else { &[] };
    proxyone_core::platform::daemon_launch::spawn_daemon(extra).map_err(|e| {
        format!(
            "启动后台服务失败（{}）: {e}",
            proxyone_core::platform::daemon_launch::daemon_command_line()
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if proxyone_client::daemon_is_listening() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if proxyone_core::platform::instance::acquire_legacy_global("proxyone").is_none() {
        return Err(
            "旧版本 proxyone 仍在运行（持有旧单实例锁），后台服务未启动；请先退出旧版本".into(),
        );
    }
    Err("后台服务在 5 秒内未就绪，界面将以离线模式打开；可稍后点击「启动后台服务」重试".into())
}

/// 打开配置库（必要时从 `config.toml` 迁移）；失败时打印原因并以退出码 1 结束。
fn open_config_store() -> Boot {
    match proxyone_core::store::bootstrap() {
        Ok(boot) => boot,
        Err(e) => {
            eprintln!("[ERROR] 打开配置数据库失败：{e}");
            std::process::exit(1);
        }
    }
}

/// `--check-tun-cap`：检查当前二进制/进程是否具备 TUN 所需的 `cap_net_admin`。
///
/// 退出码 0=当前进程可用；1=未授权、需重启或平台不支持（供安装脚本/排障脚本判断）。
fn check_tun_cap() -> i32 {
    if !proxyone_core::platform::tun_auth::supported() {
        console::print_line("TUN 模式仅支持 Linux，当前平台不可用");
        return 1;
    }
    if proxyone_core::platform::tun_embed::has_cap_net_admin() {
        console::print_line("cap_net_admin 已授权，可启用 TUN 模式");
        0
    } else if proxyone_core::platform::tun_auth::binary_has_tun_cap() {
        console::print_line(
            "可执行文件已带 cap_net_admin，但当前进程未生效：请重新启动当前进程（后台服务执行 systemctl --user restart proxyone.service）",
        );
        1
    } else {
        console::print_line("未授权 cap_net_admin，TUN 模式不可用");
        console::print_line(&format!(
            "授权命令: {}",
            proxyone_core::platform::tun_auth::grant_hint()
        ));
        console::print_line(
            "提示: 自动更新替换可执行文件后需要重新授权（也可在应用内「设置 → TUN 权限」授权）",
        );
        1
    }
}

/// 与配置库打交道的命令行命令：导出为 TOML / 从 TOML 导入。
#[derive(Debug, PartialEq)]
enum ConfigCommand {
    Export(PathBuf),
    Import(PathBuf),
}

const CONFIG_COMMAND_USAGE: &str = "用法：proxyone --export-config <文件>    把配置导出为 TOML\n\
     proxyone --import-config <文件>    从 TOML 导入配置";

/// 识别 `--export-config <文件>` / `--import-config <文件>`。
///
/// 没有这类参数时返回 `Ok(None)`；带了开关却没给路径（或路径是另一个开关）返回用法说明。
fn parse_config_command(args: &[String]) -> Result<Option<ConfigCommand>, &'static str> {
    let Some(position) = args
        .iter()
        .position(|a| a == "--export-config" || a == "--import-config")
    else {
        return Ok(None);
    };
    let path = args.get(position + 1).ok_or(CONFIG_COMMAND_USAGE)?;
    if path.starts_with("--") {
        return Err(CONFIG_COMMAND_USAGE);
    }
    let command = if args[position] == "--export-config" {
        ConfigCommand::Export(PathBuf::from(path))
    } else {
        ConfigCommand::Import(PathBuf::from(path))
    };
    Ok(Some(command))
}

/// 执行导出 / 导入并打印结果，返回退出码：0 成功，1 失败。
fn config_command(command: ConfigCommand) -> i32 {
    match command {
        ConfigCommand::Export(to) => match proxyone_client::export_config(&to) {
            Ok(file) => {
                console::print_line(&format!("已导出配置：{}", file.display()));
                0
            }
            Err(message) => {
                console::print_error(&format!("导出配置失败：{message}"));
                1
            }
        },
        ConfigCommand::Import(from) => match proxyone_client::import_config(&from) {
            Ok(report) => {
                print_import_report(&from, &report);
                0
            }
            Err(message) => {
                console::print_error(&format!("导入配置失败：{message}"));
                1
            }
        },
    }
}

fn print_import_report(from: &Path, report: &proxyone_client::ImportReport) {
    console::print_line(&format!(
        "已导入配置：{} → 配置库 {}（版本 {}）",
        from.display(),
        report.db_path.display(),
        report.revision,
    ));
    if report.applied_live {
        console::print_line("生效方式：只改了转发规则，已在运行中的引擎上即时生效");
    } else if report.restarted {
        console::print_line("生效方式：引擎已按新配置重启");
    } else if report.background_running {
        console::print_line(&format!(
            "生效方式：后台进程正在运行并持有旧配置，重启后才生效（{}）",
            proxyone_core::platform::daemon_launch::SERVICE_HINT
        ));
    } else {
        console::print_line("生效方式：引擎当前未在运行，下次启动时按新配置运行");
    }
    for warning in &report.warnings {
        console::print_line(&format!("提示: {warning}"));
    }
    match &report.backup {
        Some(backup) => console::print_line(&format!("导入前的备份：{}", backup.display())),
        None => console::print_line("导入前没有旧配置库，未做备份"),
    }
}

/// 获取单实例锁；`patient` 为 true 时旧进程尚未退出就轮询等待（更新交接）。
fn acquire_instance(patient: bool) -> Option<proxyone_core::platform::instance::InstanceGuard> {
    acquire_named("proxyone", patient)
}

/// 获取旧版（v0.3-）机器级单实例锁 `Global\proxyone`（仅 Windows）。
#[cfg(windows)]
fn acquire_legacy_instance(
    patient: bool,
) -> Option<proxyone_core::platform::instance::InstanceGuard> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        match proxyone_core::platform::instance::acquire_legacy_global("proxyone") {
            Some(guard) => return Some(guard),
            None if patient && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            None => return None,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn export_and_import_take_the_next_argument_as_the_path() {
        assert_eq!(
            parse_config_command(&args(&["--export-config", "backup.toml"])).unwrap(),
            Some(ConfigCommand::Export(PathBuf::from("backup.toml")))
        );
        assert_eq!(
            parse_config_command(&args(&["--minimized", "--import-config", "new.toml"])).unwrap(),
            Some(ConfigCommand::Import(PathBuf::from("new.toml")))
        );
    }

    #[test]
    fn config_commands_without_a_path_are_a_usage_error() {
        assert_eq!(
            parse_config_command(&args(&["--export-config"])).unwrap_err(),
            CONFIG_COMMAND_USAGE
        );
        assert_eq!(
            parse_config_command(&args(&["--import-config", "--minimized"])).unwrap_err(),
            CONFIG_COMMAND_USAGE
        );
    }

    #[test]
    fn ordinary_arguments_are_not_config_commands() {
        assert_eq!(parse_config_command(&args(&[])).unwrap(), None);
        assert_eq!(
            parse_config_command(&args(&["--daemon", "--updated"])).unwrap(),
            None
        );
    }
}
