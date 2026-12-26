#![cfg(any(unix, windows))]

//! ProxyOne 的 Chrome Native Messaging Host：`proxyone-nmh`。
//!
//! 浏览器端口（stdin/stdout，4 字节原生字节序长度前缀的 JSON 帧）与 daemon 的
//! 本地控制通道（Unix socket / Windows 命名管道）之间的桥。日志一律写 stderr；
//! stdout 只写协议帧。

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proxyone_ipc::{ConnectError, Incoming, RequestError, Session};
use proxyone_protocol::{Action, ClientMessage, ServerMessage, StateResponse};
use proxyone_types::config::{RouteRule, SplitRouting};
use proxyone_types::engine::LogEntry;
use proxyone_types::version::CURRENT_VERSION;
use serde_json::{Value, json};

/// Chrome Host 清单中的名称。
pub const HOST_NAME: &str = "com.zhuchentong.proxyone";
/// Chrome 应用商店公钥对应的扩展 ID（拿到公钥后替换）。
pub const EXTENSION_ID: &str = "hjdlajoblilabnkgmlfhddnnifnkknfa";
/// 浏览器 ↔ Host 自有消息的线协议版本（与 daemon 的 `PROTO_VERSION` 分开）。
pub const NM_WIRE_VERSION: u32 = 1;
/// 支持的能力；与 Host 认识的浏览器请求种类一一对应（`ping` 永远支持，不列入）。
pub const CAPABILITIES: &[&str] = &[
    "state",
    "logs",
    "action",
    "start_service",
    "custom_endpoint",
    "rules",
];
/// 自定义控制通道地址的最大长度（字节）。
pub const MAX_ENDPOINT_LEN: usize = 4096;
/// 调试构建用于覆盖扩展 ID 的环境变量（发布构建只认 `EXTENSION_ID`）。
pub const EXTENSION_ID_ENV: &str = "PROXYONE_NMH_EXTENSION_ID";
/// Chrome 清单描述。
pub const HOST_DESCRIPTION: &str = "ProxyOne 本地代理控制通道（Chrome 插件 ↔ proxyone 后台服务）";
/// 出站单帧上限：Chrome 文档规定 Host → 扩展不超过 1 MiB，硬约束是不写出超限帧。
pub const MAX_OUTBOUND_FRAME: usize = 1024 * 1024;
/// 入站帧上限：浏览器的请求都很小，拒绝异常大帧。
pub const MAX_INBOUND_FRAME: usize = 1024 * 1024;

/// 允许浏览器执行的动作名；其余（含未知动作）一律 `forbidden`。
pub const ALLOWED_ACTION_NAMES: &[&str] = &[
    "engine_start",
    "engine_stop",
    "test_all",
    "set_sysproxy",
    "set_tun",
    "clear_logs",
    "test_rule",
    "set_upstream_enabled",
];

/// 当前生效的扩展 ID。调试构建允许用 `PROXYONE_NMH_EXTENSION_ID` 覆盖（须为 32 位 a-p）。
pub fn effective_extension_id() -> String {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var(EXTENSION_ID_ENV)
        && v.len() == 32
        && v.chars().all(|c| ('a'..='p').contains(&c))
    {
        return v;
    }
    EXTENSION_ID.to_string()
}

/// 扩展的原生消息来源 origin：`chrome-extension://<ID>/`。
pub fn extension_origin(extension_id: &str) -> String {
    format!("chrome-extension://{extension_id}/")
}

/// 校验 Host 第一个命令行参数是否为当前扩展的 origin。
pub fn origin_allowed(arg: &str, extension_id: &str) -> bool {
    arg == extension_origin(extension_id)
}

/// 生成 Chrome Native Messaging Host 清单；`path` 必须是绝对路径。
pub fn manifest_json(path: &Path, extension_id: &str) -> Result<Value, String> {
    if !path.is_absolute() {
        return Err(format!("Host 路径必须是绝对路径: {}", path.display()));
    }
    let path_str = path
        .to_str()
        .ok_or_else(|| "Host 路径不是合法 UTF-8".to_string())?;
    Ok(json!({
        "name": HOST_NAME,
        "description": HOST_DESCRIPTION,
        "path": path_str,
        "type": "stdio",
        "allowed_origins": [extension_origin(extension_id)],
    }))
}

/// 读取一帧原生消息；正常 EOF 返回 `Ok(None)`。
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    if !read_exact_or_eof(reader, &mut header)? {
        return Ok(None);
    }
    let len = u32::from_ne_bytes(header) as usize;
    if len == 0 || len > MAX_INBOUND_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("入站帧长度无效: {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    if read_exact_or_eof(reader, &mut buf)? {
        Ok(Some(buf))
    } else {
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "入站帧在读取完成前结束",
        ))
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                return if filled == 0 {
                    Ok(false)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "读取帧时意外到达 EOF",
                    ))
                };
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// 把一帧载荷写到 writer（不含上限检查，调用方负责）。
pub fn write_frame<W: Write + ?Sized>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "帧过长"))?;
    writer.write_all(&len.to_ne_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

/// 出站帧写入失败的类型。
#[derive(Debug)]
pub enum FrameWriteError {
    /// 序列化后的帧超过 1 MiB；不会写出任何字节。
    TooLarge(usize),
    /// JSON 序列化失败。
    Encode(String),
    /// 写 stdout 失败（通常表示浏览器已关闭端口）。
    Io(io::Error),
}

/// 多线程共享的帧写入器：每条帧整体加锁，绝不交错。
pub struct SharedWriter {
    inner: Mutex<Box<dyn Write + Send>>,
}

impl SharedWriter {
    pub fn new(writer: impl Write + Send + 'static) -> Self {
        Self {
            inner: Mutex::new(Box::new(writer)),
        }
    }

    /// 序列化并写出一帧 `Value`；超过 [`MAX_OUTBOUND_FRAME`] 时返回错误且不写任何内容。
    pub fn send(&self, value: &Value) -> Result<(), FrameWriteError> {
        let bytes =
            serde_json::to_vec(value).map_err(|e| FrameWriteError::Encode(e.to_string()))?;
        if bytes.len() > MAX_OUTBOUND_FRAME {
            return Err(FrameWriteError::TooLarge(bytes.len()));
        }
        let mut writer = self.inner.lock().unwrap();
        write_frame(&mut **writer, &bytes).map_err(FrameWriteError::Io)
    }
}

/// 把 `logs_snapshot` 调整到不超过 1 MiB：从最旧的日志开始丢弃，保留最新的行。
pub fn make_logs_snapshot(epoch: u64, entries: &[LogEntry]) -> Value {
    let mut start = 0;
    loop {
        let value = json!({
            "kind": "logs_snapshot",
            "epoch": epoch,
            "entries": &entries[start..],
        });
        match serde_json::to_vec(&value) {
            Ok(bytes) if bytes.len() <= MAX_OUTBOUND_FRAME => return value,
            Ok(_) => {
                if start < entries.len() {
                    start += 1;
                } else {
                    return value;
                }
            }
            Err(_) => {
                return json!({"kind": "logs_snapshot", "epoch": epoch, "entries": []});
            }
        }
    }
}

struct HostState {
    session: Mutex<Option<Arc<Session>>>,
    endpoint: Mutex<Option<PathBuf>>,
    generation: AtomicU64,
    stop: AtomicBool,
    /// 当前 daemon 是否支持自动分流（握手 capabilities 包含 split_routing）。
    split_capable: AtomicBool,
}

impl HostState {
    fn new() -> Self {
        Self {
            session: Mutex::new(None),
            endpoint: Mutex::new(None),
            generation: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            split_capable: AtomicBool::new(false),
        }
    }

    fn endpoint_path(&self) -> PathBuf {
        let guard = self.endpoint.lock().unwrap();
        resolved_endpoint(guard.as_deref())
    }

    /// 更新自定义地址并递增连接代次；空 `None` 表示恢复默认地址。
    fn set_endpoint(&self, value: Option<PathBuf>) {
        *self.endpoint.lock().unwrap() = value;
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// 默认控制通道地址：Linux 为 `$XDG_RUNTIME_DIR/proxyone/control.sock`，
/// Windows 为 `\\.\pipe\proxyone-<用户SID>`。
pub fn default_endpoint() -> PathBuf {
    proxyone_ipc::control_socket_path()
}

/// 校验浏览器传来的 endpoint 覆盖值：空字符串表示恢复默认地址。
pub fn validate_endpoint_override(raw: &str) -> Result<Option<PathBuf>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.as_bytes().contains(&0) {
        return Err("控制通道地址不能包含 NUL 字符".into());
    }
    if raw.len() > MAX_ENDPOINT_LEN {
        return Err(format!("控制通道地址过长（最多 {MAX_ENDPOINT_LEN} 字节）"));
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err("控制通道地址必须是绝对路径".into());
    }
    Ok(Some(path))
}

fn resolved_endpoint(override_path: Option<&Path>) -> PathBuf {
    override_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_endpoint)
}

type CommandRunner = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

fn default_start_service() -> Result<String, String> {
    #[cfg(not(windows))]
    {
        let output = std::process::Command::new("systemctl")
            .args(["--user", "start", "proxyone.service"])
            .output()
            .map_err(|e| format!("启动后台服务失败: {e}"))?;
        if output.status.success() {
            Ok("已请求启动后台服务".into())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                format!("启动后台服务失败（退出码 {}）", output.status)
            } else {
                format!("启动后台服务失败: {stderr}")
            })
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 与本 Host 同目录安装的 proxyone.exe（安装脚本约定）。
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("proxyone.exe")))
            .ok_or_else(|| "无法定位 proxyone.exe".to_string())?;
        if !exe.is_file() {
            return Err(format!("未找到桌面端程序 {}，请重新安装", exe.display()));
        }
        std::process::Command::new(exe)
            .arg("--daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // CREATE_NO_WINDOW：不弹控制台窗口。
            .creation_flags(0x0800_0000)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("启动后台服务失败: {e}"))?;
        Ok("已请求启动后台服务".into())
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// 发送一条 Host → 浏览器消息。返回 `false` 表示 stdout 已不可写（应停止）。
fn send_message(writer: &SharedWriter, state: &HostState, value: &Value) -> bool {
    match writer.send(value) {
        Ok(()) => true,
        Err(FrameWriteError::TooLarge(n)) => {
            eprintln!("[WARN] proxyone-nmh: 丢弃超过 1 MiB 的出站消息（{n} 字节）");
            true
        }
        Err(FrameWriteError::Encode(e)) => {
            eprintln!("[WARN] proxyone-nmh: 序列化出站消息失败: {e}");
            true
        }
        Err(FrameWriteError::Io(e)) => {
            eprintln!("[WARN] proxyone-nmh: 写 stdout 失败: {e}");
            state.stop.store(true, Ordering::SeqCst);
            false
        }
    }
}

fn result_error(id: u64, code: &str, message: impl Into<String>) -> Value {
    json!({
        "kind": "result",
        "id": id,
        "ok": false,
        "error": { "code": code, "message": message.into() },
    })
}

fn send_result_ok(writer: &SharedWriter, state: &HostState, id: u64, result: Value) {
    send_message(
        writer,
        state,
        &json!({ "kind": "result", "id": id, "ok": true, "result": result }),
    );
}

fn send_result_error(
    writer: &SharedWriter,
    state: &HostState,
    id: u64,
    code: &str,
    message: impl Into<String>,
) {
    send_message(writer, state, &result_error(id, code, message));
}

fn connect_reason(err: &ConnectError) -> &'static str {
    match err {
        ConnectError::DaemonNotRunning => "daemon_not_running",
        ConnectError::VersionMismatch { .. } => "version_mismatch",
        ConnectError::Unauthorized(_) => "unauthorized",
        ConnectError::Io(_) => "io_error",
        ConnectError::Protocol(_) => "protocol_error",
    }
}

fn request_error_value(err: RequestError) -> Value {
    match err {
        RequestError::Timeout => json!({
            "code": "failed",
            "message": "等待后台服务响应超时",
        }),
        RequestError::DaemonClosed | RequestError::Io(_) => json!({
            "code": "daemon_not_running",
            "message": "后台服务未运行",
        }),
        RequestError::Unrecognized(_) => json!({
            "code": "failed",
            "message": "后台服务返回了无法识别的响应",
        }),
    }
}

enum RequestKind {
    GetState,
    GetLogs,
    Action(Action),
    GetRules,
    GetSplitStatus,
    SplitUpdate,
    SetSplitRouting {
        base_revision: u64,
        split_routing: SplitRouting,
    },
    RuleLookup {
        host: String,
        port: Option<u16>,
    },
    RuleAdd {
        base_revision: u64,
        position: Option<usize>,
        rule: RouteRule,
    },
    RuleUpdate {
        base_revision: u64,
        index: usize,
        rule: RouteRule,
    },
    RuleDelete {
        base_revision: u64,
        index: usize,
    },
    RuleMove {
        base_revision: u64,
        from: usize,
        to: usize,
    },
    RuleSetEnabled {
        base_revision: u64,
        index: usize,
        on: bool,
    },
}

fn execute_request(session: &Session, kind: RequestKind) -> Result<Value, Value> {
    let resp = session.request(move |rid| match kind {
        RequestKind::GetState => ClientMessage::GetState { id: rid },
        RequestKind::GetLogs => ClientMessage::GetLogs { id: rid },
        RequestKind::Action(action) => ClientMessage::Action { id: rid, action },
        RequestKind::GetRules => ClientMessage::GetRules { id: rid },
        RequestKind::GetSplitStatus => ClientMessage::GetSplitStatus { id: rid },
        RequestKind::SplitUpdate => ClientMessage::SplitUpdate { id: rid },
        RequestKind::SetSplitRouting {
            base_revision,
            split_routing,
        } => ClientMessage::SetSplitRouting {
            id: rid,
            base_revision,
            split_routing,
        },
        RequestKind::RuleLookup { host, port } => ClientMessage::RuleLookup {
            id: rid,
            host,
            port,
        },
        RequestKind::RuleAdd {
            base_revision,
            position,
            rule,
        } => ClientMessage::RuleAdd {
            id: rid,
            base_revision,
            position,
            rule,
        },
        RequestKind::RuleUpdate {
            base_revision,
            index,
            rule,
        } => ClientMessage::RuleUpdate {
            id: rid,
            base_revision,
            index,
            rule,
        },
        RequestKind::RuleDelete {
            base_revision,
            index,
        } => ClientMessage::RuleDelete {
            id: rid,
            base_revision,
            index,
        },
        RequestKind::RuleMove {
            base_revision,
            from,
            to,
        } => ClientMessage::RuleMove {
            id: rid,
            base_revision,
            from,
            to,
        },
        RequestKind::RuleSetEnabled {
            base_revision,
            index,
            on,
        } => ClientMessage::RuleSetEnabled {
            id: rid,
            base_revision,
            index,
            on,
        },
    });
    match resp {
        Ok(ServerMessage::State { state, .. }) => Ok(to_value(&state)),
        Ok(ServerMessage::Logs { epoch, entries, .. }) => {
            Ok(json!({ "epoch": epoch, "entries": to_value(&entries) }))
        }
        Ok(ServerMessage::ActionDone { outcome, .. }) => Ok(to_value(&outcome)),
        Ok(ServerMessage::Rules {
            rules, revision, ..
        }) => Ok(json!({ "rules": rules, "revision": revision })),
        Ok(ServerMessage::RuleChanged { rules, outcome, .. }) => {
            Ok(json!({ "rules": rules, "outcome": outcome }))
        }
        Ok(ServerMessage::RuleLookupResult { result, .. }) => Ok(to_value(&result)),
        Ok(ServerMessage::SplitStatus { status, .. }) => Ok(to_value(&status)),
        Ok(ServerMessage::ConfigSaved { outcome, .. }) => Ok(to_value(&outcome)),
        Ok(ServerMessage::Error { error, .. }) => Err(to_value(&error)),
        Ok(_) => Err(json!({
            "code": "failed",
            "message": "后台服务返回了意外的响应",
        })),
        Err(e) => Err(request_error_value(e)),
    }
}

enum ActionDecision {
    Allowed(Action),
    Forbidden,
    Invalid(String),
}

fn classify_action(payload: Option<&Value>) -> ActionDecision {
    let Some(payload) = payload else {
        return ActionDecision::Invalid("缺少动作载荷".into());
    };
    let Some(name) = payload.get("action").and_then(Value::as_str) else {
        return ActionDecision::Invalid("动作载荷缺少 action 字段".into());
    };
    if !ALLOWED_ACTION_NAMES.contains(&name) {
        return ActionDecision::Forbidden;
    }
    match serde_json::from_value::<Action>(payload.clone()) {
        Ok(action) => ActionDecision::Allowed(action),
        Err(e) => ActionDecision::Invalid(format!("动作参数无效: {e}")),
    }
}

fn require_string(obj: &serde_json::Map<String, Value>, field: &str) -> Result<String, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("缺少字符串字段 {field}"))
}

fn require_u64(obj: &serde_json::Map<String, Value>, field: &str) -> Result<u64, String> {
    obj.get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("缺少非负整数字段 {field}"))
}

fn require_usize(obj: &serde_json::Map<String, Value>, field: &str) -> Result<usize, String> {
    let value = require_u64(obj, field)?;
    usize::try_from(value).map_err(|_| format!("字段 {field} 超出范围"))
}

fn require_bool(obj: &serde_json::Map<String, Value>, field: &str) -> Result<bool, String> {
    obj.get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("缺少布尔字段 {field}"))
}

fn optional_usize(
    obj: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<usize>, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => require_usize(obj, field).map(Some),
    }
}

fn optional_port(obj: &serde_json::Map<String, Value>, field: &str) -> Result<Option<u16>, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let raw = n
                .as_u64()
                .ok_or_else(|| format!("字段 {field} 不是合法端口"))?;
            let port = u16::try_from(raw).map_err(|_| format!("字段 {field} 不是合法端口"))?;
            if port == 0 {
                return Err(format!("字段 {field} 必须是 1–65535"));
            }
            Ok(Some(port))
        }
        Some(_) => Err(format!("字段 {field} 不是合法端口")),
    }
}

fn require_rule(obj: &serde_json::Map<String, Value>) -> Result<RouteRule, String> {
    let raw = obj
        .get("rule")
        .ok_or_else(|| "缺少 rule 字段".to_string())?;
    serde_json::from_value::<RouteRule>(raw.clone()).map_err(|e| format!("规则参数无效: {e}"))
}

fn parse_rules_request(
    kind: &str,
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<RequestKind>, String> {
    let parsed = match kind {
        "get_rules" => RequestKind::GetRules,
        "rule_lookup" => RequestKind::RuleLookup {
            host: require_string(obj, "host")?,
            port: optional_port(obj, "port")?,
        },
        "rule_add" => RequestKind::RuleAdd {
            base_revision: require_u64(obj, "base_revision")?,
            position: optional_usize(obj, "position")?,
            rule: require_rule(obj)?,
        },
        "rule_update" => RequestKind::RuleUpdate {
            base_revision: require_u64(obj, "base_revision")?,
            index: require_usize(obj, "index")?,
            rule: require_rule(obj)?,
        },
        "rule_delete" => RequestKind::RuleDelete {
            base_revision: require_u64(obj, "base_revision")?,
            index: require_usize(obj, "index")?,
        },
        "rule_move" => RequestKind::RuleMove {
            base_revision: require_u64(obj, "base_revision")?,
            from: require_usize(obj, "from")?,
            to: require_usize(obj, "to")?,
        },
        "rule_set_enabled" => RequestKind::RuleSetEnabled {
            base_revision: require_u64(obj, "base_revision")?,
            index: require_usize(obj, "index")?,
            on: require_bool(obj, "on")?,
        },
        _ => return Ok(None),
    };
    Ok(Some(parsed))
}

fn parse_split_request(
    kind: &str,
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<RequestKind>, String> {
    let parsed = match kind {
        "get_split_status" => RequestKind::GetSplitStatus,
        "split_update" => RequestKind::SplitUpdate,
        "set_split_routing" => {
            let raw = obj
                .get("split_routing")
                .ok_or_else(|| "缺少 split_routing 字段".to_string())?;
            let split_routing = serde_json::from_value::<SplitRouting>(raw.clone())
                .map_err(|e| format!("自动分流配置无效: {e}"))?;
            RequestKind::SetSplitRouting {
                base_revision: require_u64(obj, "base_revision")?,
                split_routing,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(parsed))
}

fn spawn_session_request(
    writer: &Arc<SharedWriter>,
    state: &Arc<HostState>,
    id: u64,
    kind: RequestKind,
) {
    let session = match state.session.lock().unwrap().clone() {
        Some(session) => session,
        None => {
            send_result_error(writer, state, id, "daemon_not_running", "后台服务未运行");
            return;
        }
    };
    let writer = writer.clone();
    let state = state.clone();
    std::thread::spawn(move || {
        let value = match execute_request(&session, kind) {
            Ok(result) => json!({
                "kind": "result",
                "id": id,
                "ok": true,
                "result": result,
            }),
            Err(error) => json!({
                "kind": "result",
                "id": id,
                "ok": false,
                "error": error,
            }),
        };
        send_message(&writer, &state, &value);
    });
}

fn spawn_start_service(
    writer: &Arc<SharedWriter>,
    state: &Arc<HostState>,
    id: u64,
    runner: CommandRunner,
) {
    let writer = writer.clone();
    let state = state.clone();
    std::thread::spawn(move || match runner() {
        Ok(message) => send_result_ok(&writer, &state, id, json!({ "message": message })),
        Err(message) => send_result_error(&writer, &state, id, "failed", message),
    });
}

fn handle_browser_frame(
    payload: &[u8],
    writer: &Arc<SharedWriter>,
    state: &Arc<HostState>,
    start_service: &CommandRunner,
) {
    let value: Value = match serde_json::from_slice(payload) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[WARN] proxyone-nmh: 忽略无法解析的浏览器消息: {e}");
            return;
        }
    };
    let Some(obj) = value.as_object() else {
        eprintln!("[WARN] proxyone-nmh: 忽略非对象的浏览器消息");
        return;
    };
    let Some(id) = obj.get("id").and_then(Value::as_u64) else {
        eprintln!("[WARN] proxyone-nmh: 忽略缺少数字 id 的浏览器消息");
        return;
    };
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "ping" => {
            send_result_ok(writer, state, id, json!("pong"));
        }
        "get_state" => spawn_session_request(writer, state, id, RequestKind::GetState),
        "get_logs" => spawn_session_request(writer, state, id, RequestKind::GetLogs),
        "action" => match classify_action(obj.get("payload")) {
            ActionDecision::Allowed(action) => {
                spawn_session_request(writer, state, id, RequestKind::Action(action));
            }
            ActionDecision::Forbidden => {
                send_result_error(writer, state, id, "forbidden", "这项操作需要在桌面端进行");
            }
            ActionDecision::Invalid(message) => {
                send_result_error(writer, state, id, "failed", message);
            }
        },
        "start_service" => spawn_start_service(writer, state, id, start_service.clone()),
        "get_rules" | "rule_lookup" | "rule_add" | "rule_update" | "rule_delete" | "rule_move"
        | "rule_set_enabled" => match parse_rules_request(kind, obj) {
            Ok(Some(kind)) => spawn_session_request(writer, state, id, kind),
            Ok(None) => send_result_error(
                writer,
                state,
                id,
                "unknown_request",
                "当前支持组件不支持这项操作",
            ),
            Err(message) => send_result_error(writer, state, id, "failed", message),
        },
        "get_split_status" | "split_update" | "set_split_routing" => {
            if !state.split_capable.load(Ordering::SeqCst) {
                send_result_error(
                    writer,
                    state,
                    id,
                    "unknown_request",
                    "当前后台服务版本不支持自动分流",
                );
            } else {
                match parse_split_request(kind, obj) {
                    Ok(Some(kind)) => spawn_session_request(writer, state, id, kind),
                    Ok(None) => send_result_error(
                        writer,
                        state,
                        id,
                        "unknown_request",
                        "当前支持组件不支持这项操作",
                    ),
                    Err(message) => send_result_error(writer, state, id, "failed", message),
                }
            }
        }
        "set_endpoint" => match obj.get("endpoint").and_then(Value::as_str) {
            Some(raw) => match validate_endpoint_override(raw) {
                Ok(new_endpoint) => {
                    // 先把成功结果写给浏览器，再切换代次并关闭旧连接：保证新地址的
                    // status/state/logs 只会出现在 result 之后，旧连接的后续帧不会被误认为新地址数据。
                    let effective = resolved_endpoint(new_endpoint.as_deref())
                        .display()
                        .to_string();
                    send_result_ok(writer, state, id, json!({ "endpoint": effective }));
                    let old_session = state.session.lock().unwrap().take();
                    state.set_endpoint(new_endpoint);
                    if let Some(session) = old_session {
                        session.close();
                    }
                }
                Err(message) => {
                    send_result_error(writer, state, id, "failed", message);
                }
            },
            None => {
                send_result_error(writer, state, id, "failed", "缺少 endpoint 字符串字段");
            }
        },
        _ => {
            send_result_error(
                writer,
                state,
                id,
                "unknown_request",
                "当前支持组件不支持这项操作",
            );
        }
    }
}

fn hello_message(capabilities: &[&str]) -> Value {
    json!({
        "kind": "hello",
        "wire_version": NM_WIRE_VERSION,
        "host_version": CURRENT_VERSION,
        "capabilities": capabilities,
    })
}

fn send_hello_with_split(writer: &SharedWriter, state: &HostState, enabled: bool) -> bool {
    let value = if enabled {
        let mut caps: Vec<&str> = CAPABILITIES.to_vec();
        caps.push("split_routing");
        hello_message(&caps)
    } else {
        hello_message(CAPABILITIES)
    };
    send_message(writer, state, &value)
}

fn daemon_has_split(session: &Session) -> bool {
    session
        .daemon_capabilities()
        .iter()
        .any(|cap| cap == "split_routing")
}

fn send_status_connected(
    writer: &SharedWriter,
    state: &HostState,
    initial: &StateResponse,
) -> bool {
    let view = &initial.runtime_view;
    send_message(
        writer,
        state,
        &json!({
            "kind": "status",
            "state": "connected",
            "daemon_version": view.daemon_version,
            "daemon_instance": view.daemon_instance,
        }),
    )
}

fn send_status_disconnected(writer: &SharedWriter, state: &HostState, reason: &str) -> bool {
    send_message(
        writer,
        state,
        &json!({
            "kind": "status",
            "state": "disconnected",
            "reason": reason,
        }),
    )
}

fn send_state_message(writer: &SharedWriter, state: &HostState, value: &StateResponse) -> bool {
    send_message(
        writer,
        state,
        &json!({ "kind": "state", "state": to_value(value) }),
    )
}

fn send_logs_snapshot(
    writer: &SharedWriter,
    state: &HostState,
    epoch: u64,
    entries: &[LogEntry],
) -> bool {
    send_message(writer, state, &make_logs_snapshot(epoch, entries))
}

fn send_event_value(writer: &SharedWriter, state: &HostState, event: Value) -> bool {
    send_message(writer, state, &json!({ "kind": "event", "event": event }))
}

enum ConnectedExit {
    Disconnected(&'static str),
    EndpointChanged,
}

/// 已连接阶段：转发事件；遇到 `LogReset` 主动拉取日志快照。
fn run_connected(
    writer: &SharedWriter,
    state: &HostState,
    session: &Arc<Session>,
    generation: u64,
) -> ConnectedExit {
    loop {
        if state.stop.load(Ordering::SeqCst) {
            return ConnectedExit::Disconnected("daemon_not_running");
        }
        if state.generation.load(Ordering::SeqCst) != generation {
            return ConnectedExit::EndpointChanged;
        }
        match session.events().recv_timeout(Duration::from_millis(100)) {
            Ok(Incoming::Message(ServerMessage::LogReset { .. })) => {
                if state.generation.load(Ordering::SeqCst) != generation {
                    return ConnectedExit::EndpointChanged;
                }
                match session.request(|id| ClientMessage::GetLogs { id }) {
                    Ok(ServerMessage::Logs { epoch, entries, .. }) => {
                        if state.generation.load(Ordering::SeqCst) != generation {
                            return ConnectedExit::EndpointChanged;
                        }
                        if !send_logs_snapshot(writer, state, epoch, &entries) {
                            return ConnectedExit::Disconnected("daemon_not_running");
                        }
                    }
                    Ok(ServerMessage::Error { error, .. }) => {
                        eprintln!(
                            "[WARN] proxyone-nmh: LogReset 后取日志失败: {}",
                            error.message
                        );
                    }
                    Ok(_) => {
                        eprintln!("[WARN] proxyone-nmh: LogReset 后取到意外的响应");
                    }
                    Err(RequestError::DaemonClosed) | Err(RequestError::Io(_)) => {
                        if state.generation.load(Ordering::SeqCst) != generation {
                            return ConnectedExit::EndpointChanged;
                        }
                        return ConnectedExit::Disconnected("daemon_not_running");
                    }
                    Err(e) => {
                        eprintln!("[WARN] proxyone-nmh: LogReset 后取日志失败: {e}");
                    }
                }
            }
            Ok(Incoming::Message(msg)) => {
                if state.generation.load(Ordering::SeqCst) != generation {
                    return ConnectedExit::EndpointChanged;
                }
                match serde_json::to_value(&msg) {
                    Ok(event) => {
                        if state.generation.load(Ordering::SeqCst) != generation {
                            return ConnectedExit::EndpointChanged;
                        }
                        if !send_event_value(writer, state, event) {
                            return ConnectedExit::Disconnected("daemon_not_running");
                        }
                    }
                    Err(e) => eprintln!("[WARN] proxyone-nmh: 序列化事件失败: {e}"),
                }
            }
            Ok(Incoming::Unknown(event)) => {
                if state.generation.load(Ordering::SeqCst) != generation {
                    return ConnectedExit::EndpointChanged;
                }
                if !send_event_value(writer, state, event) {
                    return ConnectedExit::Disconnected("daemon_not_running");
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if state.generation.load(Ordering::SeqCst) != generation {
                    return ConnectedExit::EndpointChanged;
                }
                return ConnectedExit::Disconnected("daemon_not_running");
            }
        }
    }
}

/// 退避等待；返回 `true` 表示应退出，`false` 表示等待结束或 endpoint 已切换。
fn sleep_backoff(stop: &AtomicBool, state: &HostState, generation: u64, failures: u32) -> bool {
    let base_ms: u64 = 1000u64.saturating_mul(1u64 << failures.min(2));
    let base_ms = base_ms.min(5000);
    let jitter_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_millis()) % 250)
        .unwrap_or(0);
    let total = Duration::from_millis(base_ms + jitter_ms);
    let started = std::time::Instant::now();
    while started.elapsed() < total {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        if state.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        let remaining = total.saturating_sub(started.elapsed());
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    stop.load(Ordering::SeqCst)
}

fn clear_session(state: &HostState, session: &Arc<Session>) {
    let mut slot = state.session.lock().unwrap();
    if slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, session)) {
        *slot = None;
    }
}

fn connection_loop(writer: Arc<SharedWriter>, state: Arc<HostState>) {
    let mut failures: u32 = 0;
    loop {
        if state.stop.load(Ordering::SeqCst) {
            break;
        }
        let generation = state.generation.load(Ordering::SeqCst);
        let endpoint = state.endpoint_path();
        match Session::connect_at(&endpoint, "extension") {
            Ok(session) => {
                let session = Arc::new(session);
                if state.stop.load(Ordering::SeqCst)
                    || state.generation.load(Ordering::SeqCst) != generation
                {
                    session.close();
                    failures = 0;
                    continue;
                }
                failures = 0;
                // 先安装会话再发初始帧：浏览器收到 state 后可能立刻发规则查询等请求，
                // 若此时会话仍为空，Host 会误回 daemon_not_running。
                *state.session.lock().unwrap() = Some(session.clone());
                let split_capable = daemon_has_split(&session);
                let previous = state.split_capable.swap(split_capable, Ordering::SeqCst);
                if (split_capable != previous || split_capable)
                    && !send_hello_with_split(&writer, &state, split_capable)
                {
                    clear_session(&state, &session);
                    session.close();
                    break;
                }
                if !send_status_connected(&writer, &state, session.initial_state())
                    || !send_state_message(&writer, &state, session.initial_state())
                    || !send_logs_snapshot(
                        &writer,
                        &state,
                        session.initial_logs_epoch(),
                        session.initial_logs(),
                    )
                {
                    clear_session(&state, &session);
                    session.close();
                    break;
                }
                if state.stop.load(Ordering::SeqCst)
                    || state.generation.load(Ordering::SeqCst) != generation
                {
                    clear_session(&state, &session);
                    session.close();
                    continue;
                }
                let exit = run_connected(&writer, &state, &session, generation);
                clear_session(&state, &session);
                session.close();
                if state.stop.load(Ordering::SeqCst) {
                    break;
                }
                match exit {
                    ConnectedExit::EndpointChanged => {
                        failures = 0;
                        continue;
                    }
                    ConnectedExit::Disconnected(reason) => {
                        if state.generation.load(Ordering::SeqCst) != generation {
                            failures = 0;
                            continue;
                        }
                        if state.split_capable.swap(false, Ordering::SeqCst) {
                            let _ = send_hello_with_split(&writer, &state, false);
                        }
                        if !send_status_disconnected(&writer, &state, reason) {
                            break;
                        }
                        if sleep_backoff(&state.stop, &state, generation, failures) {
                            break;
                        }
                        if state.generation.load(Ordering::SeqCst) != generation {
                            failures = 0;
                        } else {
                            failures = failures.saturating_add(1);
                        }
                    }
                }
            }
            Err(err) => {
                if state.stop.load(Ordering::SeqCst) {
                    break;
                }
                if state.generation.load(Ordering::SeqCst) != generation {
                    failures = 0;
                    continue;
                }
                let reason = connect_reason(&err);
                if state.split_capable.swap(false, Ordering::SeqCst) {
                    let _ = send_hello_with_split(&writer, &state, false);
                }
                if !send_status_disconnected(&writer, &state, reason) {
                    break;
                }
                if sleep_backoff(&state.stop, &state, generation, failures) {
                    break;
                }
                if state.generation.load(Ordering::SeqCst) != generation {
                    failures = 0;
                } else {
                    failures = failures.saturating_add(1);
                }
            }
        }
    }
}

fn frame_from_args(args: &[String]) -> Result<Option<&str>, i32> {
    // 返回值：Some(origin) = 正常启动；None = 已处理 --print-manifest 或用法错误。
    if args.get(1).map(String::as_str) == Some("--print-manifest") {
        let Some(path) = args.get(2) else {
            eprintln!("用法: proxyone-nmh --print-manifest <绝对路径>");
            return Err(2);
        };
        if args.len() != 3 {
            eprintln!("用法: proxyone-nmh --print-manifest <绝对路径>");
            return Err(2);
        }
        let id = effective_extension_id();
        match manifest_json(Path::new(path), &id) {
            Ok(value) => match serde_json::to_string(&value) {
                Ok(text) => {
                    println!("{text}");
                    return Ok(None);
                }
                Err(e) => {
                    eprintln!("错误: 序列化清单失败: {e}");
                    return Err(2);
                }
            },
            Err(e) => {
                eprintln!("错误: {e}");
                return Err(2);
            }
        }
    }
    let Some(origin) = args.get(1).map(String::as_str) else {
        eprintln!("缺少扩展 origin 参数");
        return Err(2);
    };
    let id = effective_extension_id();
    if !origin_allowed(origin, &id) {
        eprintln!("拒绝来自未授权 origin 的调用");
        return Err(2);
    }
    Ok(Some(origin))
}

fn run_host<R: Read, W: Write + Send + 'static>(
    args: &[String],
    mut reader: R,
    writer: W,
    start_service: CommandRunner,
) -> i32 {
    match frame_from_args(args) {
        Ok(Some(_)) => {}
        Ok(None) => return 0,
        Err(code) => return code,
    }
    let writer = Arc::new(SharedWriter::new(writer));
    let state = Arc::new(HostState::new());
    if !send_message(&writer, &state, &hello_message(CAPABILITIES)) {
        return 0;
    }
    let conn_writer = writer.clone();
    let conn_state = state.clone();
    std::thread::Builder::new()
        .name("proxyone-nmh-conn".into())
        .spawn(move || connection_loop(conn_writer, conn_state))
        .expect("启动 daemon 连接线程失败");

    let exit_code = loop {
        if state.stop.load(Ordering::SeqCst) {
            break 0;
        }
        match read_frame(&mut reader) {
            Ok(Some(payload)) => {
                handle_browser_frame(&payload, &writer, &state, &start_service);
            }
            Ok(None) => break 0,
            Err(e) => {
                eprintln!("[WARN] proxyone-nmh: 读取浏览器消息失败: {e}");
                break 1;
            }
        }
    };
    state.stop.store(true, Ordering::SeqCst);
    if let Some(session) = state.session.lock().unwrap().take() {
        session.close();
    }
    exit_code
}

/// 二进制入口：处理 `--print-manifest` 或作为 Native Messaging Host 运行。
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    run_host(
        &args,
        std::io::stdin(),
        std::io::stdout(),
        Arc::new(default_start_service),
    )
}

#[cfg(test)]
mod tests;
