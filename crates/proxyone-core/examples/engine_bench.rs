//! R4 基准示例：本地 echo 目标 + mock HTTP CONNECT 上游 + 引擎混合入口。
//!
//! 用法：
//!   cargo run --release -p proxyone-core --example engine_bench -- \
//!     --streams 1 --bytes 16777216 --warmup 2 --iterations 10
//!
//! 输出每轮一行 JSON（warmup 与正式轮次用 `phase` 区分），最后输出一行
//! `event=summary` 的汇总统计（mean/median/p95/p99/stddev、CPU、RSS）。
//! `--json-out PATH` 会把所有 JSON 行单独写入文件，避免与引擎日志混在一起。

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use proxyone_core::config::{Config, UpstreamConfig, UpstreamKind};
use proxyone_core::engine::{EngineHandle, Phase};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
struct Args {
    streams: usize,
    bytes: usize,
    warmup: usize,
    iterations: usize,
    forward_log: bool,
    pin_cpu: Option<String>,
    json_out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        streams: 1,
        bytes: 16 * 1024 * 1024,
        warmup: 2,
        iterations: 10,
        forward_log: false,
        pin_cpu: None,
        json_out: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--streams" => {
                args.streams = it
                    .next()
                    .ok_or("--streams 缺少数值")?
                    .parse()
                    .map_err(|_| "--streams 非法")?;
            }
            "--bytes" => {
                args.bytes = it
                    .next()
                    .ok_or("--bytes 缺少数值")?
                    .parse()
                    .map_err(|_| "--bytes 非法")?;
            }
            "--warmup" => {
                args.warmup = it
                    .next()
                    .ok_or("--warmup 缺少数值")?
                    .parse()
                    .map_err(|_| "--warmup 非法")?;
            }
            "--iterations" => {
                args.iterations = it
                    .next()
                    .ok_or("--iterations 缺少数值")?
                    .parse()
                    .map_err(|_| "--iterations 非法")?;
            }
            "--forward-log" => args.forward_log = true,
            "--pin-cpu" => {
                args.pin_cpu = Some(it.next().ok_or("--pin-cpu 缺少数值")?);
            }
            "--json-out" => {
                args.json_out = Some(PathBuf::from(it.next().ok_or("--json-out 缺少路径")?));
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    if args.streams == 0 || args.bytes == 0 || args.iterations == 0 {
        return Err("streams/bytes/iterations 必须大于 0".into());
    }
    Ok(args)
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

async fn echo_server() -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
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

async fn mock_http_proxy() -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((mut inbound, _)) = listener.accept().await else {
                break;
            };
            inbound.set_nodelay(true).ok();
            tokio::spawn(async move {
                let mut head = Vec::with_capacity(1024);
                let mut buf = [0u8; 1024];
                loop {
                    let n = match inbound.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    head.extend_from_slice(&buf[..n]);
                    if head.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if head.len() > 64 * 1024 {
                        return;
                    }
                }
                let text = String::from_utf8_lossy(&head);
                let target = text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");
                let Ok(mut out) = TcpStream::connect(target).await else {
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

async fn run_one_stream(
    engine: SocketAddr,
    target: SocketAddr,
    bytes: usize,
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
    let connect_ms = started.elapsed().as_secs_f64() * 1000.0;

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
    rss_kb: u64,
    cpu_ms: f64,
    cpu_pct: f64,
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
    runtime.block_on(run(args))
}

async fn run(args: Args) -> Result<(), String> {
    let mut output = Output::open(args.json_out.as_ref())?;
    let echo = echo_server().await.map_err(|e| e.to_string())?;
    let upstream = mock_http_proxy().await.map_err(|e| e.to_string())?;

    let mut cfg = Config::default();
    cfg.general.listen = "127.0.0.1:0".into();
    cfg.general.forward_log = args.forward_log;
    // 隔离 CF 通用池后台采集/粗筛流量，避免污染基准吞吐与 RSS。
    cfg.cf_pool.enabled = false;
    // 基准必须走上游代理路径：默认排除名单含 127.*，会绕过本地 mock 上游。
    cfg.general.bypass_hosts.clear();
    cfg.upstreams = vec![UpstreamConfig {
        name: "bench-upstream".into(),
        addr: upstream.to_string(),
        kind: UpstreamKind::Http,
        priority: 1,
        username: None,
        password: None,
    }];
    let mut engine = EngineHandle::new(&cfg);
    engine.start(cfg);
    let engine_addr = wait_ready(&engine).await?;
    output.emit(&json!({
        "scenario": "connect_echo",
        "event": "start",
        "engine": engine_addr.to_string(),
        "echo": echo.to_string(),
        "upstream": upstream.to_string(),
        "streams": args.streams,
        "bytes": args.bytes,
        "warmup": args.warmup,
        "iterations": args.iterations,
        "forward_log": args.forward_log,
        "pin_cpu": args.pin_cpu,
    }));

    let mut measured: Vec<IterRecord> = Vec::with_capacity(args.iterations);
    let total_rounds = args.warmup + args.iterations;
    for round in 1..=total_rounds {
        let warmup = round <= args.warmup;
        let iteration = if warmup { round } else { round - args.warmup };
        let cpu_start = process_cpu_ms();
        let round_started = Instant::now();
        let mut tasks = Vec::with_capacity(args.streams);
        for _ in 0..args.streams {
            tasks.push(tokio::spawn(run_one_stream(engine_addr, echo, args.bytes)));
        }
        let mut connect_ms = Vec::with_capacity(tasks.len());
        let mut elapsed = Vec::with_capacity(tasks.len());
        let mut failures = 0usize;
        for task in tasks {
            match task.await.map_err(|e| e.to_string())? {
                Ok((c, e)) => {
                    connect_ms.push(c);
                    elapsed.push(e);
                }
                Err(e) => {
                    failures += 1;
                    eprintln!("stream 失败: {e}");
                }
            }
        }
        let max_elapsed = elapsed.iter().copied().fold(0.0_f64, f64::max);
        let max_connect = connect_ms.iter().copied().fold(0.0_f64, f64::max);
        let total_bytes = (args.bytes * args.streams) as f64;
        let throughput = if max_elapsed > 0.0 {
            total_bytes / max_elapsed / (1024.0 * 1024.0)
        } else {
            0.0
        };
        let wall_ms = round_started.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = (process_cpu_ms() - cpu_start).max(0.0);
        let cpu_pct = if wall_ms > 0.0 {
            cpu_ms / wall_ms * 100.0
        } else {
            0.0
        };
        let rss = rss_kb();
        output.emit(&json!({
            "scenario": "connect_echo",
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
            "rss_kb": rss,
            "cpu_ms": round_to(cpu_ms, 3),
            "cpu_pct": round_to(cpu_pct, 2),
            "forward_log": args.forward_log,
        }));

        if !warmup {
            measured.push(IterRecord {
                failures,
                connect_ms: max_connect,
                elapsed_ms: max_elapsed * 1000.0,
                throughput_mib_s: throughput,
                rss_kb: rss,
                cpu_ms,
                cpu_pct,
            });
        }
    }

    let successful = measured.iter().filter(|r| r.failures == 0).count();
    let failed = measured.len() - successful;
    let throughputs: Vec<f64> = measured.iter().map(|r| r.throughput_mib_s).collect();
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
    output.emit(&json!({
        "scenario": "connect_echo",
        "event": "summary",
        "streams": args.streams,
        "bytes": args.bytes,
        "warmup": args.warmup,
        "iterations": args.iterations,
        "forward_log": args.forward_log,
        "pin_cpu": args.pin_cpu,
        "successful_iterations": successful,
        "failed_iterations": failed,
        "throughput_mib_s": stats_json(&throughputs),
        "connect_ms": stats_json(&connects),
        "elapsed_ms": stats_json(&elapseds),
        "cpu_ms": stats_json(&cpus),
        "cpu_pct": stats_json(&cpu_pcts),
        "rss_kb_mean": round_to(rss_mean, 1),
        "rss_kb_max": rss_max,
    }));

    engine.stop();
    Ok(())
}
