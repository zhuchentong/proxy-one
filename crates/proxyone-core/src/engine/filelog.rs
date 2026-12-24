//! 异步日志落盘：有界队列 + 独立写线程 + 按字节计数轮转。
//!
//! 数据面只做一次内存环写入和 `try_send`，文件 IO、控制台输出与格式化都在
//! 独立写线程完成；队列满时丢弃并计数，绝不阻塞转发任务。

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use super::state::{LogEntry, LogLevel};

/// 日志文件轮转阈值：超过后 `proxyone.log` 改名为 `proxyone.log.1` 重新开始。
const LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;
/// 有界队列容量：满时丢弃日志并计数，绝不反压转发线程。
const LOG_QUEUE_CAP: usize = 1024;
/// 单次批量最多合并写入的行数。
const LOG_BATCH_MAX: usize = 256;

pub(super) struct LogLine {
    pub at: chrono::DateTime<chrono::Local>,
    pub level: LogLevel,
    pub msg: String,
}

/// 引擎日志写入端：可安全地在同步/异步上下文中 `try_send`。
pub(super) struct LogSink {
    tx: Option<SyncSender<LogLine>>,
    join: Option<JoinHandle<()>>,
    dropped: Arc<AtomicU64>,
}

impl LogSink {
    pub(super) fn new(dir: Option<PathBuf>, ring: Arc<Mutex<VecDeque<LogEntry>>>) -> Self {
        let (tx, rx) = sync_channel::<LogLine>(LOG_QUEUE_CAP);
        let dropped = Arc::new(AtomicU64::new(0));
        let dropped_thread = dropped.clone();
        let console = !cfg!(test);
        let join = std::thread::Builder::new()
            .name("proxyone-log".into())
            .spawn(move || {
                writer_loop(rx, dir, ring, dropped_thread, console);
            })
            .ok();
        if join.is_none() {
            eprintln!("日志写线程启动失败，日志仅保留内存环");
        }
        Self {
            tx: Some(tx),
            join,
            dropped,
        }
    }

    /// 非阻塞投递；返回 false 表示已丢弃（队列满或写线程不可用）。
    pub(super) fn try_send(&self, line: LogLine) -> bool {
        let Some(tx) = self.tx.as_ref() else {
            return false;
        };
        match tx.try_send(line) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for LogSink {
    fn drop(&mut self) {
        // 先关闭发送端，写线程会在排空队列后退出；再等待它完成 flush。
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn writer_loop(
    rx: std::sync::mpsc::Receiver<LogLine>,
    dir: Option<PathBuf>,
    ring: Arc<Mutex<VecDeque<LogEntry>>>,
    dropped: Arc<AtomicU64>,
    console: bool,
) {
    let path = dir.map(|d| d.join("proxyone.log"));
    let mut writer = FileWriter::open(path);
    let mut batch: Vec<LogLine> = Vec::with_capacity(LOG_BATCH_MAX);

    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                batch.push(line);
                while batch.len() < LOG_BATCH_MAX {
                    match rx.try_recv() {
                        Ok(l) => batch.push(l),
                        Err(_) => break,
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                flush_dropped(&mut writer, &ring, &dropped, console);
                writer.flush();
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                while let Ok(l) = rx.try_recv() {
                    batch.push(l);
                }
                write_batch(&mut writer, &batch, console);
                flush_dropped(&mut writer, &ring, &dropped, console);
                writer.flush();
                break;
            }
        }
        if !batch.is_empty() {
            write_batch(&mut writer, &batch, console);
            batch.clear();
            flush_dropped(&mut writer, &ring, &dropped, console);
            writer.flush();
        }
    }
}

fn write_batch(writer: &mut FileWriter, batch: &[LogLine], console: bool) {
    for line in batch {
        let time = line.at.format("%H:%M:%S").to_string();
        let text = format!(
            "{} [{}] [{}] {}",
            line.at.format("%F"),
            time,
            line.level,
            line.msg
        );
        writer.write_line(&text);
        if console {
            println!("[{}] [{}] {}", time, line.level, line.msg);
        }
    }
}

fn flush_dropped(
    writer: &mut FileWriter,
    ring: &Arc<Mutex<VecDeque<LogEntry>>>,
    dropped: &AtomicU64,
    console: bool,
) {
    let n = dropped.swap(0, Ordering::Relaxed);
    if n == 0 {
        return;
    }
    let at = chrono::Local::now();
    let time = at.format("%H:%M:%S").to_string();
    let msg = format!("日志队列已满，丢弃 {n} 条日志（不影响转发）");
    if let Ok(mut ring) = ring.lock() {
        ring.push_back(LogEntry {
            time: time.clone(),
            level: LogLevel::Warn,
            msg: msg.clone(),
        });
        while ring.len() > super::state::LOG_CAP {
            ring.pop_front();
        }
    }
    let text = format!(
        "{} [{}] [{}] {}",
        at.format("%F"),
        time,
        LogLevel::Warn,
        msg
    );
    writer.write_line(&text);
    if console {
        println!("[{}] [{}] {}", time, LogLevel::Warn, msg);
    }
}

struct FileWriter {
    file: Option<BufWriter<File>>,
    path: PathBuf,
    bytes: u64,
}

impl FileWriter {
    fn open(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            return Self {
                file: None,
                path: PathBuf::new(),
                bytes: 0,
            };
        };
        let mut writer = Self {
            file: None,
            path,
            bytes: 0,
        };
        writer.open_current();
        writer
    }

    fn open_current(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .ok();
        if let Some(f) = file {
            self.bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
            self.file = Some(BufWriter::new(f));
        } else {
            self.file = None;
            eprintln!("日志文件不可用，仅输出到内存/控制台");
        }
    }

    fn write_line(&mut self, line: &str) {
        if self.file.is_none() {
            return;
        }
        let add = line.len() as u64 + 1;
        if self.bytes.saturating_add(add) > LOG_ROTATE_BYTES {
            self.rotate();
        }
        let Some(f) = self.file.as_mut() else {
            return;
        };
        if f.write_all(line.as_bytes()).is_ok() && f.write_all(b"\n").is_ok() {
            self.bytes = self.bytes.saturating_add(add);
        }
    }

    fn flush(&mut self) {
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
    }

    fn rotate(&mut self) {
        self.flush();
        self.file = None;
        let rotated = self.path.with_extension("log.1");
        let _ = std::fs::rename(&self.path, rotated);
        self.open_current();
        // 旧文件已重命名，新文件从 0 开始；open_current 读到的当前文件大小若因
        // 之前失败保留则仍按实际值计。
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[test]
    fn writes_batched_lines_to_file_and_closes_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "proxyone-log-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ring = Arc::new(Mutex::new(VecDeque::new()));
        let sink = LogSink::new(Some(dir.clone()), ring.clone());
        assert!(sink.try_send(LogLine {
            at: chrono::Local::now(),
            level: LogLevel::Info,
            msg: "hello-async-log".into(),
        }));
        drop(sink);
        let text = std::fs::read_to_string(dir.join("proxyone.log")).unwrap();
        assert!(text.contains("hello-async-log"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
