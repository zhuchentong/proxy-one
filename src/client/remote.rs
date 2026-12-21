//! Linux 桌面 GUI 的本地 IPC 客户端：连接 `proxyone --daemon` 的 Unix socket。
//!
//! - 缓存 daemon 推送的 [`RuntimeView`]、配置 revision、日志与时间线；
//! - 断线后每秒重连，并重新拉取状态/日志/时间线；
//! - 写请求同步等待响应（单连接 reader 线程按 `id` 分发），事件由 reader
//!   线程更新缓存并记入事件队列，由 GUI 主循环消费。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::engine::{CellKind, CheckSample, LogEntry, Snapshot, TimelineCell};
use crate::protocol::{
    Action, ActionOutcomeWire, CellKindWire, ClientMessage, ProtocolError, ServerMessage,
    StateResponse, TimelineCellWire, UpdateStatusWire,
};

use super::{BackendEvent, IncidentalChange, ReloadInfo, RuntimeSummary, SaveError, SaveOutcome};

const LOG_CAP: usize = 200;

/// daemon 控制 socket 路径：`$XDG_RUNTIME_DIR/proxyone/control.sock`；
/// 无 `XDG_RUNTIME_DIR` 时回退数据目录。
pub fn control_socket_path() -> PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(rt).join("proxyone").join("control.sock");
    }
    crate::platform::dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("control.sock")
}

#[derive(Debug)]
enum RequestError {
    Disconnected,
    Protocol(ProtocolError),
    Timeout,
    Io(String),
}

#[derive(Clone, Debug, Default)]
struct ClientData {
    connected: bool,
    ever_connected: bool,
    version_mismatch: Option<String>,
    state: Option<StateResponse>,
    logs: Vec<LogEntry>,
    logs_epoch: u64,
    timeline: Vec<Vec<TimelineCellWire>>,
    update: UpdateStatusWire,
    need_logs: bool,
}

struct Shared {
    data: Mutex<ClientData>,
    writer: Mutex<Option<UnixStream>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<ServerMessage>>>,
    events: Mutex<Vec<BackendEvent>>,
    next_id: AtomicU64,
    conn_id: AtomicU64,
}

impl Shared {
    fn push_event(&self, ev: BackendEvent) {
        self.events.lock().unwrap().push(ev);
    }

    fn disconnect(&self, conn_id: u64) {
        let current = self.conn_id.load(Ordering::SeqCst);
        if conn_id != 0 && conn_id != current {
            return;
        }
        let was_connected = {
            let mut d = self.data.lock().unwrap();
            let was = d.connected;
            d.connected = false;
            was
        };
        *self.writer.lock().unwrap() = None;
        if was_connected {
            let pending = std::mem::take(&mut *self.pending.lock().unwrap());
            drop(pending);
            self.push_event(BackendEvent::Disconnected);
        }
    }

    fn handle_incoming(&self, msg: ServerMessage) {
        if let Some(id) = response_id(&msg) {
            let tx = self.pending.lock().unwrap().remove(&id);
            if let Some(tx) = tx {
                let _ = tx.send(msg);
            }
            return;
        }
        match msg {
            ServerMessage::StateEvent { view } => {
                let rev = view.config_revision;
                let epoch = view.log_epoch;
                let update = view.update.clone();
                let mut d = self.data.lock().unwrap();
                d.update = update;
                if let Some(st) = d.state.as_mut() {
                    st.runtime_view = view;
                    st.config_revision = rev;
                    st.log_epoch = epoch;
                }
                if d.logs_epoch != epoch {
                    d.need_logs = true;
                }
            }
            ServerMessage::LogDelta { epoch, entries, .. } => {
                let mut d = self.data.lock().unwrap();
                if d.logs_epoch != epoch {
                    d.need_logs = true;
                } else {
                    d.logs.extend(entries);
                    if d.logs.len() > LOG_CAP {
                        let drop_n = d.logs.len() - LOG_CAP;
                        d.logs.drain(0..drop_n);
                    }
                }
            }
            ServerMessage::LogReset { epoch } => {
                let mut d = self.data.lock().unwrap();
                d.logs.clear();
                d.logs_epoch = epoch;
                d.need_logs = true;
                if let Some(st) = d.state.as_mut() {
                    st.log_epoch = epoch;
                    st.runtime_view.log_epoch = epoch;
                }
            }
            ServerMessage::ConfigChanged {
                revision,
                config,
                cfg_path,
                warnings,
                parse_error,
            } => {
                {
                    let mut d = self.data.lock().unwrap();
                    if let Some(st) = d.state.as_mut() {
                        st.config = config.clone();
                        st.cfg_path = cfg_path.clone();
                        st.config_revision = revision;
                        st.runtime_view.config_revision = revision;
                        st.warnings = warnings.clone();
                        st.parse_error = parse_error.clone();
                    }
                }
                self.push_event(BackendEvent::ConfigChanged {
                    revision,
                    config,
                    cfg_path,
                    warnings,
                    parse_error,
                });
            }
            ServerMessage::Toast { tone, message } => {
                self.push_event(BackendEvent::Toast { tone, message });
            }
            ServerMessage::DaemonNotice { kind, message } => {
                self.push_event(BackendEvent::DaemonNotice { kind, message });
            }
            ServerMessage::UpdateProgress { update } => {
                let mut d = self.data.lock().unwrap();
                d.update = update.clone();
                if let Some(st) = d.state.as_mut() {
                    st.runtime_view.update = update;
                }
            }
            _ => {}
        }
    }
}

fn response_id(msg: &ServerMessage) -> Option<u64> {
    match msg {
        ServerMessage::Hello { id, .. }
        | ServerMessage::State { id, .. }
        | ServerMessage::Logs { id, .. }
        | ServerMessage::Timeline { id, .. }
        | ServerMessage::Subscribed { id, .. }
        | ServerMessage::ConfigSaved { id, .. }
        | ServerMessage::Reloaded { id, .. }
        | ServerMessage::ActionDone { id, .. }
        | ServerMessage::Pong { id }
        | ServerMessage::Error { id, .. } => Some(*id),
        _ => None,
    }
}

pub struct RemoteBackend {
    shared: Arc<Shared>,
    last_connect: Instant,
    last_timeline: Option<Instant>,
}

impl RemoteBackend {
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            data: Mutex::new(ClientData::default()),
            writer: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            conn_id: AtomicU64::new(0),
        });
        let backend = Self {
            shared,
            last_connect: Instant::now() - Duration::from_secs(10),
            last_timeline: None,
        };
        if backend.try_connect() {
            // 初始化阶段由 App 直接读取 initial_state；清空握手产生的 Connected 事件，
            // 避免首帧重复合并配置。
            backend.shared.events.lock().unwrap().clear();
        }
        backend
    }

    pub fn connected(&self) -> bool {
        self.shared.data.lock().unwrap().connected
    }

    pub fn version_mismatch(&self) -> Option<String> {
        self.shared.data.lock().unwrap().version_mismatch.clone()
    }

    pub fn initial_state(&self) -> Option<StateResponse> {
        self.shared.data.lock().unwrap().state.clone()
    }

    pub fn runtime_summary(&self) -> Option<RuntimeSummary> {
        let d = self.shared.data.lock().unwrap();
        let st = d.state.as_ref()?;
        let v = &st.runtime_view;
        Some(RuntimeSummary {
            daemon_version: v.daemon_version.clone(),
            daemon_instance: v.daemon_instance,
            sysproxy_on: v.sysproxy_on,
            tun_cap: v.tun_cap,
            tun_cap_disk: v.tun_cap_disk,
            autostart: v.autostart,
            update: d.update.clone(),
        })
    }

    pub fn update_status(&self) -> UpdateStatusWire {
        self.shared.data.lock().unwrap().update.clone()
    }

    pub fn take_events(&self) -> Vec<BackendEvent> {
        std::mem::take(&mut *self.shared.events.lock().unwrap())
    }

    pub fn snapshot(&self) -> Snapshot {
        let d = self.shared.data.lock().unwrap();
        if let Some(st) = d.state.as_ref() {
            let mut snap = st.runtime_view.snapshot.clone();
            snap.logs = d.logs.clone();
            snap
        } else {
            Snapshot {
                phase: crate::engine::Phase::Stopped,
                listen: String::new(),
                error: None,
                upstreams: Vec::new(),
                active: None,
                logs: d.logs.clone(),
                pool: Default::default(),
                rules: Vec::new(),
            }
        }
    }

    pub fn timeline_snapshot(&self) -> Vec<Vec<TimelineCell>> {
        let d = self.shared.data.lock().unwrap();
        let now = Instant::now();
        d.timeline
            .iter()
            .map(|cells| {
                cells
                    .iter()
                    .map(|c| TimelineCell {
                        kind: match c.kind {
                            CellKindWire::Empty => CellKind::Empty,
                            CellKindWire::AllOk => CellKind::AllOk,
                            CellKindWire::AllFail => CellKind::AllFail,
                            CellKindWire::Mixed => CellKind::Mixed,
                        },
                        samples: c
                            .samples
                            .iter()
                            .map(|s| CheckSample {
                                at: now
                                    .checked_sub(Duration::from_millis(s.age_ms))
                                    .unwrap_or(now),
                                stamp: s.stamp.clone(),
                                latency_ms: s.latency_ms,
                            })
                            .collect(),
                    })
                    .collect()
            })
            .collect()
    }

    fn request(
        &self,
        build: impl FnOnce(u64) -> ClientMessage,
    ) -> Result<ServerMessage, RequestError> {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let msg = build(id);
        let line = serde_json::to_string(&msg)
            .map_err(|e| RequestError::Io(format!("编码请求失败: {e}")))?;
        let (tx, rx) = mpsc::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        {
            let mut guard = self.shared.writer.lock().unwrap();
            let Some(w) = guard.as_mut() else {
                drop(guard);
                self.shared.pending.lock().unwrap().remove(&id);
                return Err(RequestError::Disconnected);
            };
            let write_res = w
                .write_all(line.as_bytes())
                .and_then(|_| w.write_all(b"\n"))
                .and_then(|_| w.flush());
            if let Err(e) = write_res {
                drop(guard);
                self.shared.pending.lock().unwrap().remove(&id);
                let conn = self.shared.conn_id.load(Ordering::SeqCst);
                self.shared.disconnect(conn);
                return Err(RequestError::Io(e.to_string()));
            }
        }
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(ServerMessage::Error { error, .. }) => Err(RequestError::Protocol(error)),
            Ok(msg) => Ok(msg),
            Err(RecvTimeoutError::Timeout) => {
                self.shared.pending.lock().unwrap().remove(&id);
                Err(RequestError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(RequestError::Disconnected),
        }
    }

    fn try_connect(&self) -> bool {
        if self.connected() {
            return true;
        }
        let path = control_socket_path();
        let stream = match UnixStream::connect(&path) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let read_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return false,
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let conn_id = self.shared.conn_id.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut w = self.shared.writer.lock().unwrap();
            *w = Some(stream);
            let mut d = self.shared.data.lock().unwrap();
            d.connected = true;
            d.version_mismatch = None;
        }
        let shared = self.shared.clone();
        if std::thread::Builder::new()
            .name("proxyone-ipc-read".into())
            .spawn(move || reader_loop(read_stream, shared, conn_id))
            .is_err()
        {
            self.shared.disconnect(conn_id);
            return false;
        }

        // 1. Hello / 协议握手
        let (daemon_proto, _daemon_version, _instance) =
            match self.request(|id| ClientMessage::Hello {
                id,
                proto_version: crate::protocol::PROTO_VERSION,
                client_version: crate::update::CURRENT_VERSION.into(),
                role: "gui".into(),
            }) {
                Ok(ServerMessage::Hello {
                    proto_version,
                    daemon_version,
                    daemon_instance,
                    ..
                }) => (proto_version, daemon_version, daemon_instance),
                _ => {
                    self.shared.disconnect(conn_id);
                    return false;
                }
            };
        let mismatch = if daemon_proto != crate::protocol::PROTO_VERSION {
            Some(format!(
                "后台服务协议版本 v{daemon_proto} 与界面 v{} 不兼容，请重启界面或后台服务",
                crate::protocol::PROTO_VERSION
            ))
        } else {
            None
        };

        // 2. 初始状态
        let state = match self.request(|id| ClientMessage::GetState { id }) {
            Ok(ServerMessage::State { state, .. }) => state,
            _ => {
                self.shared.disconnect(conn_id);
                return false;
            }
        };
        let mut logs = Vec::new();
        let mut logs_epoch = state.log_epoch;
        if let Ok(ServerMessage::Logs { epoch, entries, .. }) =
            self.request(|id| ClientMessage::GetLogs { id })
        {
            logs = entries;
            logs_epoch = epoch;
        }
        let mut timeline = Vec::new();
        if let Ok(ServerMessage::Timeline { upstreams, .. }) =
            self.request(|id| ClientMessage::GetTimeline { id })
        {
            timeline = upstreams;
        }
        let sub_ok = match self.request(|id| ClientMessage::Subscribe { id }) {
            Ok(ServerMessage::Subscribed { .. }) => true,
            Ok(ServerMessage::Error { error, .. })
                if error.code == crate::protocol::ErrorCode::VersionMismatch =>
            {
                // 只读兼容性诊断仍可保留连接
                mismatch.is_some()
            }
            _ => false,
        };
        if !sub_ok && mismatch.is_none() {
            self.shared.disconnect(conn_id);
            return false;
        }

        let (first, update) = {
            let mut d = self.shared.data.lock().unwrap();
            let first = !d.ever_connected;
            d.ever_connected = true;
            d.version_mismatch = mismatch.clone();
            d.logs = logs;
            d.logs_epoch = logs_epoch;
            d.logs.truncate(LOG_CAP);
            d.timeline = timeline;
            d.update = state.runtime_view.update.clone();
            d.need_logs = false;
            d.state = Some(state.clone());
            (first, state.runtime_view.update.clone())
        };
        let _ = update;
        self.shared.push_event(BackendEvent::Connected {
            first,
            version_mismatch: mismatch,
            state,
        });
        true
    }

    /// 每帧调用：断线重连、拉取日志/时间线。
    pub fn poll(&mut self) {
        if !self.connected() {
            if self.last_connect.elapsed() >= Duration::from_secs(1) {
                self.last_connect = Instant::now();
                if self.try_connect() {
                    self.last_timeline = Some(Instant::now());
                }
            }
            return;
        }
        let need_logs = self.shared.data.lock().unwrap().need_logs;
        if need_logs
            && let Ok(ServerMessage::Logs { epoch, entries, .. }) =
                self.request(|id| ClientMessage::GetLogs { id })
        {
            let mut d = self.shared.data.lock().unwrap();
            d.logs = entries;
            d.logs.truncate(LOG_CAP);
            d.logs_epoch = epoch;
            let mismatch_epoch = d.state.as_ref().is_some_and(|st| st.log_epoch != epoch);
            d.need_logs = mismatch_epoch;
        }
        let due = self
            .last_timeline
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if due {
            self.last_timeline = Some(Instant::now());
            if let Ok(ServerMessage::Timeline { upstreams, .. }) =
                self.request(|id| ClientMessage::GetTimeline { id })
            {
                self.shared.data.lock().unwrap().timeline = upstreams;
            }
        }
    }

    pub fn action(&mut self, action: Action) -> Result<ActionOutcomeWire, String> {
        if let Some(msg) = self.version_mismatch() {
            return Err(msg);
        }
        match self.request(|id| ClientMessage::Action { id, action }) {
            Ok(ServerMessage::ActionDone { outcome, .. }) => {
                let mut d = self.shared.data.lock().unwrap();
                if let Some(st) = d.state.as_mut() {
                    st.config_revision = outcome.revision;
                    st.runtime_view.config_revision = outcome.revision;
                }
                Ok(outcome)
            }
            Ok(ServerMessage::Error { error, .. }) => Err(error.message),
            Ok(other) => Err(format!("意外响应: {other:?}")),
            Err(e) => Err(request_error_message(e)),
        }
    }

    pub fn save_config(
        &mut self,
        cfg: &Config,
        confirm_overwrite: bool,
        restart_if_running: bool,
    ) -> Result<SaveOutcome, SaveError> {
        if let Some(msg) = self.version_mismatch() {
            return Err(SaveError::VersionMismatch(msg));
        }
        let base_revision = self
            .shared
            .data
            .lock()
            .unwrap()
            .state
            .as_ref()
            .map(|s| s.config_revision)
            .unwrap_or(0);
        match self.request(|id| ClientMessage::SaveConfig {
            id,
            base_revision,
            config: cfg.clone(),
            confirm_overwrite,
            restart_if_running,
        }) {
            Ok(ServerMessage::ConfigSaved { outcome, .. }) => {
                {
                    let mut d = self.shared.data.lock().unwrap();
                    if let Some(st) = d.state.as_mut() {
                        st.config = cfg.clone();
                        st.config_revision = outcome.revision;
                        st.runtime_view.config_revision = outcome.revision;
                        st.parse_error = None;
                    }
                }
                Ok(SaveOutcome {
                    backup: outcome.backup.map(PathBuf::from),
                    restarted: outcome.restarted,
                    revision: outcome.revision,
                })
            }
            Ok(ServerMessage::Error { error, .. }) => Err(match error.code {
                crate::protocol::ErrorCode::NeedsConfirm => SaveError::NeedsConfirm,
                crate::protocol::ErrorCode::Conflict => SaveError::Conflict(error.message),
                crate::protocol::ErrorCode::VersionMismatch => {
                    SaveError::VersionMismatch(error.message)
                }
                _ => SaveError::Message(error.message),
            }),
            Ok(other) => Err(SaveError::Message(format!("意外响应: {other:?}"))),
            Err(RequestError::Protocol(e)) => Err(SaveError::Message(e.message)),
            Err(e) => Err(SaveError::Message(request_error_message(e))),
        }
    }

    pub fn persist_incidental(&mut self, change: &IncidentalChange) -> Result<u64, String> {
        let action = match change {
            IncidentalChange::Theme(v) => Action::SetTheme { theme: v.clone() },
            IncidentalChange::Sysproxy(v) => Action::SetSysproxy { on: *v },
            IncidentalChange::Tun(v) => Action::SetTun { on: *v },
            IncidentalChange::CloseHintShown(v) => Action::SetCloseHintShown { shown: *v },
        };
        let outcome = self.action(action)?;
        {
            let mut d = self.shared.data.lock().unwrap();
            if let Some(st) = d.state.as_mut() {
                change.apply_to(&mut st.config);
                st.config_revision = outcome.revision;
                st.runtime_view.config_revision = outcome.revision;
            }
        }
        Ok(outcome.revision)
    }

    pub fn reload_config(&mut self) -> Result<ReloadInfo, String> {
        if let Some(msg) = self.version_mismatch() {
            return Err(msg);
        }
        match self.request(|id| ClientMessage::ReloadConfig { id }) {
            Ok(ServerMessage::Reloaded {
                config_revision,
                config,
                warnings,
                parse_error,
                ..
            }) => {
                {
                    let mut d = self.shared.data.lock().unwrap();
                    if let Some(st) = d.state.as_mut() {
                        st.config = config.clone();
                        st.config_revision = config_revision;
                        st.runtime_view.config_revision = config_revision;
                        st.warnings = warnings.clone();
                        st.parse_error = parse_error.clone();
                    }
                }
                Ok(ReloadInfo {
                    config,
                    revision: config_revision,
                    warnings,
                    parse_error,
                })
            }
            Ok(ServerMessage::Error { error, .. }) => Err(error.message),
            Ok(other) => Err(format!("意外响应: {other:?}")),
            Err(e) => Err(request_error_message(e)),
        }
    }
}

fn request_error_message(e: RequestError) -> String {
    match e {
        RequestError::Disconnected => "后台服务未连接".into(),
        RequestError::Timeout => "后台服务响应超时".into(),
        RequestError::Io(m) => format!("后台服务连接错误: {m}"),
        RequestError::Protocol(p) => p.message,
    }
}

fn reader_loop(stream: UnixStream, shared: Arc<Shared>, conn_id: u64) {
    let reader = BufReader::new(stream);
    for line in reader.lines() {
        match line {
            Ok(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<ServerMessage>(&line) {
                    Ok(msg) => shared.handle_incoming(msg),
                    Err(e) => eprintln!("[WARN] 解析 daemon 消息失败: {e}"),
                }
            }
            Err(_) => break,
        }
    }
    shared.disconnect(conn_id);
}

// ---------- 隐藏到托盘时的托盘直连操作 ----------
//
// Sway/Wayland 下窗口隐藏到 scratchpad 后 compositor 不再送帧回调，
// eframe 的 `logic()` 会暂停。托盘菜单事件直接通过一次性 IPC 执行，
// 不依赖隐藏窗口的 egui 循环。

struct DirectClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl DirectClient {
    fn connect() -> Result<Self, String> {
        let stream = UnixStream::connect(control_socket_path())
            .map_err(|e| format!("连接后台服务失败: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let writer = stream.try_clone().map_err(|e| e.to_string())?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        };
        let hello = client.request(|id| ClientMessage::Hello {
            id,
            proto_version: crate::protocol::PROTO_VERSION,
            client_version: crate::update::CURRENT_VERSION.into(),
            role: "tray".into(),
        })?;
        match hello {
            ServerMessage::Hello { proto_version, .. }
                if proto_version == crate::protocol::PROTO_VERSION =>
            {
                Ok(client)
            }
            ServerMessage::Hello { proto_version, .. } => Err(format!(
                "后台服务协议版本 v{proto_version} 与界面不兼容，请重启界面"
            )),
            ServerMessage::Error { error, .. } => Err(error.message),
            _ => Err("后台服务握手响应异常".into()),
        }
    }

    fn request(
        &mut self,
        make: impl FnOnce(u64) -> ClientMessage,
    ) -> Result<ServerMessage, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = make(id);
        let mut line = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("发送请求失败: {e}"))?;
        let mut resp = String::new();
        let n = self
            .reader
            .read_line(&mut resp)
            .map_err(|e| format!("读取后台响应失败: {e}"))?;
        if n == 0 {
            return Err("后台服务已断开连接".into());
        }
        serde_json::from_str::<ServerMessage>(&resp).map_err(|e| format!("解析后台响应失败: {e}"))
    }

    fn state(&mut self) -> Result<StateResponse, String> {
        match self.request(|id| ClientMessage::GetState { id })? {
            ServerMessage::State { state, .. } => Ok(state),
            ServerMessage::Error { error, .. } => Err(error.message),
            _ => Err("后台状态响应异常".into()),
        }
    }

    fn action(&mut self, action: Action) -> Result<ActionOutcomeWire, String> {
        match self.request(|id| ClientMessage::Action { id, action })? {
            ServerMessage::ActionDone { outcome, .. } => Ok(outcome),
            ServerMessage::Error { error, .. } => Err(error.message),
            _ => Err("后台动作响应异常".into()),
        }
    }
}

pub fn stop_daemon_direct() -> Result<(), String> {
    DirectClient::connect()?
        .action(Action::StopDaemon)
        .map(|_| ())
}

pub fn tray_toggle_engine_direct() -> Result<(), String> {
    let mut client = DirectClient::connect()?;
    let st = client.state()?;
    let running = matches!(
        st.runtime_view.snapshot.phase,
        crate::engine::Phase::Running | crate::engine::Phase::Starting
    );
    let action = if running {
        Action::EngineStop
    } else {
        Action::EngineStart
    };
    client.action(action).map(|_| ())
}

pub fn tray_toggle_sysproxy_direct() -> Result<(), String> {
    let mut client = DirectClient::connect()?;
    let on = client.state()?.runtime_view.sysproxy_on;
    client.action(Action::SetSysproxy { on: !on }).map(|_| ())
}

pub fn tray_toggle_tun_direct() -> Result<(), String> {
    let mut client = DirectClient::connect()?;
    let on = client.state()?.config.tun.enabled;
    client.action(Action::SetTun { on: !on }).map(|_| ())
}

pub fn tray_test_all_direct() -> Result<(), String> {
    DirectClient::connect()?.action(Action::TestAll).map(|_| ())
}

pub fn tray_open_config_direct() -> Result<(), String> {
    let mut client = DirectClient::connect()?;
    let path = PathBuf::from(client.state()?.cfg_path);
    crate::platform::desktop::edit_text_file(&path).map_err(|e| format!("{e:#}"))
}
