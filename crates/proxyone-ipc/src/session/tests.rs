use super::*;
use proxyone_protocol::{Action, RuntimeView, UpdateStatusWire};
use proxyone_types::config::Config;
use proxyone_types::engine::{LogEntry, LogLevel, Phase, Snapshot};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::transport::{LocalListener, LocalStream};

fn stopped_snapshot() -> Snapshot {
    Snapshot {
        phase: Phase::Stopped,
        listen: String::new(),
        error: None,
        upstreams: Vec::new(),
        active: None,
        logs: Vec::new(),
        pool: Default::default(),
        rules: Vec::new(),
        testing_all: false,
    }
}

fn sample_state() -> StateResponse {
    StateResponse {
        runtime_view: RuntimeView {
            proto_version: PROTO_VERSION,
            daemon_version: "0.4.0".into(),
            daemon_instance: 42,
            config_revision: 3,
            log_epoch: 7,
            snapshot: stopped_snapshot(),
            sysproxy_on: false,
            sysproxy_active: false,
            tun_cap: true,
            tun_cap_disk: true,
            autostart: false,
            update: UpdateStatusWire::default(),
            split: Default::default(),
        },
        config: Config::default(),
        cfg_path: "/tmp/proxyone-test/config.db".into(),
        warnings: Vec::new(),
        config_revision: 3,
        log_epoch: 7,
        notices: Vec::new(),
    }
}

fn sample_log(msg: &str) -> LogEntry {
    LogEntry {
        time: "12:00:00".into(),
        level: LogLevel::Info,
        msg: msg.into(),
    }
}

fn write_msg(writer: &mut LocalStream, msg: &ServerMessage) {
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).unwrap();
    writer.flush().unwrap();
}

fn write_raw(writer: &mut LocalStream, line: &str) {
    writer.write_all(line.as_bytes()).unwrap();
    writer.flush().unwrap();
}

struct TestDaemon {
    dir: PathBuf,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = LocalStream::connect(&self.path);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spawn_daemon<F>(handler: F) -> TestDaemon
where
    F: Fn(LocalStream) + Send + 'static,
{
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "proxyone-ipc-session-test-{}-{}-{}",
        std::process::id(),
        nanos,
        seq
    ));
    #[cfg(unix)]
    let path = {
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("control.sock")
    };
    #[cfg(windows)]
    let path = PathBuf::from(format!(
        r"\\.\pipe\proxyone-ipc-session-{}-{}-{seq}",
        std::process::id(),
        nanos
    ));
    let listener = LocalListener::bind(&path).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok(stream) => handler(stream),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    TestDaemon {
        dir,
        path,
        stop,
        handle: Some(handle),
    }
}

fn handshake_responder(
    received: Arc<Mutex<Vec<ClientMessage>>>,
    proto_version: u32,
) -> impl Fn(LocalStream) + Send + 'static {
    move |stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            received.lock().unwrap().push(msg.clone());
            let resp = match msg {
                ClientMessage::Hello { id, .. } => ServerMessage::Hello {
                    id,
                    proto_version,
                    daemon_version: "0.4.0".into(),
                    daemon_instance: 42,
                    capabilities: Vec::new(),
                },
                ClientMessage::GetState { id } => ServerMessage::State {
                    id,
                    state: sample_state(),
                },
                ClientMessage::GetLogs { id } => ServerMessage::Logs {
                    id,
                    epoch: 7,
                    entries: vec![sample_log("hello log")],
                },
                ClientMessage::Subscribe { id } => ServerMessage::Subscribed {
                    id,
                    proto_version,
                    daemon_version: "0.4.0".into(),
                },
                ClientMessage::Ping { id } => ServerMessage::Pong { id },
                ClientMessage::Action { id, action } => match action {
                    Action::EngineStart => ServerMessage::ActionDone {
                        id,
                        outcome: proxyone_protocol::ActionOutcomeWire {
                            restarted: false,
                            message: None,
                            revision: 3,
                        },
                    },
                    _ => ServerMessage::Error {
                        id,
                        error: ProtocolError::new(ErrorCode::BadRequest, "unexpected action"),
                    },
                },
                other => ServerMessage::Error {
                    id: other.id(),
                    error: ProtocolError::new(ErrorCode::BadRequest, "unexpected request"),
                },
            };
            write_msg(&mut writer, &resp);
        }
    }
}

#[test]
fn connect_performs_handshake_and_requests_pair_by_id() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let daemon = spawn_daemon(handshake_responder(received.clone(), PROTO_VERSION));
    let session = Session::connect_at(&daemon.path, "extension").unwrap();

    assert_eq!(session.initial_state().config_revision, 3);
    assert_eq!(session.initial_state().runtime_view.daemon_instance, 42);
    assert_eq!(session.initial_logs().len(), 1);
    assert_eq!(session.initial_logs()[0].msg, "hello log");
    assert_eq!(session.initial_logs_epoch(), 7);

    let resp = session.request(|id| ClientMessage::Ping { id }).unwrap();
    match resp {
        ServerMessage::Pong { id } => assert!(id >= 5),
        other => panic!("unexpected response: {other:?}"),
    }

    let resp = session
        .request(|id| ClientMessage::Action {
            id,
            action: Action::EngineStart,
        })
        .unwrap();
    assert!(matches!(resp, ServerMessage::ActionDone { .. }));

    {
        let msgs = received.lock().unwrap();
        assert_eq!(msgs.len(), 6);
        match &msgs[0] {
            ClientMessage::Hello {
                proto_version,
                client_version,
                role,
                ..
            } => {
                assert_eq!(*proto_version, PROTO_VERSION);
                assert_eq!(client_version, CURRENT_VERSION);
                assert_eq!(role, "extension");
            }
            other => panic!("first message is not Hello: {other:?}"),
        }
        assert!(matches!(msgs[1], ClientMessage::GetState { .. }));
        assert!(matches!(msgs[2], ClientMessage::GetLogs { .. }));
        assert!(matches!(msgs[3], ClientMessage::Subscribe { .. }));
        assert!(matches!(msgs[4], ClientMessage::Ping { .. }));
        assert!(matches!(msgs[5], ClientMessage::Action { .. }));
    }
}

#[test]
fn connect_reports_version_mismatch() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let daemon = spawn_daemon(handshake_responder(received, PROTO_VERSION - 1));
    let err = Session::connect_at(&daemon.path, "extension")
        .err()
        .unwrap();
    match err {
        ConnectError::VersionMismatch { daemon, client } => {
            assert_eq!(daemon, PROTO_VERSION - 1);
            assert_eq!(client, PROTO_VERSION);
        }
        other => panic!("expected version mismatch, got {other:?}"),
    }
}

#[test]
fn connect_reports_daemon_not_running() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    #[cfg(windows)]
    let missing = PathBuf::from(format!(
        r"\\.\pipe\proxyone-ipc-no-daemon-{}-{seq}",
        std::process::id()
    ));
    #[cfg(unix)]
    let missing = {
        let dir = std::env::temp_dir().join(format!(
            "proxyone-ipc-no-daemon-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("missing.sock")
    };
    let err = Session::connect_at(&missing, "extension").err().unwrap();
    assert!(matches!(err, ConnectError::DaemonNotRunning));
    #[cfg(unix)]
    let dir = missing.parent().unwrap().to_path_buf();
    #[cfg(unix)]
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn connect_reports_unauthorized_when_closed_before_hello() {
    let daemon = spawn_daemon(|stream| {
        drop(stream);
    });
    let err = Session::connect_at(&daemon.path, "extension")
        .err()
        .unwrap();
    assert!(matches!(err, ConnectError::Unauthorized(_)), "got {err:?}");
}

#[test]
fn malformed_lines_are_skipped_and_unknown_events_are_forwarded() {
    let daemon = spawn_daemon(|stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            match msg {
                ClientMessage::Hello { id, .. } => write_msg(
                    &mut writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 1,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => write_msg(
                    &mut writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => write_msg(
                    &mut writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 7,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => {
                    write_msg(
                        &mut writer,
                        &ServerMessage::Subscribed {
                            id,
                            proto_version: PROTO_VERSION,
                            daemon_version: "0.4.0".into(),
                        },
                    );
                    // 非法 JSON 行应被忽略，且不影响后续消息与请求。
                    write_raw(&mut writer, "this is not json\n");
                    write_raw(&mut writer, "{\"type\":\"future_event\",\"x\":1}\n");
                }
                ClientMessage::Ping { id } => {
                    write_msg(&mut writer, &ServerMessage::Pong { id });
                }
                _ => {}
            }
        }
    });
    let session = Session::connect_at(&daemon.path, "extension").unwrap();
    match session
        .events()
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
    {
        Incoming::Unknown(v) => {
            assert_eq!(v["type"], "future_event");
            assert_eq!(v["x"], 1);
        }
        other => panic!("expected unknown event, got {other:?}"),
    }
    let resp = session.request(|id| ClientMessage::Ping { id }).unwrap();
    assert!(matches!(resp, ServerMessage::Pong { .. }));
}

#[test]
fn unknown_response_with_matching_id_is_unrecognized_and_connection_stays_usable() {
    let daemon = spawn_daemon(|stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        let mut pings = 0u32;
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            match msg {
                ClientMessage::Hello { id, .. } => write_msg(
                    &mut writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 1,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => write_msg(
                    &mut writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => write_msg(
                    &mut writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 7,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => write_msg(
                    &mut writer,
                    &ServerMessage::Subscribed {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                    },
                ),
                ClientMessage::Ping { id } => {
                    pings += 1;
                    if pings == 1 {
                        write_raw(
                            &mut writer,
                            &format!("{{\"id\":{id},\"type\":\"future_pong\",\"x\":9}}\n"),
                        );
                    } else {
                        write_msg(&mut writer, &ServerMessage::Pong { id });
                    }
                }
                _ => {}
            }
        }
    });
    let session = Session::connect_at(&daemon.path, "extension").unwrap();
    let err = session
        .request(|id| ClientMessage::Ping { id })
        .err()
        .unwrap();
    match err {
        RequestError::Unrecognized(v) => {
            assert_eq!(v["type"], "future_pong");
            assert_eq!(v["id"], 5);
        }
        other => panic!("expected unrecognized response, got {other:?}"),
    }
    let resp = session.request(|id| ClientMessage::Ping { id }).unwrap();
    assert!(matches!(resp, ServerMessage::Pong { .. }));
}

#[test]
fn request_timeout_does_not_close_connection_or_accept_late_response() {
    let daemon = spawn_daemon(|stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        let mut pings = 0u32;
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            match msg {
                ClientMessage::Hello { id, .. } => write_msg(
                    &mut writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 1,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => write_msg(
                    &mut writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => write_msg(
                    &mut writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 7,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => write_msg(
                    &mut writer,
                    &ServerMessage::Subscribed {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                    },
                ),
                ClientMessage::Ping { id } => {
                    pings += 1;
                    if pings == 1 {
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    write_msg(&mut writer, &ServerMessage::Pong { id });
                }
                _ => {}
            }
        }
    });
    let session =
        Session::connect_at_with_timeout(&daemon.path, "extension", Duration::from_millis(250))
            .unwrap();
    let first = session
        .request(|id| ClientMessage::Ping { id })
        .err()
        .unwrap();
    assert!(matches!(first, RequestError::Timeout), "got {first:?}");
    // 迟到的响应被丢弃；连接仍可用，后续请求得到自己的响应。
    let second = session.request(|id| ClientMessage::Ping { id }).unwrap();
    match second {
        ServerMessage::Pong { id } => assert_eq!(id, 6),
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn eof_closes_events_and_fails_pending_requests() {
    let daemon = spawn_daemon(|stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            match msg {
                ClientMessage::Hello { id, .. } => write_msg(
                    &mut writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 1,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => write_msg(
                    &mut writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => write_msg(
                    &mut writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 7,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => {
                    write_msg(
                        &mut writer,
                        &ServerMessage::Subscribed {
                            id,
                            proto_version: PROTO_VERSION,
                            daemon_version: "0.4.0".into(),
                        },
                    );
                    return;
                }
                _ => {}
            }
        }
    });
    let session = Session::connect_at(&daemon.path, "extension").unwrap();
    match session.events().recv_timeout(Duration::from_secs(2)) {
        Err(RecvTimeoutError::Disconnected) => {}
        other => panic!("expected disconnected events, got {other:?}"),
    }
    let err = session
        .request(|id| ClientMessage::Ping { id })
        .err()
        .unwrap();
    assert!(matches!(err, RequestError::DaemonClosed), "got {err:?}");
}
