use super::*;
use proxyone_types::engine::{LogEntry, LogLevel};
use std::io::Cursor;

fn log_entry(msg: &str) -> LogEntry {
    LogEntry {
        time: "12:00:00".into(),
        level: LogLevel::Info,
        msg: msg.into(),
    }
}

#[test]
fn frames_roundtrip_and_reject_invalid_lengths() {
    let mut buf = Vec::new();
    let a = br#"{"kind":"ping","id":1}"#;
    let b = br#"{"kind":"hello","wire_version":1}"#;
    write_frame(&mut buf, a).unwrap();
    write_frame(&mut buf, b).unwrap();
    let mut cursor = Cursor::new(buf);
    assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), a);
    assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), b);
    assert!(read_frame(&mut cursor).unwrap().is_none());

    let mut bad = Vec::new();
    bad.extend_from_slice(&0u32.to_ne_bytes());
    assert!(read_frame(&mut Cursor::new(bad)).is_err());

    let too_big = u32::try_from(MAX_INBOUND_FRAME + 1).unwrap();
    let mut bad = Vec::new();
    bad.extend_from_slice(&too_big.to_ne_bytes());
    assert!(read_frame(&mut Cursor::new(bad)).is_err());

    // 头部声明 10 字节但只给 3 字节。
    let mut truncated = Vec::new();
    truncated.extend_from_slice(&10u32.to_ne_bytes());
    truncated.extend_from_slice(b"abc");
    assert!(read_frame(&mut Cursor::new(truncated)).is_err());
}

#[test]
fn shared_writer_never_writes_frame_over_limit() {
    let writer = SharedWriter::new(Vec::new());
    let huge = json!({ "kind": "event", "event": "x".repeat(MAX_OUTBOUND_FRAME + 16) });
    match writer.send(&huge) {
        Err(FrameWriteError::TooLarge(n)) => assert!(n > MAX_OUTBOUND_FRAME),
        other => panic!("expected TooLarge, got {other:?}"),
    }

    let small = json!({ "kind": "hello", "wire_version": 1 });
    writer.send(&small).unwrap();
}

#[test]
fn logs_snapshot_truncates_oldest_entries_to_fit_limit() {
    let entries: Vec<LogEntry> = (0..80)
        .map(|i| log_entry(&format!("entry-{i:03}-{}", "x".repeat(20_000))))
        .collect();
    let snapshot = make_logs_snapshot(11, &entries);
    let bytes = serde_json::to_vec(&snapshot).unwrap();
    assert!(bytes.len() <= MAX_OUTBOUND_FRAME);
    assert_eq!(snapshot["kind"], "logs_snapshot");
    assert_eq!(snapshot["epoch"], 11);
    let kept = snapshot["entries"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < entries.len());
    assert_eq!(
        kept.last().unwrap()["msg"],
        entries.last().unwrap().msg.as_str()
    );

    let empty = make_logs_snapshot(1, &[]);
    assert_eq!(empty["entries"].as_array().unwrap().len(), 0);
}

#[test]
fn origin_check_and_manifest_generation() {
    let id = "abcdefghijklmnopabcdefghijklmnop";
    assert!(origin_allowed(&format!("chrome-extension://{id}/"), id));
    assert!(!origin_allowed(&format!("chrome-extension://{id}"), id));
    assert!(!origin_allowed(
        &format!("chrome-extension://{id}/extra"),
        id
    ));
    assert!(!origin_allowed(
        "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/",
        id
    ));

    #[cfg(unix)]
    let path = Path::new("/home/u/.local/bin/proxyone-nmh");
    #[cfg(windows)]
    let path = Path::new(r"C:\Users\u\AppData\Local\Programs\proxyone\proxyone-nmh.exe");
    let manifest = manifest_json(path, id).unwrap();
    assert_eq!(manifest["name"], HOST_NAME);
    assert_eq!(manifest["type"], "stdio");
    assert_eq!(manifest["path"], path.to_str().unwrap());
    assert_eq!(
        manifest["allowed_origins"][0],
        format!("chrome-extension://{id}/")
    );
    assert_eq!(manifest["description"], HOST_DESCRIPTION);

    assert!(manifest_json(Path::new("relative/proxyone-nmh"), id).is_err());
}

#[test]
fn action_whitelist_allows_only_v1_actions() {
    for payload in [
        json!({"action":"engine_start"}),
        json!({"action":"engine_stop"}),
        json!({"action":"test_all"}),
        json!({"action":"set_sysproxy","on":true}),
        json!({"action":"set_tun","on":false}),
        json!({"action":"clear_logs"}),
        json!({"action":"test_rule","idx":2}),
        json!({"action":"set_upstream_enabled","index":0,"on":false}),
    ] {
        assert!(
            matches!(classify_action(Some(&payload)), ActionDecision::Allowed(_)),
            "{payload}"
        );
    }
    for payload in [
        json!({"action":"test_upstream","idx":0}),
        json!({"action":"set_autostart","on":true}),
        json!({"action":"set_theme","theme":"dark"}),
        json!({"action":"restart_daemon"}),
        json!({"action":"stop_daemon"}),
        json!({"action":"install_update"}),
        json!({"action":"future_action"}),
    ] {
        assert!(
            matches!(classify_action(Some(&payload)), ActionDecision::Forbidden),
            "{payload}"
        );
    }
    assert!(matches!(classify_action(None), ActionDecision::Invalid(_)));
    assert!(matches!(
        classify_action(Some(&json!({"on": true}))),
        ActionDecision::Invalid(_)
    ));
    assert!(matches!(
        classify_action(Some(&json!({"action":"set_sysproxy"}))),
        ActionDecision::Invalid(_)
    ));
    // 名字在白名单里但参数不全：是无效而不是禁止
    assert!(matches!(
        classify_action(Some(&json!({"action":"set_upstream_enabled","index":0}))),
        ActionDecision::Invalid(_)
    ));
}

#[test]
fn connect_errors_map_to_expected_reasons() {
    assert_eq!(
        connect_reason(&ConnectError::DaemonNotRunning),
        "daemon_not_running"
    );
    assert_eq!(
        connect_reason(&ConnectError::VersionMismatch {
            daemon: 1,
            client: 2
        }),
        "version_mismatch"
    );
    assert_eq!(
        connect_reason(&ConnectError::Unauthorized("x".into())),
        "unauthorized"
    );
    assert_eq!(connect_reason(&ConnectError::Io("x".into())), "io_error");
    assert_eq!(
        connect_reason(&ConnectError::Protocol("x".into())),
        "protocol_error"
    );
}

#[test]
fn endpoint_override_validation_and_default() {
    assert!(CAPABILITIES.contains(&"custom_endpoint"));

    // 空串表示恢复默认地址。
    assert_eq!(validate_endpoint_override("").unwrap(), None);
    assert_eq!(default_endpoint(), proxyone_ipc::control_socket_path());

    // 合法绝对路径原样保存（不要求路径已存在，daemon 可能稍后才启动）。
    #[cfg(unix)]
    let path = "/tmp/proxyone-nmh-test/runtime/proxyone/control.sock";
    #[cfg(windows)]
    let path = r"\\.\pipe\proxyone-nmh-test";
    assert_eq!(
        validate_endpoint_override(path).unwrap(),
        Some(PathBuf::from(path))
    );
    // Windows 下盘符绝对路径同样合法。
    #[cfg(windows)]
    assert_eq!(
        validate_endpoint_override(r"C:\pipe\control.sock").unwrap(),
        Some(PathBuf::from(r"C:\pipe\control.sock"))
    );

    // 相对路径、NUL 与超长地址被拒绝。
    for raw in ["relative/control.sock", "./control.sock", "control.sock"] {
        assert!(
            validate_endpoint_override(raw)
                .unwrap_err()
                .contains("绝对路径"),
            "{raw}"
        );
    }
    assert!(
        validate_endpoint_override(&format!("{path}/bad\0path"))
            .unwrap_err()
            .contains("NUL")
    );
    let too_long = format!("{path}/{}", "a".repeat(MAX_ENDPOINT_LEN));
    assert!(
        validate_endpoint_override(&too_long)
            .unwrap_err()
            .contains("过长")
    );
}

#[test]
fn extra_browser_arguments_such_as_parent_window_are_tolerated() {
    // Windows 上的 Chrome 启动 Host 时会在 origin 之后追加 `--parent-window=<hwnd>`；
    // 只按 args[1] 取 origin，多余参数必须被忽略而不是拒绝。
    let id = effective_extension_id();
    let origin = format!("chrome-extension://{id}/");
    let args = vec![
        "proxyone-nmh".to_string(),
        origin.clone(),
        "--parent-window=0".to_string(),
    ];
    assert_eq!(frame_from_args(&args).unwrap(), Some(origin.as_str()));
}

#[test]
fn rule_requests_parse_valid_fields_and_reject_bad_shapes() {
    let object = |value: Value| value.as_object().unwrap().clone();

    assert!(matches!(
        parse_rules_request("get_rules", &object(json!({}))).unwrap(),
        Some(RequestKind::GetRules)
    ));
    assert!(matches!(
        parse_rules_request("rule_lookup", &object(json!({"host":"example.com","port":8443}))).unwrap(),
        Some(RequestKind::RuleLookup { ref host, port: Some(8443) }) if host == "example.com"
    ));
    assert!(matches!(
        parse_rules_request("rule_lookup", &object(json!({"host":"example.com"}))).unwrap(),
        Some(RequestKind::RuleLookup { port: None, .. })
    ));
    assert!(matches!(
        parse_rules_request(
            "rule_add",
            &object(json!({
                "base_revision": 7,
                "position": 2,
                "rule": {"host": "example.com", "action": "cf"}
            })),
        )
        .unwrap(),
        Some(RequestKind::RuleAdd { base_revision: 7, position: Some(2), rule })
            if rule.host == "example.com" && rule.action == proxyone_types::config::RouteAction::Cf
    ));
    assert!(matches!(
        parse_rules_request(
            "rule_update",
            &object(json!({
                "base_revision": 7,
                "index": 3,
                "rule": {"host": "a.com", "action": "direct"}
            })),
        )
        .unwrap(),
        Some(RequestKind::RuleUpdate {
            base_revision: 7,
            index: 3,
            ..
        })
    ));
    assert!(matches!(
        parse_rules_request(
            "rule_delete",
            &object(json!({"base_revision": 7, "index": 3})),
        )
        .unwrap(),
        Some(RequestKind::RuleDelete {
            base_revision: 7,
            index: 3
        })
    ));
    assert!(matches!(
        parse_rules_request(
            "rule_move",
            &object(json!({"base_revision": 7, "from": 1, "to": 4})),
        )
        .unwrap(),
        Some(RequestKind::RuleMove {
            base_revision: 7,
            from: 1,
            to: 4
        })
    ));
    assert!(matches!(
        parse_rules_request(
            "rule_set_enabled",
            &object(json!({"base_revision": 7, "index": 3, "on": false})),
        )
        .unwrap(),
        Some(RequestKind::RuleSetEnabled {
            base_revision: 7,
            index: 3,
            on: false
        })
    ));
    assert!(
        parse_rules_request("not_a_rule_request", &object(json!({})))
            .unwrap()
            .is_none()
    );

    for (kind, value) in [
        ("rule_lookup", json!({})),
        ("rule_lookup", json!({"host": 1})),
        ("rule_lookup", json!({"host": "a.com", "port": 0})),
        ("rule_lookup", json!({"host": "a.com", "port": 70000})),
        ("rule_lookup", json!({"host": "a.com", "port": "443"})),
        ("rule_add", json!({"base_revision": 1})),
        (
            "rule_add",
            json!({"base_revision": 1, "rule": {"action": "direct"}}),
        ),
        (
            "rule_add",
            json!({"base_revision": "1", "rule": {"host": "a.com"}}),
        ),
        (
            "rule_add",
            json!({"base_revision": 1, "position": -1, "rule": {"host": "a.com"}}),
        ),
        (
            "rule_update",
            json!({"base_revision": 1, "rule": {"host": "a.com"}}),
        ),
        ("rule_delete", json!({"base_revision": 1})),
        ("rule_move", json!({"base_revision": 1, "from": 0})),
        (
            "rule_set_enabled",
            json!({"base_revision": 1, "index": 0, "on": "yes"}),
        ),
    ] {
        assert!(
            parse_rules_request(kind, value.as_object().unwrap()).is_err(),
            "{kind} {value}"
        );
    }
}
