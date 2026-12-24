//! R4 基准示例：本地 echo 目标 + mock HTTP CONNECT 上游 + 引擎混合入口。
//!
//! 支持单进程 `all`（默认）与多进程角色拆分的基准：
//! - `--role all`：进程内启动 echo/上游/引擎/客户端，便于快速跑矩阵；
//! - `--role echo|upstream|engine|client`：由编排脚本（`scripts/bench/*.py`）
//!   分别拉起独立进程，隔离 harness 与引擎的 CPU/RSS/调度干扰。
//!
//! 用法：
//!   cargo run --release -p proxyone-core --example engine_bench -- \
//!     --streams 1 --bytes 16777216 --warmup 2 --iterations 10
//!
//! `--scenario` 可选：
//! - `connect_echo`（默认）：HTTP CONNECT 隧道大块回显
//! - `socks5_echo`：SOCKS5 CONNECT 隧道大块回显
//! - `connect_churn` / `socks5_churn`：新建短连接回显，测新建连接速率
//! - `http_echo`：明文 HTTP 代理请求（改写后经上游转发并回显）
//! - `connect_fail`：上游拒绝连接，客户端应收到 502/503（测失败路径与健康检查）
//! - `connect_timeout`：上游接受连接但不响应，客户端在拨号超时后收到 502
//! - `connect_failover`：主上游拒连、备用上游健康，测优先级链故障切换
//! - `limit_reject` / `socks5_limit_reject`：占满连接上限后验证 503 / 0xFF 拒绝与恢复
//! - `handshake_timeout`：客户端只连不发，验证首字节嗅探超时关闭并释放许可
//!
//! 输出每轮一行 JSON（warmup 与正式轮次用 `phase` 区分），最后输出一行
//! `event=summary` 的汇总统计（mean/median/p95/p99/p999/stddev、CPU、RSS 及
//! 所有单连接 connect_ms 的分位数）。`--json-out PATH` 会把所有 JSON 行单独
//! 写入文件，避免与引擎日志混在一起。

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use proxyone_core::config::{Config, UpstreamConfig, UpstreamKind};
use proxyone_core::engine::{EngineHandle, Phase};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    ConnectEcho,
    Socks5Echo,
    ConnectChurn,
    Socks5Churn,
    HttpEcho,
    ConnectFail,
    ConnectTimeout,
    ConnectFailover,
    LimitReject,
    Socks5LimitReject,
    HandshakeTimeout,
}

impl Scenario {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "connect_echo" => Ok(Self::ConnectEcho),
            "socks5_echo" => Ok(Self::Socks5Echo),
            "connect_churn" => Ok(Self::ConnectChurn),
            "socks5_churn" => Ok(Self::Socks5Churn),
            "http_echo" => Ok(Self::HttpEcho),
            "connect_fail" => Ok(Self::ConnectFail),
            "connect_timeout" => Ok(Self::ConnectTimeout),
            "connect_failover" => Ok(Self::ConnectFailover),
            "limit_reject" => Ok(Self::LimitReject),
            "socks5_limit_reject" => Ok(Self::Socks5LimitReject),
            "handshake_timeout" => Ok(Self::HandshakeTimeout),
            other => Err(format!("未知 --scenario: {other}")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ConnectEcho => "connect_echo",
            Self::Socks5Echo => "socks5_echo",
            Self::ConnectChurn => "connect_churn",
            Self::Socks5Churn => "socks5_churn",
            Self::HttpEcho => "http_echo",
            Self::ConnectFail => "connect_fail",
            Self::ConnectTimeout => "connect_timeout",
            Self::ConnectFailover => "connect_failover",
            Self::LimitReject => "limit_reject",
            Self::Socks5LimitReject => "socks5_limit_reject",
            Self::HandshakeTimeout => "handshake_timeout",
        }
    }

    fn is_data_scenario(self) -> bool {
        !matches!(
            self,
            Self::ConnectFail
                | Self::ConnectTimeout
                | Self::LimitReject
                | Self::Socks5LimitReject
                | Self::HandshakeTimeout
        )
    }

    fn is_limit_scenario(self) -> bool {
        matches!(self, Self::LimitReject | Self::Socks5LimitReject)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    All,
    Engine,
    Echo,
    Upstream,
    Client,
}

impl Role {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "all" => Ok(Self::All),
            "engine" => Ok(Self::Engine),
            "echo" => Ok(Self::Echo),
            "upstream" => Ok(Self::Upstream),
            "client" => Ok(Self::Client),
            other => Err(format!("未知 --role: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpstreamMode {
    Normal,
    Hang,
    Flaky,
}

impl UpstreamMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "normal" => Ok(Self::Normal),
            "hang" => Ok(Self::Hang),
            "flaky" => Ok(Self::Flaky),
            other => Err(format!("未知 --upstream-mode: {other}")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Hang => "hang",
            Self::Flaky => "flaky",
        }
    }
}

#[derive(Debug, Clone)]
struct Args {
    scenario: Scenario,
    role: Role,
    streams: usize,
    bytes: usize,
    warmup: usize,
    iterations: usize,
    duration_secs: u64,
    forward_log: bool,
    pin_cpu: Option<String>,
    json_out: Option<PathBuf>,
    engine: Option<String>,
    target: Option<String>,
    bind: Option<String>,
    listen: Option<String>,
    upstreams: Vec<String>,
    upstream_mode: UpstreamMode,
    flap_healthy_ms: u64,
    flap_unhealthy_ms: u64,
    max_connections: Option<usize>,
    handshake_timeout_secs: Option<u64>,
    health_interval_secs: Option<u64>,
    health_timeout_secs: Option<u64>,
    health_fail_threshold: Option<u32>,
    health_success_threshold: Option<u32>,
    health_test_url: Option<String>,
    stats_out: Option<PathBuf>,
    stats_interval_ms: u64,
    task_timeout_secs: u64,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        scenario: Scenario::ConnectEcho,
        role: Role::All,
        streams: 1,
        bytes: 16 * 1024 * 1024,
        warmup: 2,
        iterations: 10,
        duration_secs: 0,
        forward_log: false,
        pin_cpu: None,
        json_out: None,
        engine: None,
        target: None,
        bind: None,
        listen: None,
        upstreams: Vec::new(),
        upstream_mode: UpstreamMode::Normal,
        flap_healthy_ms: 2000,
        flap_unhealthy_ms: 2000,
        max_connections: None,
        handshake_timeout_secs: None,
        health_interval_secs: None,
        health_timeout_secs: None,
        health_fail_threshold: None,
        health_success_threshold: None,
        health_test_url: None,
        stats_out: None,
        stats_interval_ms: 250,
        task_timeout_secs: 30,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let next = |it: &mut std::iter::Skip<std::env::Args>, flag: &str| {
            it.next().ok_or_else(|| format!("{flag} 缺少值"))
        };
        match arg.as_str() {
            "--scenario" => {
                let value = next(&mut it, "--scenario")?;
                args.scenario = Scenario::parse(&value)?;
            }
            "--role" => {
                let value = next(&mut it, "--role")?;
                args.role = Role::parse(&value)?;
            }
            "--streams" => {
                args.streams = next(&mut it, "--streams")?
                    .parse()
                    .map_err(|_| "--streams 非法")?;
            }
            "--bytes" => {
                args.bytes = next(&mut it, "--bytes")?
                    .parse()
                    .map_err(|_| "--bytes 非法")?;
            }
            "--warmup" => {
                args.warmup = next(&mut it, "--warmup")?
                    .parse()
                    .map_err(|_| "--warmup 非法")?;
            }
            "--iterations" => {
                args.iterations = next(&mut it, "--iterations")?
                    .parse()
                    .map_err(|_| "--iterations 非法")?;
            }
            "--duration-secs" => {
                args.duration_secs = next(&mut it, "--duration-secs")?
                    .parse()
                    .map_err(|_| "--duration-secs 非法")?;
            }
            "--forward-log" => args.forward_log = true,
            "--pin-cpu" => {
                args.pin_cpu = Some(next(&mut it, "--pin-cpu")?);
            }
            "--json-out" => {
                args.json_out = Some(PathBuf::from(next(&mut it, "--json-out")?));
            }
            "--engine" => {
                args.engine = Some(next(&mut it, "--engine")?);
            }
            "--target" => {
                args.target = Some(next(&mut it, "--target")?);
            }
            "--bind" => {
                args.bind = Some(next(&mut it, "--bind")?);
            }
            "--listen" => {
                args.listen = Some(next(&mut it, "--listen")?);
            }
            "--upstream" => {
                args.upstreams.push(next(&mut it, "--upstream")?);
            }
            "--upstream-mode" => {
                let value = next(&mut it, "--upstream-mode")?;
                args.upstream_mode = UpstreamMode::parse(&value)?;
            }
            "--flap-healthy-ms" => {
                args.flap_healthy_ms = next(&mut it, "--flap-healthy-ms")?
                    .parse()
                    .map_err(|_| "--flap-healthy-ms 非法")?;
            }
            "--flap-unhealthy-ms" => {
                args.flap_unhealthy_ms = next(&mut it, "--flap-unhealthy-ms")?
                    .parse()
                    .map_err(|_| "--flap-unhealthy-ms 非法")?;
            }
            "--max-connections" => {
                args.max_connections = Some(
                    next(&mut it, "--max-connections")?
                        .parse()
                        .map_err(|_| "--max-connections 非法")?,
                );
            }
            "--handshake-timeout-secs" => {
                args.handshake_timeout_secs = Some(
                    next(&mut it, "--handshake-timeout-secs")?
                        .parse()
                        .map_err(|_| "--handshake-timeout-secs 非法")?,
                );
            }
            "--health-interval-secs" => {
                args.health_interval_secs = Some(
                    next(&mut it, "--health-interval-secs")?
                        .parse()
                        .map_err(|_| "--health-interval-secs 非法")?,
                );
            }
            "--health-timeout-secs" => {
                args.health_timeout_secs = Some(
                    next(&mut it, "--health-timeout-secs")?
                        .parse()
                        .map_err(|_| "--health-timeout-secs 非法")?,
                );
            }
            "--health-fail-threshold" => {
                args.health_fail_threshold = Some(
                    next(&mut it, "--health-fail-threshold")?
                        .parse()
                        .map_err(|_| "--health-fail-threshold 非法")?,
                );
            }
            "--health-success-threshold" => {
                args.health_success_threshold = Some(
                    next(&mut it, "--health-success-threshold")?
                        .parse()
                        .map_err(|_| "--health-success-threshold 非法")?,
                );
            }
            "--health-test-url" => {
                args.health_test_url = Some(next(&mut it, "--health-test-url")?);
            }
            "--stats-out" => {
                args.stats_out = Some(PathBuf::from(next(&mut it, "--stats-out")?));
            }
            "--stats-interval-ms" => {
                args.stats_interval_ms = next(&mut it, "--stats-interval-ms")?
                    .parse()
                    .map_err(|_| "--stats-interval-ms 非法")?;
            }
            "--task-timeout-secs" => {
                args.task_timeout_secs = next(&mut it, "--task-timeout-secs")?
                    .parse()
                    .map_err(|_| "--task-timeout-secs 非法")?;
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    if args.streams == 0 || args.bytes == 0 || args.iterations == 0 {
        return Err("streams/bytes/iterations 必须大于 0".into());
    }
    if args.task_timeout_secs == 0 || args.stats_interval_ms < 10 {
        return Err("task-timeout-secs 必须大于 0，stats-interval-ms 不能小于 10".into());
    }
    if args.role == Role::Client && args.engine.is_none() {
        return Err("--role client 需要 --engine <addr>".into());
    }
    if args.role == Role::Client
        && args.scenario != Scenario::HandshakeTimeout
        && args.target.is_none()
    {
        return Err("--role client 需要 --target <addr>".into());
    }
    Ok(args)
}

fn parse_socket_addr(value: &str, label: &str) -> Result<SocketAddr, String> {
    value
        .parse()
        .map_err(|_| format!("{label} 地址非法: {value}"))
}

/// 解析 `--pin-cpu` 规格，如 `"2"`、`"0,2"` 或 `"0-3"`。
#[cfg(target_os = "linux")]
fn parse_cpu_set(spec: &str) -> Result<[u64; 16], String> {
    let mut set = [0u64; 16];
    if spec.trim().is_empty() {
        return Err("--pin-cpu 不能为空".into());
    }
    for part in spec.split(',') {
        let part = part.trim();
        let (start, end) = match part.split_once('-') {
            Some((a, b)) => (
                a.trim().parse::<usize>().map_err(|_| "--pin-cpu 非法")?,
                b.trim().parse::<usize>().map_err(|_| "--pin-cpu 非法")?,
            ),
            None => {
                let cpu = part.parse::<usize>().map_err(|_| "--pin-cpu 非法")?;
                (cpu, cpu)
            }
        };
        if start > end || end >= 1024 {
            return Err(format!("--pin-cpu 范围非法: {part}"));
        }
        for cpu in start..=end {
            set[cpu / 64] |= 1u64 << (cpu % 64);
        }
    }
    Ok(set)
}

/// 把当前线程（以及之后创建的 runtime 线程，因继承亲和性）绑定到指定 CPU 集合。
#[cfg(target_os = "linux")]
fn pin_to_cpu(spec: &str) -> Result<(), String> {
    let set = parse_cpu_set(spec)?;
    let rc = unsafe {
        libc::sched_setaffinity(
            0,
            std::mem::size_of_val(&set),
            set.as_ptr().cast::<libc::cpu_set_t>(),
        )
    };
    if rc != 0 {
        return Err(format!(
            "sched_setaffinity 失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn pin_to_cpu(_spec: &str) -> Result<(), String> {
    Err("--pin-cpu 仅支持 Linux".into())
}

async fn echo_server(bind: &str) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(bind).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            stream.set_nodelay(true).ok();
            tokio::spawn(async move {
                let (mut rd, mut wr) = stream.into_split();
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if wr.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    Ok(addr)
}

#[derive(Debug, Clone, Copy)]
struct UpstreamOptions {
    mode: UpstreamMode,
    healthy_ms: u64,
    unhealthy_ms: u64,
}

fn is_health_target(target: &str) -> bool {
    let host = match target.rsplit_once(':') {
        Some((h, _)) => h,
        None => target,
    };
    host.trim_matches(['[', ']'])
        .eq_ignore_ascii_case("health.bench")
}

fn flaky_healthy(started: Instant, opts: UpstreamOptions) -> bool {
    if opts.mode != UpstreamMode::Flaky {
        return true;
    }
    if opts.unhealthy_ms == 0 {
        return true;
    }
    let cycle = opts.healthy_ms.saturating_add(opts.unhealthy_ms);
    if cycle == 0 {
        return true;
    }
    let elapsed = started.elapsed().as_millis() as u64;
    elapsed % cycle < opts.healthy_ms
}

async fn read_http_request_line(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut head = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => n,
        };
        head.extend_from_slice(&buf[..n]);
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if head.len() > 64 * 1024 {
            return None;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let first = text.lines().next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    Some((method, target))
}

async fn upstream_server(bind: &str, opts: UpstreamOptions) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(bind).await?;
    let addr = listener.local_addr()?;
    let started = Instant::now();
    tokio::spawn(async move {
        loop {
            let Ok((mut inbound, _)) = listener.accept().await else {
                break;
            };
            inbound.set_nodelay(true).ok();
            tokio::spawn(async move {
                let Some((method, target)) = read_http_request_line(&mut inbound).await else {
                    return;
                };
                // 接受连接但不响应：用于验证上游握手/拨号超时。
                if opts.mode == UpstreamMode::Hang {
                    std::future::pending::<()>().await;
                    return;
                }
                if method.eq_ignore_ascii_case("CONNECT") && is_health_target(&target) {
                    if inbound
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut buf = [0u8; 1024];
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), inbound.read(&mut buf)).await;
                    let healthy = flaky_healthy(started, opts);
                    let resp: &[u8] = if healthy {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    } else {
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = inbound.write_all(resp).await;
                    return;
                }
                if !method.eq_ignore_ascii_case("CONNECT") {
                    return;
                }
                let Ok(mut out) = TcpStream::connect(&target).await else {
                    return;
                };
                out.set_nodelay(true).ok();
                if inbound
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
            });
        }
    });
    Ok(addr)
}

async fn wait_ready(engine: &EngineHandle) -> Result<SocketAddr, String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snap = engine.snapshot();
        if snap.phase == Phase::Running {
            if let Ok(addr) = snap.listen.parse::<SocketAddr>() {
                return Ok(addr);
            }
        }
        if snap.phase == Phase::BindFailed {
            return Err(format!("引擎监听失败: {}", snap.error.unwrap_or_default()));
        }
        if Instant::now() >= deadline {
            return Err("等待引擎启动超时".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn http_connect_handshake(stream: &mut TcpStream, target: SocketAddr) -> Result<(), String> {
    let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送 CONNECT 失败: {e}"))?;
    let mut head = Vec::with_capacity(256);
    let mut one = [0u8; 1];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream
            .read(&mut one)
            .await
            .map_err(|e| format!("读取 CONNECT 响应失败: {e}"))?;
        if n == 0 {
            return Err("CONNECT 响应提前关闭".into());
        }
        head.push(one[0]);
        if head.len() > 64 * 1024 {
            return Err("CONNECT 响应头过大".into());
        }
    }
    if !head.starts_with(b"HTTP/1.1 200") {
        return Err(format!(
            "CONNECT 失败: {}",
            String::from_utf8_lossy(&head).trim()
        ));
    }
    Ok(())
}

async fn socks5_handshake(stream: &mut TcpStream, target: SocketAddr) -> Result<(), String> {
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(|e| format!("发送 SOCKS5 greeting 失败: {e}"))?;
    let mut hello = [0u8; 2];
    stream
        .read_exact(&mut hello)
        .await
        .map_err(|e| format!("读取 SOCKS5 greeting 应答失败: {e}"))?;
    if hello != [0x05, 0x00] {
        return Err(format!("SOCKS5 greeting 失败: {:02x?}", hello));
    }

    let mut req = vec![0x05, 0x01, 0x00];
    match target {
        SocketAddr::V4(addr) => {
            req.push(0x01);
            req.extend_from_slice(&addr.ip().octets());
        }
        SocketAddr::V6(addr) => {
            req.push(0x04);
            req.extend_from_slice(&addr.ip().octets());
        }
    }
    req.extend_from_slice(&target.port().to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("发送 SOCKS5 CONNECT 失败: {e}"))?;

    let mut reply = [0u8; 4];
    stream
        .read_exact(&mut reply)
        .await
        .map_err(|e| format!("读取 SOCKS5 CONNECT 应答失败: {e}"))?;
    if reply[0] != 0x05 || reply[1] != 0x00 {
        return Err(format!("SOCKS5 CONNECT 失败: {:02x?}", reply));
    }
    let addr_len = match reply[3] {
        0x01 => 4usize,
        0x04 => 16usize,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("读取 SOCKS5 域名长度失败: {e}"))?;
            len[0] as usize
        }
        other => return Err(format!("SOCKS5 应答地址类型非法: {other:#04x}")),
    };
    let mut skip = vec![0u8; addr_len + 2];
    stream
        .read_exact(&mut skip)
        .await
        .map_err(|e| format!("读取 SOCKS5 应答地址失败: {e}"))?;
    Ok(())
}

async fn open_tunnel(
    engine: SocketAddr,
    target: SocketAddr,
    socks5: bool,
) -> Result<(TcpStream, f64), String> {
    let started = Instant::now();
    let mut stream = TcpStream::connect(engine)
        .await
        .map_err(|e| format!("连接引擎失败: {e}"))?;
    stream.set_nodelay(true).ok();
    if socks5 {
        socks5_handshake(&mut stream, target).await?;
    } else {
        http_connect_handshake(&mut stream, target).await?;
    }
    let connect_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok((stream, connect_ms))
}

async fn run_bulk_stream(
    engine: SocketAddr,
    target: SocketAddr,
    socks5: bool,
    bytes: usize,
) -> Result<(f64, f64), String> {
    let started = Instant::now();
    let (stream, connect_ms) = open_tunnel(engine, target, socks5).await?;
    let payload = vec![0x5Au8; 16 * 1024];
    let (mut rd, mut wr) = stream.into_split();
    let writer = tokio::spawn(async move {
        let mut left = bytes;
        while left > 0 {
            let n = left.min(payload.len());
            wr.write_all(&payload[..n]).await?;
            left -= n;
        }
        wr.shutdown().await?;
        Ok::<(), std::io::Error>(())
    });
    let mut got = 0usize;
    let mut buf = vec![0u8; 32 * 1024];
    while got < bytes {
        let n = rd
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取回显失败: {e}"))?;
        if n == 0 {
            return Err(format!("回显提前关闭（已收 {got}/{bytes} 字节）"));
        }
        got += n;
    }
    writer
        .await
        .map_err(|e| format!("发送任务失败: {e}"))?
        .map_err(|e| format!("发送失败: {e}"))?;
    Ok((connect_ms, started.elapsed().as_secs_f64()))
}

/// 新建连接吞吐场景：每次任务建立一条新隧道，发送小载荷并收回后关闭。
async fn run_churn_task(
    engine: SocketAddr,
    target: SocketAddr,
    socks5: bool,
    bytes: usize,
) -> Result<(f64, f64), String> {
    let started = Instant::now();
    let (mut stream, connect_ms) = open_tunnel(engine, target, socks5).await?;
    let payload = vec![0x5Au8; bytes.min(64 * 1024)];
    let mut left = bytes;
    while left > 0 {
        let n = left.min(payload.len());
        stream
            .write_all(&payload[..n])
            .await
            .map_err(|e| format!("发送载荷失败: {e}"))?;
        left -= n;
    }
    stream
        .shutdown()
        .await
        .map_err(|e| format!("关闭写半部失败: {e}"))?;
    let mut got = 0usize;
    let mut buf = vec![0u8; 4096];
    while got < bytes {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取回显失败: {e}"))?;
        if n == 0 {
            return Err(format!("回显提前关闭（已收 {got}/{bytes} 字节）"));
        }
        got += n;
    }
    Ok((connect_ms, started.elapsed().as_secs_f64()))
}

/// 明文 HTTP 代理场景：单连接发送一个改写后经上游转发的 GET 请求，读到回显结束。
async fn run_http_echo_task(
    engine: SocketAddr,
    target: SocketAddr,
    bytes: usize,
) -> Result<(f64, f64), String> {
    let started = Instant::now();
    let mut stream = TcpStream::connect(engine)
        .await
        .map_err(|e| format!("连接引擎失败: {e}"))?;
    stream.set_nodelay(true).ok();
    let req = format!(
        "GET http://{target}/bench HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n"
    );
    let mut payload = req.into_bytes();
    payload.resize(payload.len() + bytes, 0x5A);
    stream
        .write_all(&payload)
        .await
        .map_err(|e| format!("发送 HTTP 请求失败: {e}"))?;
    stream
        .shutdown()
        .await
        .map_err(|e| format!("关闭写半部失败: {e}"))?;

    let mut got = 0usize;
    let mut first_ms = None;
    let mut preview = Vec::with_capacity(1024);
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取 HTTP 回显失败: {e}"))?;
        if n == 0 {
            break;
        }
        if first_ms.is_none() {
            first_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
        }
        if preview.len() < 1024 {
            let take = n.min(1024 - preview.len());
            preview.extend_from_slice(&buf[..take]);
        }
        got += n;
    }
    if got < bytes {
        return Err(format!(
            "HTTP 回显过短（已收 {got}，至少应有 {bytes} 字节载荷）"
        ));
    }
    let text = String::from_utf8_lossy(&preview);
    if !text.contains("GET /bench HTTP/1.1") {
        return Err(format!("HTTP 请求未被正确改写/回显: {}", text.trim()));
    }
    let connect_ms = first_ms.unwrap_or_else(|| started.elapsed().as_secs_f64() * 1000.0);
    Ok((connect_ms, started.elapsed().as_secs_f64()))
}

async fn read_response_head(stream: &mut TcpStream) -> Result<String, String> {
    let mut head = Vec::with_capacity(256);
    let mut buf = [0u8; 1024];
    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if head.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

/// 失败路径场景：上游拒绝/超时时，客户端应稳定收到 502/503 而非挂起。
async fn run_connect_fail_task(
    engine: SocketAddr,
    target: SocketAddr,
) -> Result<(f64, f64), String> {
    let started = Instant::now();
    let mut stream = TcpStream::connect(engine)
        .await
        .map_err(|e| format!("连接引擎失败: {e}"))?;
    stream.set_nodelay(true).ok();
    let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送 CONNECT 失败: {e}"))?;
    let text = read_response_head(&mut stream).await?;
    let first = text.lines().next().unwrap_or("");
    if !(first.contains(" 502 ") || first.contains(" 503 ")) {
        return Err(format!("预期 502/503，实际响应: {}", first.trim()));
    }
    let connect_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok((connect_ms, started.elapsed().as_secs_f64()))
}

/// 连接上限拒绝场景：满连接时 HTTP 应快速收到 503，SOCKS5 应快速收到 0xFF。
async fn run_limit_reject_task(
    engine: SocketAddr,
    target: SocketAddr,
    socks5: bool,
) -> Result<(f64, f64), String> {
    let started = Instant::now();
    let mut stream = TcpStream::connect(engine)
        .await
        .map_err(|e| format!("连接引擎失败: {e}"))?;
    stream.set_nodelay(true).ok();
    if socks5 {
        stream
            .write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|e| format!("发送 SOCKS5 greeting 失败: {e}"))?;
        let mut resp = [0u8; 2];
        stream
            .read_exact(&mut resp)
            .await
            .map_err(|e| format!("读取 SOCKS5 拒绝应答失败: {e}"))?;
        if resp != [0x05, 0xFF] {
            return Err(format!(
                "预期 SOCKS5 超限拒绝 0x05 0xFF，实际 {:02x?}",
                resp
            ));
        }
    } else {
        let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("发送 CONNECT 失败: {e}"))?;
        let text = read_response_head(&mut stream).await?;
        let first = text.lines().next().unwrap_or("");
        if !first.contains(" 503 ") {
            return Err(format!("预期 503，实际响应: {}", first.trim()));
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    Ok((elapsed * 1000.0, elapsed))
}

/// 首字节嗅探超时场景：只建立 TCP 连接不发送数据，等待引擎按 handshake_timeout 关闭。
async fn run_handshake_timeout_task(engine: SocketAddr) -> Result<(f64, f64), String> {
    let mut stream = TcpStream::connect(engine)
        .await
        .map_err(|e| format!("连接引擎失败: {e}"))?;
    let started = Instant::now();
    let mut buf = [0u8; 1];
    let n = stream
        .read(&mut buf)
        .await
        .map_err(|e| format!("等待握手超时关闭失败: {e}"))?;
    if n != 0 {
        return Err(format!("预期服务端超时关闭，实际收到 {n} 字节"));
    }
    let elapsed = started.elapsed().as_secs_f64();
    Ok((elapsed * 1000.0, elapsed))
}

async fn run_task(
    scenario: Scenario,
    engine: SocketAddr,
    target: SocketAddr,
    bytes: usize,
) -> Result<(f64, f64), String> {
    match scenario {
        Scenario::ConnectEcho => run_bulk_stream(engine, target, false, bytes).await,
        Scenario::Socks5Echo => run_bulk_stream(engine, target, true, bytes).await,
        Scenario::ConnectChurn => run_churn_task(engine, target, false, bytes).await,
        Scenario::Socks5Churn => run_churn_task(engine, target, true, bytes).await,
        Scenario::HttpEcho => run_http_echo_task(engine, target, bytes).await,
        Scenario::ConnectFail | Scenario::ConnectTimeout => {
            run_connect_fail_task(engine, target).await
        }
        Scenario::ConnectFailover => run_churn_task(engine, target, false, bytes).await,
        Scenario::LimitReject => run_limit_reject_task(engine, target, false).await,
        Scenario::Socks5LimitReject => run_limit_reject_task(engine, target, true).await,
        Scenario::HandshakeTimeout => run_handshake_timeout_task(engine).await,
    }
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

fn fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|rd| rd.count())
        .unwrap_or(0)
}

fn thread_count() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Threads:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// 当前进程累计 CPU 时间（毫秒）。仅 Linux 可用，其他平台返回 0。
#[cfg(target_os = "linux")]
fn process_cpu_ms() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    if rc != 0 {
        return 0.0;
    }
    ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1_000_000.0
}

#[cfg(not(target_os = "linux"))]
fn process_cpu_ms() -> f64 {
    0.0
}

fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn stats_json(values: &[f64]) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len() as f64;
    let mean = sorted.iter().sum::<f64>() / n;
    let variance = sorted.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    json!({
        "mean": round_to(mean, 3),
        "median": round_to(percentile(&sorted, 50.0), 3),
        "p95": round_to(percentile(&sorted, 95.0), 3),
        "p99": round_to(percentile(&sorted, 99.0), 3),
        "p999": round_to(percentile(&sorted, 99.9), 3),
        "max": round_to(*sorted.last().unwrap_or(&0.0), 3),
        "stddev": round_to(variance.sqrt(), 3),
    })
}

struct Output {
    file: Option<std::io::BufWriter<std::fs::File>>,
}

impl Output {
    fn open(path: Option<&PathBuf>) -> Result<Self, String> {
        let file = match path {
            Some(path) => {
                let file = std::fs::File::create(path)
                    .map_err(|e| format!("创建 JSON 输出失败 {}: {e}", path.display()))?;
                Some(std::io::BufWriter::new(file))
            }
            None => None,
        };
        Ok(Self { file })
    }

    fn emit(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
        println!("{line}");
        if let Some(file) = self.file.as_mut() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }
}

struct IterRecord {
    failures: usize,
    connect_ms: f64,
    elapsed_ms: f64,
    throughput_mib_s: f64,
    conns_per_s: f64,
    rss_kb: u64,
    cpu_ms: f64,
    cpu_pct: f64,
}

async fn closed_addr() -> Result<SocketAddr, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    drop(listener);
    Ok(addr)
}

fn build_config(
    args: &Args,
    upstream_addrs: &[String],
    force_max_connections: Option<usize>,
) -> Config {
    let mut cfg = Config::default();
    cfg.general.listen = args.listen.clone().unwrap_or_else(|| "127.0.0.1:0".into());
    cfg.general.forward_log = args.forward_log;
    // 隔离 CF 通用池后台采集/粗筛流量，避免污染基准吞吐与 RSS。
    cfg.cf_pool.enabled = false;
    // 基准必须走上游代理路径：默认排除名单含 127.*，会绕过本地 mock 上游。
    cfg.general.bypass_hosts.clear();
    let max_conn = force_max_connections.or(args.max_connections).or_else(|| {
        if args.scenario.is_limit_scenario() {
            Some(16)
        } else {
            None
        }
    });
    if let Some(max_conn) = max_conn {
        cfg.general.max_connections = max_conn;
    }
    if let Some(secs) = args.handshake_timeout_secs {
        cfg.general.handshake_timeout_secs = secs;
    }
    cfg.upstreams = upstream_addrs
        .iter()
        .enumerate()
        .map(|(i, addr)| UpstreamConfig {
            name: format!("bench-upstream-{}", i + 1),
            addr: addr.clone(),
            kind: UpstreamKind::Http,
            priority: (i + 1) as i32,
            username: None,
            password: None,
        })
        .collect();
    cfg.health.test_url = args
        .health_test_url
        .clone()
        .unwrap_or_else(|| "http://health.bench/health".into());
    if let Some(v) = args.health_interval_secs {
        cfg.health.interval_secs = v;
    }
    if let Some(v) = args.health_timeout_secs {
        cfg.health.timeout_secs = v;
    }
    if let Some(v) = args.health_fail_threshold {
        cfg.health.fail_threshold = v;
    }
    if let Some(v) = args.health_success_threshold {
        cfg.health.success_threshold = v;
    }
    cfg
}

fn stats_snapshot_json(engine: &EngineHandle, role: &str, elapsed_ms: f64) -> Value {
    let snap = engine.snapshot();
    let upstreams: Vec<Value> = snap
        .upstreams
        .iter()
        .map(|u| {
            json!({
                "name": u.name,
                "status": format!("{:?}", u.status),
                "conns": u.conns,
                "checks_total": u.checks_total,
                "checks_failed": u.checks_failed,
                "fail_streak": u.fail_streak,
                "ok_streak": u.ok_streak,
                "latency_ms": u.latency_ms,
            })
        })
        .collect();
    json!({
        "event": "stats",
        "role": role,
        "elapsed_ms": round_to(elapsed_ms, 3),
        "phase": format!("{:?}", snap.phase),
        "listen": snap.listen,
        "active": snap.active,
        "upstreams": upstreams,
        "logs_len": snap.logs.len(),
        "rss_kb": rss_kb(),
        "fd_count": fd_count(),
        "thread_count": thread_count(),
    })
}

async fn run_engine_role(args: &Args) -> Result<(), String> {
    let mut output = Output::open(args.json_out.as_ref())?;
    let cfg = build_config(args, &args.upstreams, None);
    let mut engine = EngineHandle::new(&cfg);
    engine.start(cfg);
    let addr = wait_ready(&engine).await?;
    output.emit(&json!({
        "scenario": args.scenario.as_str(),
        "event": "start",
        "role": "engine",
        "listen": addr.to_string(),
        "upstreams": args.upstreams,
        "max_connections": args.max_connections,
        "handshake_timeout_secs": args.handshake_timeout_secs,
        "forward_log": args.forward_log,
    }));

    let mut stats_file = match args.stats_out.as_ref() {
        Some(path) => Some(
            std::fs::File::create(path)
                .map_err(|e| format!("创建 stats 输出失败 {}: {e}", path.display()))?,
        ),
        None => None,
    };
    let mut interval = tokio::time::interval(Duration::from_millis(args.stats_interval_ms.max(10)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let started = Instant::now();
    loop {
        tokio::select! {
            _ = wait_shutdown_signal() => break,
            _ = interval.tick() => {
                if let Some(file) = stats_file.as_mut() {
                    let value = stats_snapshot_json(
                        &engine,
                        "engine",
                        started.elapsed().as_secs_f64() * 1000.0,
                    );
                    let line = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
                    let _ = writeln!(file, "{line}");
                    let _ = file.flush();
                }
            }
        }
    }
    engine.stop();
    Ok(())
}

async fn run_echo_role(args: &Args) -> Result<(), String> {
    let mut output = Output::open(args.json_out.as_ref())?;
    let bind = args.bind.as_deref().unwrap_or("127.0.0.1:0");
    let addr = echo_server(bind).await.map_err(|e| e.to_string())?;
    output.emit(&json!({
        "event": "start",
        "role": "echo",
        "target": addr.to_string(),
    }));
    wait_shutdown_signal().await;
    Ok(())
}

async fn run_upstream_role(args: &Args) -> Result<(), String> {
    let mut output = Output::open(args.json_out.as_ref())?;
    let bind = args.bind.as_deref().unwrap_or("127.0.0.1:0");
    let opts = UpstreamOptions {
        mode: args.upstream_mode,
        healthy_ms: args.flap_healthy_ms,
        unhealthy_ms: args.flap_unhealthy_ms,
    };
    let addr = upstream_server(bind, opts)
        .await
        .map_err(|e| e.to_string())?;
    output.emit(&json!({
        "event": "start",
        "role": "upstream",
        "upstream": addr.to_string(),
        "mode": args.upstream_mode.as_str(),
        "flap_healthy_ms": args.flap_healthy_ms,
        "flap_unhealthy_ms": args.flap_unhealthy_ms,
    }));
    wait_shutdown_signal().await;
    Ok(())
}

async fn run_client_role(args: &Args) -> Result<(), String> {
    let mut output = Output::open(args.json_out.as_ref())?;
    let engine = parse_socket_addr(
        args.engine
            .as_deref()
            .ok_or("--role client 缺少 --engine")?,
        "--engine",
    )?;
    let target = match args.target.as_deref() {
        Some(v) => parse_socket_addr(v, "--target")?,
        None => "127.0.0.1:1".parse().unwrap(),
    };
    output.emit(&json!({
        "scenario": args.scenario.as_str(),
        "event": "start",
        "role": "client",
        "engine": engine.to_string(),
        "target": target.to_string(),
        "streams": args.streams,
        "bytes": args.bytes,
        "warmup": args.warmup,
        "iterations": args.iterations,
        "duration_secs": args.duration_secs,
        "forward_log": args.forward_log,
        "max_connections": args.max_connections,
    }));
    let res = run_client(args, engine, target, &mut output).await;
    if let Some(file) = output.file.as_mut() {
        let _ = file.flush();
    }
    res
}

async fn run_all(args: Args) -> Result<(), String> {
    let mut output = Output::open(args.json_out.as_ref())?;
    let bind = args.bind.as_deref().unwrap_or("127.0.0.1:0");
    let echo = echo_server(bind).await.map_err(|e| e.to_string())?;
    let normal_opts = UpstreamOptions {
        mode: args.upstream_mode,
        healthy_ms: args.flap_healthy_ms,
        unhealthy_ms: args.flap_unhealthy_ms,
    };
    let mut upstream_addrs = Vec::new();
    if args.scenario == Scenario::ConnectFail {
        upstream_addrs.push(closed_addr().await?.to_string());
    } else if args.scenario == Scenario::ConnectTimeout {
        let addr = upstream_server(
            "127.0.0.1:0",
            UpstreamOptions {
                mode: UpstreamMode::Hang,
                ..normal_opts
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        upstream_addrs.push(addr.to_string());
    } else if args.scenario == Scenario::ConnectFailover {
        upstream_addrs.push(closed_addr().await?.to_string());
        let addr = upstream_server("127.0.0.1:0", normal_opts)
            .await
            .map_err(|e| e.to_string())?;
        upstream_addrs.push(addr.to_string());
    } else {
        let addr = upstream_server("127.0.0.1:0", normal_opts)
            .await
            .map_err(|e| e.to_string())?;
        upstream_addrs.push(addr.to_string());
    }

    let cfg = build_config(&args, &upstream_addrs, None);
    let mut engine = EngineHandle::new(&cfg);
    engine.start(cfg);
    let engine_addr = wait_ready(&engine).await?;
    output.emit(&json!({
        "scenario": args.scenario.as_str(),
        "event": "start",
        "role": "all",
        "engine": engine_addr.to_string(),
        "echo": echo.to_string(),
        "target": echo.to_string(),
        "upstream": upstream_addrs.first(),
        "upstreams": upstream_addrs,
        "streams": args.streams,
        "bytes": args.bytes,
        "warmup": args.warmup,
        "iterations": args.iterations,
        "duration_secs": args.duration_secs,
        "forward_log": args.forward_log,
        "pin_cpu": args.pin_cpu,
        "max_connections": args.max_connections,
    }));

    let res = run_client(&args, engine_addr, echo, &mut output).await;
    engine.stop();
    res
}

async fn run_client(
    args: &Args,
    engine: SocketAddr,
    target: SocketAddr,
    output: &mut Output,
) -> Result<(), String> {
    let socks5_limit = args.scenario == Scenario::Socks5LimitReject;
    let mut holders: Vec<TcpStream> = Vec::new();
    if args.scenario.is_limit_scenario() {
        let holder_count = args.max_connections.unwrap_or(16).max(1);
        for i in 1..=holder_count {
            let (stream, _) = open_tunnel(engine, target, socks5_limit)
                .await
                .map_err(|e| format!("打开第 {i}/{holder_count} 个占位连接失败: {e}"))?;
            holders.push(stream);
        }
        output.emit(&json!({
            "scenario": args.scenario.as_str(),
            "event": "holders_opened",
            "holders": holder_count,
        }));
    }

    let mut measured: Vec<IterRecord> = Vec::with_capacity(args.iterations);
    let mut all_connect_samples: Vec<f64> = Vec::new();
    let mut round_idx = 0usize;
    let mut measure_started: Option<Instant> = None;
    loop {
        let warmup = round_idx < args.warmup;
        if !warmup {
            if args.duration_secs == 0 {
                if measured.len() >= args.iterations {
                    break;
                }
            } else if let Some(started) = measure_started {
                if started.elapsed() >= Duration::from_secs(args.duration_secs)
                    && !measured.is_empty()
                {
                    break;
                }
            }
        }
        if !warmup && measure_started.is_none() {
            measure_started = Some(Instant::now());
        }
        let iteration = if warmup {
            round_idx + 1
        } else {
            measured.len() + 1
        };
        let cpu_start = process_cpu_ms();
        let round_started = Instant::now();
        let mut tasks = Vec::with_capacity(args.streams);
        let task_timeout = Duration::from_secs(args.task_timeout_secs);
        for _ in 0..args.streams {
            tasks.push(tokio::spawn(run_task(
                args.scenario,
                engine,
                target,
                args.bytes,
            )));
        }
        let mut connect_ms = Vec::with_capacity(tasks.len());
        let mut elapsed = Vec::with_capacity(tasks.len());
        let mut failures = 0usize;
        for mut task in tasks {
            let outcome = match tokio::time::timeout(task_timeout, &mut task).await {
                Ok(Ok(Ok(pair))) => Ok(pair),
                Ok(Ok(Err(e))) => Err(e),
                Ok(Err(e)) => Err(format!("任务 panic: {e}")),
                Err(_) => {
                    task.abort();
                    Err(format!("任务超时（{}s）", args.task_timeout_secs))
                }
            };
            match outcome {
                Ok((c, e)) => {
                    connect_ms.push(c);
                    elapsed.push(e);
                }
                Err(e) => {
                    failures += 1;
                    if failures <= 10 {
                        eprintln!("stream 失败: {e}");
                    }
                }
            }
        }
        let max_elapsed = elapsed.iter().copied().fold(0.0_f64, f64::max);
        let max_connect = connect_ms.iter().copied().fold(0.0_f64, f64::max);
        let total_bytes = if args.scenario.is_data_scenario() {
            (args.bytes * args.streams) as f64
        } else {
            0.0
        };
        let throughput = if max_elapsed > 0.0 {
            total_bytes / max_elapsed / (1024.0 * 1024.0)
        } else {
            0.0
        };
        let wall_ms = round_started.elapsed().as_secs_f64() * 1000.0;
        let conns_per_s = if wall_ms > 0.0 {
            args.streams as f64 / (wall_ms / 1000.0)
        } else {
            0.0
        };
        let cpu_ms = (process_cpu_ms() - cpu_start).max(0.0);
        let cpu_pct = if wall_ms > 0.0 {
            cpu_ms / wall_ms * 100.0
        } else {
            0.0
        };
        let rss = rss_kb();
        output.emit(&json!({
            "scenario": args.scenario.as_str(),
            "event": "iteration",
            "phase": if warmup { "warmup" } else { "measure" },
            "streams": args.streams,
            "bytes": args.bytes,
            "iteration": iteration,
            "ok": args.streams - failures,
            "failures": failures,
            "connect_ms": round_to(max_connect, 3),
            "elapsed_ms": round_to(max_elapsed * 1000.0, 3),
            "throughput_mib_s": round_to(throughput, 2),
            "conns_per_s": round_to(conns_per_s, 2),
            "rss_kb": rss,
            "cpu_ms": round_to(cpu_ms, 3),
            "cpu_pct": round_to(cpu_pct, 2),
            "forward_log": args.forward_log,
        }));

        if !warmup {
            all_connect_samples.extend(connect_ms.iter().copied());
            measured.push(IterRecord {
                failures,
                connect_ms: max_connect,
                elapsed_ms: max_elapsed * 1000.0,
                throughput_mib_s: throughput,
                conns_per_s,
                rss_kb: rss,
                cpu_ms,
                cpu_pct,
            });
        }
        round_idx += 1;
    }

    let successful = measured.iter().filter(|r| r.failures == 0).count();
    let failed = measured.len() - successful;
    let throughputs: Vec<f64> = measured.iter().map(|r| r.throughput_mib_s).collect();
    let conns: Vec<f64> = measured.iter().map(|r| r.conns_per_s).collect();
    let connects: Vec<f64> = measured.iter().map(|r| r.connect_ms).collect();
    let elapseds: Vec<f64> = measured.iter().map(|r| r.elapsed_ms).collect();
    let cpus: Vec<f64> = measured.iter().map(|r| r.cpu_ms).collect();
    let cpu_pcts: Vec<f64> = measured.iter().map(|r| r.cpu_pct).collect();
    let rss_values: Vec<f64> = measured.iter().map(|r| r.rss_kb as f64).collect();
    let rss_max = measured.iter().map(|r| r.rss_kb).max().unwrap_or(0);
    let rss_mean = if rss_values.is_empty() {
        0.0
    } else {
        rss_values.iter().sum::<f64>() / rss_values.len() as f64
    };

    let mut recovery_ok: Option<bool> = None;
    if args.scenario.is_limit_scenario() {
        drop(holders);
        let mut succeeded = false;
        let mut last_err = String::new();
        let mut attempts = 0usize;
        let mut recovery_ms = 0.0;
        for attempt in 1..=20 {
            attempts = attempt;
            tokio::time::sleep(Duration::from_millis(50)).await;
            match open_tunnel(engine, target, socks5_limit).await {
                Ok((stream, ms)) => {
                    drop(stream);
                    recovery_ok = Some(true);
                    recovery_ms = ms;
                    succeeded = true;
                    break;
                }
                Err(e) => last_err = e,
            }
        }
        output.emit(&json!({
            "scenario": args.scenario.as_str(),
            "event": "recovery",
            "ok": succeeded,
            "attempts": attempts,
            "connect_ms": round_to(recovery_ms, 3),
            "error": if succeeded { Value::Null } else { json!(last_err) },
        }));
        if !succeeded {
            return Err(format!("连接上限释放后恢复失败: {last_err}"));
        }
    }

    output.emit(&json!({
        "scenario": args.scenario.as_str(),
        "event": "summary",
        "streams": args.streams,
        "bytes": args.bytes,
        "warmup": args.warmup,
        "iterations": measured.len(),
        "requested_iterations": args.iterations,
        "duration_secs": args.duration_secs,
        "forward_log": args.forward_log,
        "pin_cpu": args.pin_cpu,
        "successful_iterations": successful,
        "failed_iterations": failed,
        "connect_samples": all_connect_samples.len(),
        "connect_ms_all": stats_json(&all_connect_samples),
        "throughput_mib_s": stats_json(&throughputs),
        "conns_per_s": stats_json(&conns),
        "connect_ms": stats_json(&connects),
        "elapsed_ms": stats_json(&elapseds),
        "cpu_ms": stats_json(&cpus),
        "cpu_pct": stats_json(&cpu_pcts),
        "rss_kb_mean": round_to(rss_mean, 1),
        "rss_kb_max": rss_max,
        "recovery_ok": recovery_ok,
    }));
    Ok(())
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn main() -> Result<(), String> {
    let args = parse_args()?;
    if let Some(spec) = args.pin_cpu.as_deref() {
        pin_to_cpu(spec)?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建 Tokio runtime 失败: {e}"))?;
    runtime.block_on(async move {
        match args.role {
            Role::All => run_all(args).await,
            Role::Engine => run_engine_role(&args).await,
            Role::Echo => run_echo_role(&args).await,
            Role::Upstream => run_upstream_role(&args).await,
            Role::Client => run_client_role(&args).await,
        }
    })
}
