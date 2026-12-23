//! 端到端：在隔离数据目录下真正启动 daemon（线程内 `run`），经本地控制通道
//! （Unix socket / Windows 命名管道）完成握手、取状态、请求往返，再通过
//! `StopDaemon` 优雅退出。Linux 与 Windows 共用。
//!
//! 只含一个测试且必须串行运行：启动早期设置进程级环境变量把数据目录与
//! 控制通道指向临时目录，避免触碰真实用户配置。

#![cfg(any(target_os = "linux", windows))]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use proxyone_protocol::{Action, ClientMessage, ErrorCode, PROTO_VERSION, ServerMessage};

/// 把配置 / 数据 / 运行时目录全部指向隔离的临时目录，返回该目录。
///
/// Linux 的配置库查找顺序是「exe 同目录 → `XDG_CONFIG_HOME` → `XDG_DATA_HOME` →
/// 工作目录」，三者都必须隔离，否则会打开真实用户配置库。
fn isolate_dirs() -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "proxyone-daemon-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let data = base.join("data");
    std::fs::create_dir_all(&data).unwrap();
    // SAFETY: 本测试二进制只含一个测试，在创建任何线程之前设置环境变量。
    unsafe {
        #[cfg(windows)]
        std::env::set_var("LOCALAPPDATA", &base);
        #[cfg(unix)]
        {
            std::env::set_var("XDG_CONFIG_HOME", &base);
            std::env::set_var("XDG_RUNTIME_DIR", &base);
            std::env::set_var("XDG_DATA_HOME", &data);
        }
    }
    base
}

#[test]
fn daemon_serves_ipc_and_stops_cleanly() {
    let base = isolate_dirs();
    let mut boot = proxyone_core::store::bootstrap().expect("打开隔离配置库");
    // 避开默认 8888（本机可能已有实例在监听）：引擎绑定失败不影响 IPC 测试，
    // 但用一个随机高位端口可让引擎正常进入运行态。
    let port = 20000 + (std::process::id() % 20000) as u16;
    boot.config.general.listen = format!("127.0.0.1:{port}");
    let db_path = boot.db_path.clone();

    let handle = std::thread::spawn(move || proxyone_daemon::run(boot, false));

    // 等 daemon 监听并完成握手（引擎启动可能需要一点时间）。
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut session = None;
    while Instant::now() < deadline && session.is_none() {
        std::thread::sleep(Duration::from_millis(100));
        session = proxyone_ipc::Session::connect("e2e-test").ok();
    }
    let session = session.expect("daemon 应在 20 秒内可通过控制通道连接");

    let state = session.initial_state();
    let cfg_path = PathBuf::from(&state.cfg_path);
    assert_eq!(state.runtime_view.proto_version, PROTO_VERSION);
    assert_eq!(
        state.runtime_view.daemon_version,
        proxyone_types::version::CURRENT_VERSION
    );
    assert!(
        cfg_path.starts_with(&base),
        "配置库应位于隔离目录，实际: {}",
        cfg_path.display()
    );
    assert!(!state.runtime_view.sysproxy_on, "默认配置不得开启系统代理");
    // 注意：不断言 `runtime_view.autostart` / `sysproxy_active`——它们反映的是
    // 平台真实状态（注册表 / 系统代理），不是隔离配置库的内容。

    match session
        .request(|id| ClientMessage::Ping { id })
        .expect("ping 应有响应")
    {
        ServerMessage::Pong { .. } => {}
        other => panic!("unexpected ping reply: {other:?}"),
    }

    // 自动分流配置在 SaveConfig 路径中使用共享校验，并规范化后落库。
    let mut bad_cfg = state.config.clone();
    bad_cfg.split_routing.gfwlist_url = Some("http://mirror.example/gfwlist.txt".into());
    match session
        .request(|id| ClientMessage::SaveConfig {
            id,
            base_revision: state.config_revision,
            config: bad_cfg,
            restart_if_running: false,
        })
        .expect("bad SaveConfig 应有响应")
    {
        ServerMessage::Error { error, .. } => {
            assert!(matches!(error.code, ErrorCode::InvalidConfig));
            assert!(error.message.contains("仅支持 https"), "{}", error.message);
        }
        other => panic!("unexpected bad save reply: {other:?}"),
    }

    let mut next_cfg = state.config.clone();
    next_cfg.split_routing.enabled = false;
    next_cfg.split_routing.auto_update = false;
    next_cfg.split_routing.gfwlist_url = Some("  https://mirror.example/gfwlist.txt  ".into());
    next_cfg.split_routing.country_mmdb_url = Some("   ".into());
    let route_index = next_cfg.routes.len();
    next_cfg.routes.push(proxyone_core::config::RouteRule {
        host: "api.example.com".into(),
        action: proxyone_core::config::RouteAction::Direct,
        ..Default::default()
    });
    let saved_revision = match session
        .request(|id| ClientMessage::SaveConfig {
            id,
            base_revision: state.config_revision,
            config: next_cfg,
            restart_if_running: false,
        })
        .expect("SaveConfig 应有响应")
    {
        ServerMessage::ConfigSaved { outcome, .. } => {
            assert_eq!(outcome.revision, state.config_revision + 1);
            outcome.revision
        }
        other => panic!("unexpected save reply: {other:?}"),
    };
    match session
        .request(|id| ClientMessage::ReloadConfig { id })
        .expect("ReloadConfig 应有响应")
    {
        ServerMessage::Reloaded {
            config,
            config_revision,
            ..
        } => {
            assert_eq!(config_revision, saved_revision);
            assert_eq!(
                config.split_routing.gfwlist_url.as_deref(),
                Some("https://mirror.example/gfwlist.txt")
            );
            assert_eq!(config.split_routing.country_mmdb_url, None);
            assert!(!config.split_routing.enabled);
            assert!(!config.split_routing.auto_update);
        }
        other => panic!("unexpected reload reply: {other:?}"),
    }
    match session
        .request(|id| ClientMessage::GetSplitStatus { id })
        .expect("GetSplitStatus 应有响应")
    {
        ServerMessage::SplitStatus { status, .. } => {
            assert!(!status.enabled);
            assert!(!status.auto_update);
            assert!(!status.updating);
        }
        other => panic!("unexpected split status reply: {other:?}"),
    }
    let bad_split = proxyone_core::config::SplitRouting {
        enabled: false,
        gfwlist_url: Some("http://mirror.example/gfwlist.txt".into()),
        ..Default::default()
    };
    match session
        .request(|id| ClientMessage::SetSplitRouting {
            id,
            base_revision: saved_revision,
            split_routing: bad_split,
        })
        .expect("SetSplitRouting 应有响应")
    {
        ServerMessage::Error { error, .. } => {
            assert!(matches!(error.code, ErrorCode::InvalidConfig));
            assert!(error.message.contains("仅支持 https"), "{}", error.message);
        }
        other => panic!("unexpected bad split reply: {other:?}"),
    }
    match session
        .request(|id| ClientMessage::RuleLookup {
            id,
            host: "api.example.com".into(),
            port: Some(443),
        })
        .expect("RuleLookup 应有响应")
    {
        ServerMessage::RuleLookupResult { result, .. } => {
            assert_eq!(result.rule, Some(route_index));
            assert_eq!(result.action, proxyone_core::config::RouteAction::Direct);
            assert_eq!(result.source.as_deref(), Some("manual"));
        }
        other => panic!("unexpected lookup reply: {other:?}"),
    }

    match session
        .request(|id| ClientMessage::Action {
            id,
            action: Action::StopDaemon,
        })
        .expect("stop_daemon 应有响应")
    {
        ServerMessage::ActionDone { .. } => {}
        other => panic!("unexpected stop reply: {other:?}"),
    }

    // daemon 应自行退出且退出码为 0；看门狗避免测试挂死。
    let deadline = Instant::now() + Duration::from_secs(15);
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(handle.is_finished(), "daemon 未在 15 秒内退出");
    assert_eq!(handle.join().unwrap(), 0, "StopDaemon 后退出码应为 0");

    // 说明：`run()` 返回后连接线程与管道端点随调用方 `process::exit` 一并消失
    // （与 Linux daemon 的约定相同）；本测试里 daemon 跑在线程内，故不断言
    // 连接关闭。
    assert!(db_path.exists(), "配置库文件应保留");
    let _ = std::fs::remove_dir_all(&base);
}
