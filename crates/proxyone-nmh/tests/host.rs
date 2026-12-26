#![cfg(any(unix, windows))]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proxyone_ipc::transport::{LocalListener, LocalStream};
use proxyone_protocol::{
    Action, ActionOutcomeWire, ClientMessage, ErrorCode, PROTO_VERSION, ProtocolError,
    RuleLookupWire, RuntimeView, SaveOutcomeWire, ServerMessage, SplitStatusWire, StateResponse,
    ToastTone, UpdateStatusWire,
};
use proxyone_types::config::{Config, RouteAction, RouteRule, SplitRouting};
use proxyone_types::engine::{LogEntry, LogLevel, Phase, Snapshot};
use serde_json::{Value, json};

fn test_id() -> &'static str {
    "abcdefghijklmnopabcdefghijklmnop"
}

fn stopped_snapshot() -> Snapshot {
    Snapshot {
        phase: Phase::Stopped,
        listen: "127.0.0.1:8888".into(),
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
            daemon_instance: 77,
            config_revision: 3,
            log_epoch: 5,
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
        cfg_path: "/tmp/proxyone-nmh-test/config.db".into(),
        warnings: vec!["测试告警".into()],
        config_revision: 3,
        log_epoch: 5,
        notices: Vec::new(),
    }
}

fn log_entry(msg: &str) -> LogEntry {
    LogEntry {
        time: "12:00:00".into(),
        level: LogLevel::Info,
        msg: msg.into(),
    }
}

fn sample_rule() -> RouteRule {
    RouteRule {
        host: "example.com".into(),
        action: RouteAction::Cf,
        ..RouteRule::default()
    }
}

fn write_frame_bytes<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).unwrap();
    writer.write_all(&len.to_ne_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

fn write_frame_value(writer: &mut impl Write, value: &Value) {
    let bytes = serde_json::to_vec(value).unwrap();
    write_frame_bytes(writer, &bytes).unwrap();
}

fn read_frame_bytes<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "partial header",
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_ne_bytes(header) as usize;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_line(writer: &Arc<Mutex<LocalStream>>, line: &str) {
    let mut w = writer.lock().unwrap();
    let _ = w.write_all(line.as_bytes());
    let _ = w.write_all(b"\n");
    let _ = w.flush();
}

fn send_protocol(writer: &Arc<Mutex<LocalStream>>, msg: &ServerMessage) {
    let line = serde_json::to_string(msg).unwrap();
    write_line(writer, &line);
}

struct TestDaemon {
    xdg_dir: PathBuf,
    /// 控制通道端点：Unix 为 socket 文件，Windows 为 `\\.\pipe\<name>`。
    endpoint: PathBuf,
    /// 让 Host 子进程把默认端点指向本假 daemon 的环境变量 (key, value)：
    /// Unix `XDG_RUNTIME_DIR=<dir>`；Windows `PROXYONE_PIPE_NAME=<name>`（测试专用）。
    endpoint_env: (String, String),
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = LocalStream::connect(&self.endpoint);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.xdg_dir);
    }
}

fn temp_dir(prefix: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "proxyone-nmh-{prefix}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_daemon<F>(handler: F) -> TestDaemon
where
    F: Fn(LocalStream, usize) + Send + Sync + 'static,
{
    let xdg_dir = temp_dir("daemon");
    #[cfg(unix)]
    let (endpoint, endpoint_env) = {
        let sock_dir = xdg_dir.join("proxyone");
        std::fs::create_dir_all(&sock_dir).unwrap();
        (
            sock_dir.join("control.sock"),
            (
                "XDG_RUNTIME_DIR".to_string(),
                xdg_dir.to_string_lossy().into_owned(),
            ),
        )
    };
    #[cfg(windows)]
    let (endpoint, endpoint_env) = {
        let name = format!(
            "proxyone-nmh-test-{}",
            xdg_dir.file_name().unwrap().to_string_lossy()
        );
        (
            PathBuf::from(format!(r"\\.\pipe\{name}")),
            ("PROXYONE_PIPE_NAME".to_string(), name),
        )
    };
    let listener = LocalListener::bind(&endpoint).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handler = Arc::new(handler);
    let handle = std::thread::spawn(move || {
        let mut conn_index = 0usize;
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok(stream) => {
                    conn_index += 1;
                    handler(stream, conn_index);
                }
                Err(_) => break,
            }
        }
    });
    TestDaemon {
        xdg_dir,
        endpoint,
        endpoint_env,
        stop,
        handle: Some(handle),
    }
}

struct HostChild {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Value>,
}

impl HostChild {
    fn spawn(endpoint_env: &(String, String), extra_path: Option<&Path>) -> Self {
        let bin = env!("CARGO_BIN_EXE_proxyone-nmh");
        let mut cmd = Command::new(bin);
        cmd.arg(format!("chrome-extension://{}/", test_id()))
            .env(&endpoint_env.0, &endpoint_env.1)
            .env("PROXYONE_NMH_EXTENSION_ID", test_id())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dir) = extra_path {
            let old = std::env::var_os("PATH").unwrap_or_default();
            let sep = if cfg!(windows) { ";" } else { ":" };
            let joined = format!("{}{sep}{}", dir.display(), old.to_string_lossy());
            cmd.env("PATH", joined);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = stdout;
            while let Ok(Some(bytes)) = read_frame_bytes(&mut reader) {
                if let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            frames: rx,
        }
    }

    fn send(&mut self, value: &Value) {
        write_frame_value(self.stdin.as_mut().unwrap(), value);
    }

    fn recv(&self, timeout: Duration) -> Value {
        self.frames
            .recv_timeout(timeout)
            .unwrap_or_else(|e| panic!("等待 Host 消息超时/失败: {e}"))
    }

    fn recv_kind(&self, kind: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "未收到 kind={kind}（等待超时）");
            match self.frames.recv_timeout(remaining) {
                Ok(frame) => {
                    if frame.get("kind").and_then(Value::as_str) == Some(kind) {
                        return frame;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("未收到 kind={kind}（等待超时）");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("未收到 kind={kind}（Host 输出已关闭）");
                }
            }
        }
    }

    /// 等待指定 id 的 result，并返回期间收到的其他帧供兼容性断言使用。
    fn recv_result(&self, id: u64, timeout: Duration) -> (Value, Vec<Value>) {
        let deadline = Instant::now() + timeout;
        let mut others = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "未收到 result id={id}（等待超时）");
            match self.frames.recv_timeout(remaining) {
                Ok(frame) => {
                    if frame.get("kind").and_then(Value::as_str) == Some("result")
                        && frame.get("id").and_then(Value::as_u64) == Some(id)
                    {
                        return (frame, others);
                    }
                    others.push(frame);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("未收到 result id={id}（等待超时）");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("未收到 result id={id}（Host 输出已关闭）");
                }
            }
        }
    }

    fn close_stdin_and_wait(&mut self) -> i32 {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("Host 未在 2 秒内退出");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for HostChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn host_flows_messages_and_respects_compatibility_contract() {
    let received: Arc<Mutex<Vec<ClientMessage>>> = Arc::new(Mutex::new(Vec::new()));
    let (ev_tx, ev_rx) = mpsc::channel::<String>();
    let ev_rx = Arc::new(Mutex::new(Some(ev_rx)));
    let received2 = received.clone();
    let after_reset = Arc::new(AtomicBool::new(false));
    let after_reset2 = after_reset.clone();

    let daemon = spawn_daemon(move |stream, _idx| {
        let reader = BufReader::new(stream.try_clone().unwrap());
        let writer = Arc::new(Mutex::new(stream));
        let mut event_thread: Option<JoinHandle<()>> = None;
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            received2.lock().unwrap().push(msg.clone());
            match msg {
                ClientMessage::Hello { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 77,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => {
                    send_protocol(
                        &writer,
                        &ServerMessage::State {
                            id,
                            state: sample_state(),
                        },
                    );
                }
                ClientMessage::GetLogs { id } => {
                    let (epoch, entries) = if after_reset2.load(Ordering::SeqCst) {
                        (6u64, vec![log_entry("after reset")])
                    } else {
                        (5u64, vec![log_entry("first"), log_entry("second")])
                    };
                    send_protocol(&writer, &ServerMessage::Logs { id, epoch, entries });
                }
                ClientMessage::Subscribe { id } => {
                    send_protocol(
                        &writer,
                        &ServerMessage::Subscribed {
                            id,
                            proto_version: PROTO_VERSION,
                            daemon_version: "0.4.0".into(),
                        },
                    );
                    if let Some(rx) = ev_rx.lock().unwrap().take() {
                        let writer2 = writer.clone();
                        event_thread = Some(std::thread::spawn(move || {
                            for line in rx {
                                write_line(&writer2, &line);
                            }
                        }));
                    }
                }
                ClientMessage::Action { id, action } => {
                    let message = match action {
                        Action::SetSysproxy { .. } => Some("已切换系统代理".to_string()),
                        _ => None,
                    };
                    send_protocol(
                        &writer,
                        &ServerMessage::ActionDone {
                            id,
                            outcome: ActionOutcomeWire {
                                restarted: false,
                                message,
                                revision: 4,
                            },
                        },
                    );
                }
                ClientMessage::GetRules { id } => send_protocol(
                    &writer,
                    &ServerMessage::Rules {
                        id,
                        rules: vec![sample_rule()],
                        revision: 9,
                    },
                ),
                ClientMessage::RuleLookup { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::RuleLookupResult {
                        id,
                        result: RuleLookupWire {
                            rule: Some(0),
                            action: RouteAction::Cf,
                            engine_running: true,
                            source: None,
                            detail: None,
                        },
                    },
                ),
                ClientMessage::RuleAdd { id, .. }
                | ClientMessage::RuleUpdate { id, .. }
                | ClientMessage::RuleDelete { id, .. }
                | ClientMessage::RuleMove { id, .. }
                | ClientMessage::RuleSetEnabled { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::RuleChanged {
                        id,
                        rules: vec![sample_rule()],
                        outcome: SaveOutcomeWire {
                            restarted: false,
                            applied_live: true,
                            revision: 10,
                        },
                    },
                ),
                other => send_protocol(
                    &writer,
                    &ServerMessage::Error {
                        id: other.id(),
                        error: ProtocolError::new(ErrorCode::BadRequest, "unexpected"),
                    },
                ),
            }
        }
        drop(event_thread);
    });

    // Linux：用假 systemctl 记录「启动后台服务」的命令行。
    // Windows：启动方式是拉起同目录的 proxyone.exe，测试不得真的拉起 daemon，
    // 因此不设置 PATH、不断言 start_service 的结果。
    #[cfg(unix)]
    let (fakebin, systemctl_log) = {
        let fakebin = temp_dir("fakebin");
        let systemctl_log = fakebin.join("systemctl.log");
        let systemctl = fakebin.join("systemctl");
        std::fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                systemctl_log.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (fakebin, systemctl_log)
    };
    #[cfg(unix)]
    let extra_path: Option<&Path> = Some(fakebin.as_path());
    #[cfg(windows)]
    let extra_path: Option<&Path> = None;

    let mut host = HostChild::spawn(&daemon.endpoint_env, extra_path);

    let hello = host.recv(Duration::from_secs(2));
    assert_eq!(hello["kind"], "hello");
    assert_eq!(hello["wire_version"], 1);
    assert_eq!(hello["host_version"], env!("CARGO_PKG_VERSION"));
    let caps = hello["capabilities"].as_array().unwrap();
    assert_eq!(caps.len(), 6);
    for cap in [
        "state",
        "logs",
        "action",
        "start_service",
        "custom_endpoint",
        "rules",
    ] {
        assert!(caps.iter().any(|v| v == cap), "缺少能力 {cap}");
    }

    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "connected");
    assert_eq!(status["daemon_version"], "0.4.0");
    assert_eq!(status["daemon_instance"], 77);
    let state = host.recv_kind("state", Duration::from_secs(2));
    assert_eq!(state["state"]["config_revision"], 3);
    assert_eq!(state["state"]["runtime_view"]["proto_version"], 2);
    assert_eq!(state["state"]["warnings"][0], "测试告警");
    // 收到 state 后立即发请求：会话必须在初始帧发出前安装好，否则会误回 daemon_not_running。
    host.send(&json!({"kind":"get_rules","id":99}));
    let (early_rules, others) = host.recv_result(99, Duration::from_secs(2));
    assert_eq!(early_rules["ok"], true, "{early_rules}");
    assert_eq!(early_rules["result"]["revision"], 9);
    let logs = others
        .into_iter()
        .find(|frame| frame.get("kind").and_then(Value::as_str) == Some("logs_snapshot"))
        .unwrap_or_else(|| host.recv_kind("logs_snapshot", Duration::from_secs(2)));
    assert_eq!(logs["epoch"], 5);
    assert_eq!(logs["entries"].as_array().unwrap().len(), 2);

    host.send(&json!({"kind":"ping","id":1}));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 1);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"], "pong");

    host.send(&json!({"kind":"get_state","id":2}));
    let res = host.recv_kind("result", Duration::from_secs(2));
    assert_eq!(res["id"], 2);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["config_revision"], 3);

    host.send(&json!({"kind":"get_logs","id":3}));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 3);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["epoch"], 5);
    assert_eq!(res["result"]["entries"].as_array().unwrap().len(), 2);

    host.send(&json!({
        "kind":"action","id":4,
        "payload":{"action":"set_sysproxy","on":true}
    }));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 4);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["revision"], 4);
    assert_eq!(res["result"]["restarted"], false);
    let action_seen = received.lock().unwrap().iter().any(|m| {
        matches!(
            m,
            ClientMessage::Action {
                action: Action::SetSysproxy { on: true },
                ..
            }
        )
    });
    assert!(action_seen, "daemon 应收到 set_sysproxy 动作");

    let before_forbidden = received.lock().unwrap().len();
    host.send(&json!({
        "kind":"action","id":5,
        "payload":{"action":"restart_daemon"}
    }));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 5);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "forbidden");
    assert_eq!(received.lock().unwrap().len(), before_forbidden);

    host.send(&json!({
        "kind":"action","id":6,
        "payload":{"action":"set_sysproxy"}
    }));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 6);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "failed");

    host.send(&json!({"kind":"future_kind","id":7}));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 7);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "unknown_request");

    #[cfg(unix)]
    {
        host.send(&json!({"kind":"start_service","id":8}));
        let res = host.recv(Duration::from_secs(2));
        assert_eq!(res["id"], 8);
        assert_eq!(res["ok"], true);
        assert!(res["result"]["message"].is_string());
        assert_eq!(
            std::fs::read_to_string(&systemctl_log).unwrap().trim(),
            "--user start proxyone.service"
        );
    }

    host.send(&json!({"kind":"get_rules","id":9}));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 9);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["revision"], 9);
    assert_eq!(res["result"]["rules"][0]["host"], "example.com");

    host.send(&json!({
        "kind":"rule_lookup","id":10,"host":"api.example.com","port":8443
    }));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 10);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["rule"], 0);
    assert_eq!(res["result"]["action"], "cf");
    assert_eq!(res["result"]["engine_running"], true);
    assert!(received.lock().unwrap().iter().any(|m| matches!(
        m,
        ClientMessage::RuleLookup { host, port: Some(8443), .. } if host == "api.example.com"
    )));

    host.send(&json!({
        "kind":"rule_add","id":11,"base_revision":9,"position":0,
        "rule":{"host":"api.example.com","action":"cf","candidates":["1.1.1.1"]}
    }));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 11);
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["rules"][0]["host"], "example.com");
    assert_eq!(res["result"]["outcome"]["applied_live"], true);
    assert_eq!(res["result"]["outcome"]["revision"], 10);
    assert!(received.lock().unwrap().iter().any(|m| matches!(
        m,
        ClientMessage::RuleAdd {
            base_revision: 9,
            position: Some(0),
            rule: RouteRule { host, action: RouteAction::Cf, candidates, .. },
            ..
        } if host == "api.example.com" && candidates == &vec!["1.1.1.1".to_string()]
    )));

    for (frame, expected) in [
        (
            json!({"kind":"rule_update","id":12,"base_revision":10,"index":1,
                   "rule":{"host":"a.example.com","action":"direct"}}),
            "update",
        ),
        (
            json!({"kind":"rule_delete","id":13,"base_revision":10,"index":1}),
            "delete",
        ),
        (
            json!({"kind":"rule_move","id":14,"base_revision":10,"from":2,"to":0}),
            "move",
        ),
        (
            json!({"kind":"rule_set_enabled","id":15,"base_revision":10,"index":0,"on":false}),
            "toggle",
        ),
        (
            json!({"kind":"action","id":16,"payload":{"action":"test_rule","idx":2}}),
            "test_rule",
        ),
    ] {
        host.send(&frame);
        let res = host.recv(Duration::from_secs(2));
        assert_eq!(res["id"], frame["id"]);
        assert_eq!(res["ok"], true, "{expected}: {res}");
        match expected {
            "test_rule" => {}
            _ => assert_eq!(res["result"]["outcome"]["revision"], 10),
        }
    }
    let seen = received.lock().unwrap();
    assert!(seen.iter().any(|m| matches!(
        m,
        ClientMessage::RuleUpdate { index: 1, rule: RouteRule { host, action: RouteAction::Direct, .. }, .. }
            if host == "a.example.com"
    )));
    assert!(
        seen.iter()
            .any(|m| matches!(m, ClientMessage::RuleDelete { index: 1, .. }))
    );
    assert!(
        seen.iter()
            .any(|m| matches!(m, ClientMessage::RuleMove { from: 2, to: 0, .. }))
    );
    assert!(seen.iter().any(|m| matches!(
        m,
        ClientMessage::RuleSetEnabled {
            index: 0,
            on: false,
            ..
        }
    )));
    assert!(seen.iter().any(|m| matches!(
        m,
        ClientMessage::Action {
            action: Action::TestRule { idx: 2 },
            ..
        }
    )));
    drop(seen);

    let before_invalid = received.lock().unwrap().len();
    host.send(&json!({"kind":"rule_lookup","id":17}));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 17);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "failed");
    assert_eq!(received.lock().unwrap().len(), before_invalid);

    // LogReset：Host 主动 GetLogs 并下发 logs_snapshot，不转发 LogReset 事件。
    after_reset.store(true, Ordering::SeqCst);
    ev_tx
        .send(serde_json::to_string(&ServerMessage::LogReset { epoch: 6 }).unwrap())
        .unwrap();
    let logs = host.recv_kind("logs_snapshot", Duration::from_secs(2));
    assert_eq!(logs["epoch"], 6);
    assert_eq!(logs["entries"].as_array().unwrap().len(), 1);
    assert_eq!(logs["entries"][0]["msg"], "after reset");

    // 已知事件原样包成 event 转发。
    ev_tx
        .send(
            serde_json::to_string(&ServerMessage::Toast {
                tone: ToastTone::Info,
                message: "提示消息".into(),
            })
            .unwrap(),
        )
        .unwrap();
    let event = host.recv_kind("event", Duration::from_secs(2));
    assert_eq!(event["event"]["type"], "toast");
    assert_eq!(event["event"]["message"], "提示消息");

    // 未知事件原样转发（兼容契约）。
    ev_tx
        .send(r#"{"type":"future_event","payload":{"x":1}}"#.into())
        .unwrap();
    let event = host.recv_kind("event", Duration::from_secs(2));
    assert_eq!(event["event"]["type"], "future_event");
    assert_eq!(event["event"]["payload"]["x"], 1);

    let code = host.close_stdin_and_wait();
    assert_eq!(code, 0);
    drop(ev_tx);
    drop(daemon);
    #[cfg(unix)]
    let _ = std::fs::remove_dir_all(&fakebin);
}

#[test]
fn host_reconnects_after_daemon_disconnect() {
    let connections = Arc::new(AtomicUsize::new(0));
    let connections2 = connections.clone();
    let daemon = spawn_daemon(move |stream, _idx| {
        connections2.fetch_add(1, Ordering::SeqCst);
        let reader = BufReader::new(stream.try_clone().unwrap());
        let writer = Arc::new(Mutex::new(stream));
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            match msg {
                ClientMessage::Hello { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 77,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => send_protocol(
                    &writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => send_protocol(
                    &writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 5,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => {
                    send_protocol(
                        &writer,
                        &ServerMessage::Subscribed {
                            id,
                            proto_version: PROTO_VERSION,
                            daemon_version: "0.4.0".into(),
                        },
                    );
                    // 立即断开，验证 Host 发 disconnected 并退避重连。
                    break;
                }
                _ => {}
            }
        }
    });
    let mut host = HostChild::spawn(&daemon.endpoint_env, None);
    let hello = host.recv(Duration::from_secs(2));
    assert_eq!(hello["kind"], "hello");
    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "connected");
    host.recv_kind("state", Duration::from_secs(2));
    host.recv_kind("logs_snapshot", Duration::from_secs(2));

    let disconnected = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(disconnected["state"], "disconnected");
    assert_eq!(disconnected["reason"], "daemon_not_running");

    let reconnected = host.recv_kind("status", Duration::from_secs(5));
    assert_eq!(reconnected["state"], "connected");
    assert!(connections.load(Ordering::SeqCst) >= 2);

    let code = host.close_stdin_and_wait();
    assert_eq!(code, 0);
    drop(daemon);
}

#[test]
fn host_reports_daemon_not_running_and_rejects_unknown_when_disconnected() {
    let dir = temp_dir("no-daemon");
    #[cfg(unix)]
    let endpoint_env = (
        "XDG_RUNTIME_DIR".to_string(),
        dir.to_string_lossy().into_owned(),
    );
    #[cfg(windows)]
    let endpoint_env = (
        "PROXYONE_PIPE_NAME".to_string(),
        format!(
            "proxyone-nmh-no-daemon-{}",
            dir.file_name().unwrap().to_string_lossy()
        ),
    );
    let mut host = HostChild::spawn(&endpoint_env, None);
    let hello = host.recv(Duration::from_secs(2));
    assert_eq!(hello["kind"], "hello");
    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "disconnected");
    assert_eq!(status["reason"], "daemon_not_running");
    host.send(&json!({"kind":"get_state","id":2}));
    let res = host.recv_kind("result", Duration::from_secs(2));
    assert_eq!(res["id"], 2);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "daemon_not_running");
    host.send(&json!({"kind":"future_kind","id":3}));
    let res = host.recv(Duration::from_secs(2));
    assert_eq!(res["id"], 3);
    assert_eq!(res["error"]["code"], "unknown_request");
    let code = host.close_stdin_and_wait();
    assert_eq!(code, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

fn labeled_daemon(
    instance: u64,
    version: &'static str,
    log_msg: &'static str,
) -> (TestDaemon, mpsc::Sender<String>) {
    let (ev_tx, ev_rx) = mpsc::channel::<String>();
    let ev_rx = Arc::new(Mutex::new(Some(ev_rx)));
    let daemon = spawn_daemon(move |stream, _idx| {
        let reader = BufReader::new(stream.try_clone().unwrap());
        let writer = Arc::new(Mutex::new(stream));
        let mut event_thread: Option<JoinHandle<()>> = None;
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            match msg {
                ClientMessage::Hello { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: version.into(),
                        daemon_instance: instance,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => {
                    let mut state = sample_state();
                    state.runtime_view.daemon_version = version.into();
                    state.runtime_view.daemon_instance = instance;
                    send_protocol(&writer, &ServerMessage::State { id, state });
                }
                ClientMessage::GetLogs { id } => send_protocol(
                    &writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: instance,
                        entries: vec![log_entry(log_msg)],
                    },
                ),
                ClientMessage::Subscribe { id } => {
                    send_protocol(
                        &writer,
                        &ServerMessage::Subscribed {
                            id,
                            proto_version: PROTO_VERSION,
                            daemon_version: version.into(),
                        },
                    );
                    if let Some(rx) = ev_rx.lock().unwrap().take() {
                        let writer2 = writer.clone();
                        event_thread = Some(std::thread::spawn(move || {
                            for line in rx {
                                write_line(&writer2, &line);
                            }
                        }));
                    }
                }
                other => send_protocol(
                    &writer,
                    &ServerMessage::Error {
                        id: other.id(),
                        error: ProtocolError::new(ErrorCode::BadRequest, "unexpected"),
                    },
                ),
            }
        }
        drop(event_thread);
    });
    (daemon, ev_tx)
}

#[test]
fn host_switches_endpoint_and_isolates_old_session() {
    let (daemon_a, ev_a) = labeled_daemon(101, "0.4.0-a", "from-a");
    let (daemon_b, ev_b) = labeled_daemon(102, "0.4.0-b", "from-b");
    let mut host = HostChild::spawn(&daemon_a.endpoint_env, None);

    let hello = host.recv(Duration::from_secs(2));
    assert_eq!(hello["kind"], "hello");
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "custom_endpoint")
    );

    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "connected");
    assert_eq!(status["daemon_instance"], 101);
    let state = host.recv_kind("state", Duration::from_secs(2));
    assert_eq!(state["state"]["runtime_view"]["daemon_instance"], 101);
    let logs = host.recv_kind("logs_snapshot", Duration::from_secs(2));
    assert_eq!(logs["entries"][0]["msg"], "from-a");

    // 初始默认连接的事件转发正常。
    ev_a.send(
        serde_json::to_string(&ServerMessage::Toast {
            tone: ToastTone::Info,
            message: "event-a".into(),
        })
        .unwrap(),
    )
    .unwrap();
    let event = host.recv_kind("event", Duration::from_secs(2));
    assert_eq!(event["event"]["message"], "event-a");

    // 非法相对路径被拒绝，且不影响当前连接。
    host.send(&json!({"kind":"set_endpoint","id":10,"endpoint":"relative.sock"}));
    let (res, _) = host.recv_result(10, Duration::from_secs(2));
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "failed");
    assert!(
        res["error"]["message"]
            .as_str()
            .unwrap()
            .contains("绝对路径")
    );
    host.send(&json!({"kind":"ping","id":11}));
    let (res, _) = host.recv_result(11, Duration::from_secs(2));
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"], "pong");

    // 切换到 daemon B。
    let sock_b = daemon_b.endpoint.clone();
    host.send(&json!({
        "kind":"set_endpoint","id":12,
        "endpoint": sock_b.to_str().unwrap()
    }));
    let (res, _) = host.recv_result(12, Duration::from_secs(2));
    assert_eq!(res["ok"], true);
    assert_eq!(res["result"]["endpoint"], sock_b.to_str().unwrap());
    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "connected");
    assert_eq!(status["daemon_instance"], 102);
    let state = host.recv_kind("state", Duration::from_secs(2));
    assert_eq!(state["state"]["runtime_view"]["daemon_instance"], 102);
    let logs = host.recv_kind("logs_snapshot", Duration::from_secs(2));
    assert_eq!(logs["epoch"], 102);
    assert_eq!(logs["entries"][0]["msg"], "from-b");

    // 旧 daemon A 的事件在切换后不得泄漏。
    ev_a.send(
        serde_json::to_string(&ServerMessage::Toast {
            tone: ToastTone::Info,
            message: "stale-a".into(),
        })
        .unwrap(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    match host.frames.recv_timeout(Duration::from_millis(100)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Ok(frame) => panic!("切换后收到不该出现的帧: {frame}"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("Host 输出意外关闭"),
    }

    // 切到不存在的地址：接受设置后报告 daemon_not_running。
    #[cfg(unix)]
    let missing = daemon_a
        .xdg_dir
        .parent()
        .unwrap()
        .join("proxyone-nmh-missing-endpoint")
        .join("control.sock");
    #[cfg(windows)]
    let missing = PathBuf::from(format!(
        r"\\.\pipe\proxyone-nmh-missing-{}",
        std::process::id()
    ));
    host.send(&json!({
        "kind":"set_endpoint","id":14,
        "endpoint": missing.to_str().unwrap()
    }));
    let (res, _) = host.recv_result(14, Duration::from_secs(2));
    assert_eq!(res["ok"], true);
    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "disconnected");
    assert_eq!(status["reason"], "daemon_not_running");

    // 空字符串恢复默认地址，并重新连回 daemon A。
    host.send(&json!({"kind":"set_endpoint","id":15,"endpoint":""}));
    let (res, _) = host.recv_result(15, Duration::from_secs(2));
    assert_eq!(res["ok"], true);
    let expected_a = daemon_a.endpoint.clone();
    assert_eq!(res["result"]["endpoint"], expected_a.to_str().unwrap());
    let status = host.recv_kind("status", Duration::from_secs(2));
    assert_eq!(status["state"], "connected");
    assert_eq!(status["daemon_instance"], 101);
    let state = host.recv_kind("state", Duration::from_secs(2));
    assert_eq!(state["state"]["runtime_view"]["daemon_instance"], 101);
    let logs = host.recv_kind("logs_snapshot", Duration::from_secs(2));
    assert_eq!(logs["entries"][0]["msg"], "from-a");

    let code = host.close_stdin_and_wait();
    assert_eq!(code, 0);
    drop(ev_a);
    drop(ev_b);
    drop(daemon_a);
    drop(daemon_b);
}

#[test]
fn host_hides_and_blocks_split_routing_when_daemon_lacks_capability() {
    let received: Arc<Mutex<Vec<ClientMessage>>> = Arc::new(Mutex::new(Vec::new()));
    let received2 = received.clone();
    let daemon = spawn_daemon(move |stream, _idx| {
        let reader = BufReader::new(stream.try_clone().unwrap());
        let writer = Arc::new(Mutex::new(stream));
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            received2.lock().unwrap().push(msg.clone());
            match msg {
                ClientMessage::Hello { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 77,
                        capabilities: Vec::new(),
                    },
                ),
                ClientMessage::GetState { id } => send_protocol(
                    &writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => send_protocol(
                    &writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 5,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => send_protocol(
                    &writer,
                    &ServerMessage::Subscribed {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                    },
                ),
                other => send_protocol(
                    &writer,
                    &ServerMessage::Error {
                        id: other.id(),
                        error: ProtocolError::new(ErrorCode::BadRequest, "unexpected"),
                    },
                ),
            }
        }
    });

    let mut host = HostChild::spawn(&daemon.endpoint_env, None);
    let hello = host.recv(Duration::from_secs(2));
    assert_eq!(hello["kind"], "hello");
    let caps = hello["capabilities"].as_array().unwrap();
    assert_eq!(caps.len(), 6);
    assert!(!caps.iter().any(|v| v == "split_routing"));
    // 旧 daemon 不应收到带 split_routing 的第二个 hello，connected 后下一帧即 status。
    let status = host.recv(Duration::from_secs(2));
    assert_eq!(status["kind"], "status");
    assert_eq!(status["state"], "connected");
    host.recv_kind("state", Duration::from_secs(2));
    host.recv_kind("logs_snapshot", Duration::from_secs(2));

    host.send(&json!({"kind":"get_split_status","id":20}));
    let (res, others) = host.recv_result(20, Duration::from_secs(2));
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "unknown_request");
    assert!(
        !others
            .iter()
            .any(|frame| frame.get("kind").and_then(Value::as_str) == Some("hello")),
        "旧 daemon 不应触发带能力的 hello: {others:?}"
    );

    host.send(&json!({
        "kind":"set_split_routing","id":21,"base_revision":3,
        "split_routing":{"enabled":true,"auto_update":false,"update_interval_hours":12}
    }));
    let res = host.recv_kind("result", Duration::from_secs(2));
    assert_eq!(res["id"], 21);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "unknown_request");

    host.send(&json!({"kind":"split_update","id":22}));
    let res = host.recv_kind("result", Duration::from_secs(2));
    assert_eq!(res["id"], 22);
    assert_eq!(res["ok"], false);
    assert_eq!(res["error"]["code"], "unknown_request");

    let code = host.close_stdin_and_wait();
    assert_eq!(code, 0);
    let seen = received.lock().unwrap();
    assert!(
        !seen.iter().any(|msg| matches!(
            msg,
            ClientMessage::GetSplitStatus { .. }
                | ClientMessage::SplitUpdate { .. }
                | ClientMessage::SetSplitRouting { .. }
        )),
        "旧 daemon 不应收到自动分流请求"
    );
    drop(seen);
    drop(daemon);
}

#[test]
fn host_advertises_split_routing_only_with_capable_daemon() {
    let received: Arc<Mutex<Vec<ClientMessage>>> = Arc::new(Mutex::new(Vec::new()));
    let received2 = received.clone();
    let daemon = spawn_daemon(move |stream, _idx| {
        let reader = BufReader::new(stream.try_clone().unwrap());
        let writer = Arc::new(Mutex::new(stream));
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(&line) else {
                continue;
            };
            received2.lock().unwrap().push(msg.clone());
            match msg {
                ClientMessage::Hello { id, .. } => send_protocol(
                    &writer,
                    &ServerMessage::Hello {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                        daemon_instance: 77,
                        capabilities: vec!["split_routing".into()],
                    },
                ),
                ClientMessage::GetState { id } => send_protocol(
                    &writer,
                    &ServerMessage::State {
                        id,
                        state: sample_state(),
                    },
                ),
                ClientMessage::GetLogs { id } => send_protocol(
                    &writer,
                    &ServerMessage::Logs {
                        id,
                        epoch: 5,
                        entries: Vec::new(),
                    },
                ),
                ClientMessage::Subscribe { id } => send_protocol(
                    &writer,
                    &ServerMessage::Subscribed {
                        id,
                        proto_version: PROTO_VERSION,
                        daemon_version: "0.4.0".into(),
                    },
                ),
                ClientMessage::GetSplitStatus { id } => send_protocol(
                    &writer,
                    &ServerMessage::SplitStatus {
                        id,
                        status: SplitStatusWire {
                            enabled: true,
                            auto_update: false,
                            updating: false,
                            gfwlist_loaded: true,
                            geosite_loaded: true,
                            geoip_loaded: true,
                            gfwlist_entries: 4187,
                            geosite_entries: 111654,
                            data_version: 42,
                            last_update: Some(1700),
                            last_attempt: Some(1700),
                            last_error: None,
                        },
                    },
                ),
                ClientMessage::SetSplitRouting {
                    id, base_revision, ..
                } => send_protocol(
                    &writer,
                    &ServerMessage::ConfigSaved {
                        id,
                        outcome: SaveOutcomeWire {
                            restarted: true,
                            applied_live: false,
                            revision: base_revision + 1,
                        },
                    },
                ),
                ClientMessage::SplitUpdate { id } => send_protocol(
                    &writer,
                    &ServerMessage::ActionDone {
                        id,
                        outcome: ActionOutcomeWire {
                            restarted: false,
                            message: Some("自动分流数据已更新".into()),
                            revision: 4,
                        },
                    },
                ),
                other => send_protocol(
                    &writer,
                    &ServerMessage::Error {
                        id: other.id(),
                        error: ProtocolError::new(ErrorCode::BadRequest, "unexpected"),
                    },
                ),
            }
        }
    });

    let mut host = HostChild::spawn(&daemon.endpoint_env, None);
    let initial = host.recv(Duration::from_secs(2));
    assert_eq!(initial["kind"], "hello");
    assert_eq!(initial["capabilities"].as_array().unwrap().len(), 6);
    assert!(
        !initial["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "split_routing")
    );

    let upgraded = host.recv(Duration::from_secs(2));
    assert_eq!(upgraded["kind"], "hello");
    let caps = upgraded["capabilities"].as_array().unwrap();
    assert_eq!(caps.len(), 7);
    assert!(caps.iter().any(|v| v == "split_routing"));

    let status = host.recv(Duration::from_secs(2));
    assert_eq!(status["kind"], "status");
    assert_eq!(status["state"], "connected");
    host.recv_kind("state", Duration::from_secs(2));
    host.recv_kind("logs_snapshot", Duration::from_secs(2));

    host.send(&json!({"kind":"get_split_status","id":30}));
    let (res, _) = host.recv_result(30, Duration::from_secs(2));
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["result"]["enabled"], true);
    assert_eq!(res["result"]["gfwlist_entries"], 4187);
    assert_eq!(res["result"]["data_version"], 42);

    host.send(&json!({
        "kind":"set_split_routing","id":31,"base_revision":3,
        "split_routing":{"enabled":true,"auto_update":false,"update_interval_hours":12}
    }));
    let (res, _) = host.recv_result(31, Duration::from_secs(2));
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["result"]["revision"], 4);
    assert_eq!(res["result"]["restarted"], true);

    host.send(&json!({"kind":"split_update","id":32}));
    let (res, _) = host.recv_result(32, Duration::from_secs(2));
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["result"]["message"], "自动分流数据已更新");

    let seen = received.lock().unwrap();
    assert!(seen.iter().any(|msg| matches!(
        msg,
        ClientMessage::SetSplitRouting {
            base_revision: 3,
            split_routing: SplitRouting {
                enabled: true,
                auto_update: false,
                update_interval_hours: 12,
                ..
            },
            ..
        }
    )));
    assert!(
        seen.iter()
            .any(|msg| matches!(msg, ClientMessage::SplitUpdate { .. }))
    );
    drop(seen);

    let code = host.close_stdin_and_wait();
    assert_eq!(code, 0);
    drop(daemon);
}

#[test]
fn manifest_and_origin_cli_behaviour() {
    let bin = env!("CARGO_BIN_EXE_proxyone-nmh");
    let dir = temp_dir("cli");
    let path = dir.join("proxyone-nmh");
    let out = Command::new(bin)
        .args(["--print-manifest", path.to_str().unwrap()])
        .env("PROXYONE_NMH_EXTENSION_ID", test_id())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(manifest["name"], "com.zhuchentong.proxyone");
    assert_eq!(manifest["type"], "stdio");
    assert_eq!(manifest["path"], path.to_str().unwrap());
    assert_eq!(
        manifest["allowed_origins"][0],
        format!("chrome-extension://{}/", test_id())
    );

    let rel = Command::new(bin)
        .args(["--print-manifest", "relative/proxyone-nmh"])
        .env("PROXYONE_NMH_EXTENSION_ID", test_id())
        .output()
        .unwrap();
    assert!(!rel.status.success());
    assert!(rel.stdout.is_empty());

    let bad_origin = Command::new(bin)
        .arg("chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/")
        .env("PROXYONE_NMH_EXTENSION_ID", test_id())
        .output()
        .unwrap();
    assert_eq!(bad_origin.status.code(), Some(2));
    assert!(bad_origin.stdout.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
