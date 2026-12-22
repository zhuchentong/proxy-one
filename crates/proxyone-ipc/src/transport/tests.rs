//! transport 层测试：两套平台实现（Unix socket / Windows named pipe）共用。

use super::{LocalListener, LocalStream};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_pipe_path(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!(
        "proxyone-ipc-t-{tag}-{}-{}-{seq}",
        std::process::id(),
        nanos
    );
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("control.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\{name}"))
    }
}

/// 单 acceptor 线程；handler 在 accept 循环线程里串行执行（与测试用法匹配）。
struct TestServer {
    path: PathBuf,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn spawn<F>(path: PathBuf, handler: F) -> Self
    where
        F: Fn(LocalStream) + Send + 'static,
    {
        let listener = LocalListener::bind(&path).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(stream) => handler(stream),
                    Err(_) => break,
                }
            }
        });
        Self {
            path,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 用一次空连接解除阻塞中的 accept。
        let _ = LocalStream::connect(&self.path);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

#[test]
fn connect_missing_endpoint_maps_not_found() {
    #[cfg(windows)]
    let path = PathBuf::from(format!(
        r"\\.\pipe\proxyone-ipc-t-missing-{}",
        std::process::id()
    ));
    #[cfg(unix)]
    let path = std::env::temp_dir().join("proxyone-ipc-t-missing-does-not-exist.sock");
    let err = LocalStream::connect(&path).err().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "got {err:?}");
}

#[test]
fn echo_roundtrip_large_payload_with_multibyte_and_crlf() {
    const PAYLOAD_BYTES: usize = 1024 * 1024;
    let path = unique_pipe_path("echo");
    // 命名管道没有半关闭：服务端按约定长度回显后主动断开，客户端才能读到 EOF。
    let expected = PAYLOAD_BYTES;
    let server = TestServer::spawn(path.clone(), move |stream| {
        let mut writer = stream.try_clone().unwrap();
        let mut reader = stream;
        let mut buf = [0u8; 64 * 1024];
        let mut sent = 0usize;
        while sent < expected {
            let want = buf.len().min(expected - sent);
            let n = reader.read(&mut buf[..want]).unwrap();
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n]).unwrap();
            sent += n;
        }
        writer.flush().unwrap();
        // 显式 drop 关闭服务端实例 → 客户端读到 EOF。
    });
    let mut client = LocalStream::connect(&path).unwrap();
    // 1 MiB 负载，含 UTF-8 中文与 \r\n（管道是字节模式，不做换行翻译）。
    let mut payload = Vec::with_capacity(1024 * 1024);
    for i in 0..(1024 * 1024 / 16) {
        payload.extend_from_slice(format!("行{i}\r\n").as_bytes());
    }
    payload.resize(1024 * 1024, b'x');
    // 写入放在另一线程：Unix socket 缓冲（约 208 KB）小于负载，若先写完再读，
    // 服务端回写会因客户端未读而阻塞、进而停止读取，形成 echo 死锁。
    let mut writer = client.try_clone().unwrap();
    let payload_for_writer = payload.clone();
    let write_thread = std::thread::spawn(move || {
        writer.write_all(&payload_for_writer).unwrap();
        writer.flush().unwrap();
    });
    let mut echoed = Vec::new();
    client.read_to_end(&mut echoed).unwrap();
    write_thread.join().unwrap();
    assert_eq!(echoed.len(), payload.len());
    assert_eq!(echoed, payload);
    drop(server);
}

#[test]
fn line_protocol_multiple_sequential_clients() {
    let path = unique_pipe_path("multi");
    let server = TestServer::spawn(path.clone(), |stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.is_empty() {
                continue;
            }
            writeln!(writer, "ack:{line}").unwrap();
        }
    });
    for i in 0..4 {
        let mut client = LocalStream::connect(&path).unwrap();
        writeln!(client, "ping-{i}").unwrap();
        client.flush().unwrap();
        let mut resp = String::new();
        BufReader::new(client).read_line(&mut resp).unwrap();
        assert_eq!(resp.trim_end(), format!("ack:ping-{i}"));
    }
    drop(server);
}

#[test]
fn concurrent_clients_interleave_safely() {
    let path = Arc::new(unique_pipe_path("conc"));
    let server = TestServer::spawn((*path).clone(), |stream| {
        let mut writer = stream.try_clone().unwrap();
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if line.is_empty() {
                continue;
            }
            writeln!(writer, "ack:{line}").unwrap();
        }
    });
    let mut joins = Vec::new();
    for i in 0..4 {
        let path = path.clone();
        joins.push(std::thread::spawn(move || {
            let mut client = LocalStream::connect(&path).unwrap();
            writeln!(client, "hello-{i}").unwrap();
            client.flush().unwrap();
            let mut resp = String::new();
            BufReader::new(client).read_line(&mut resp).unwrap();
            assert_eq!(resp.trim_end(), format!("ack:hello-{i}"));
        }));
    }
    for j in joins {
        j.join().unwrap();
    }
    drop(server);
}

#[cfg(windows)]
#[test]
fn first_instance_bind_is_exclusive() {
    let path = unique_pipe_path("exclusive");
    let _first = LocalListener::bind(&path).unwrap();
    let second = LocalListener::bind(&path);
    let err = second.err().unwrap();
    assert_eq!(
        err.raw_os_error(),
        Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32),
        "got {err:?}"
    );
}

#[cfg(windows)]
#[test]
fn control_pipe_path_contains_user_sid() {
    let p = super::control_pipe_path();
    let s = p.to_str().unwrap();
    assert!(s.starts_with(r"\\.\pipe\proxyone-"), "got {s}");
    let sid = proxyone_types::paths::user_sid();
    assert_ne!(sid, "unknown", "当前测试环境的用户 SID 查询应成功");
    assert!(s.contains(&sid), "pipe path {s} 应包含 SID {sid}");
}

/// 回归：同步句柄会让「读线程挂起 + 另一线程写」因文件对象级锁死锁。
/// 读线程先阻塞，主线程随后写必须能完成，服务端回显后读线程被唤醒。
#[cfg(windows)]
#[test]
fn pending_read_does_not_block_write_on_cloned_handle() {
    let path = unique_pipe_path("rw");
    let _server = TestServer::spawn(path.clone(), |stream| {
        let mut writer = stream.try_clone().unwrap();
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            writeln!(writer, "ack:{line}").unwrap();
        }
    });
    let mut client = LocalStream::connect(&path).unwrap();
    let mut reader = client.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let r = BufReader::new(&mut reader).read_line(&mut line);
        let _ = tx.send(r.map(|_| line));
    });
    // 让读线程先真正挂起。
    std::thread::sleep(Duration::from_millis(200));
    client.write_all(b"hello\n").unwrap();
    let line = rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
    assert_eq!(line.trim_end(), "ack:hello");
}

/// `Canceller` 可从另一线程解除挂起中的读（`Session::close` 的路径）。
#[cfg(windows)]
#[test]
fn canceller_unblocks_blocked_read_from_other_thread() {
    let path = unique_pipe_path("cancel");
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done2 = done.clone();
    let _server = TestServer::spawn(path.clone(), move |_| {
        // 持有连接但不读：保证客户端的读一直挂起。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done2.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let mut client = LocalStream::connect(&path).unwrap();
    client.write_all(b"line\n").unwrap();
    let mut reader = client.try_clone().unwrap();
    let cancel = client.canceller().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        let _ = tx.send(reader.read(&mut buf));
    });
    std::thread::sleep(Duration::from_millis(200));
    cancel.cancel();
    let res = rx.recv_timeout(Duration::from_secs(2));
    let err = res.expect("取消后读线程应在 2 秒内返回").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "got {err:?}");
    done.store(true, Ordering::SeqCst);
}

/// 服务端实例 `shutdown` 解除自己读线程的阻塞（daemon 停止/踢连接的路径）。
#[cfg(windows)]
#[test]
fn server_shutdown_unblocks_its_blocked_read() {
    let path = unique_pipe_path("srvshut");
    let (tx, rx) = std::sync::mpsc::channel();
    let _server = TestServer::spawn(path.clone(), move |stream| {
        let control = stream.try_clone().unwrap();
        let mut reader = stream;
        let t = std::thread::spawn(move || {
            // 等读真正挂起后再触发 shutdown。
            std::thread::sleep(Duration::from_millis(200));
            control.shutdown().unwrap();
        });
        let mut buf = [0u8; 64];
        let r = reader.read(&mut buf);
        let _ = t.join();
        let _ = tx.send(r);
    });
    // 不写任何数据：服务端的读必须一直挂起，直到 shutdown。
    let _client = LocalStream::connect(&path).unwrap();
    let res = rx.recv_timeout(Duration::from_secs(2));
    let err = res
        .expect("shutdown 后服务端读应在 2 秒内返回")
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "got {err:?}");
}

/// 写超时：对端不读、缓冲写满后按 `set_write_timeout` 返回 `WouldBlock`。
#[cfg(windows)]
#[test]
fn write_timeout_returns_would_block_when_peer_not_reading() {
    let path = unique_pipe_path("wto");
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done2 = done.clone();
    let _server = TestServer::spawn(path.clone(), move |_| {
        // 持有连接但不读，直到测试通知结束（最多 5 秒兜底）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done2.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let mut client = LocalStream::connect(&path).unwrap();
    client
        .set_write_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let chunk = vec![b'x'; 1024 * 1024];
    let started = std::time::Instant::now();
    let mut outcome = Ok(());
    // 管道缓冲 4 MiB：最多写 16 MiB 必然撞上满缓冲。
    for _ in 0..16 {
        outcome = client.write_all(&chunk);
        if outcome.is_err() {
            break;
        }
    }
    let elapsed = started.elapsed();
    let err = outcome.expect_err("对端不读时写应在超时后失败");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "got {err:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "写超时未及时返回: {elapsed:?}"
    );
    done.store(true, Ordering::SeqCst);
}

/// 客户端句柄全部关闭 → 服务端阻塞读返回 EOF。
#[cfg(windows)]
#[test]
fn client_disconnect_unblocks_server_read() {
    let path = unique_pipe_path("disc");
    let (tx, rx) = std::sync::mpsc::channel();
    let _server = TestServer::spawn(path.clone(), move |stream| {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let _ = tx.send(reader.read_line(&mut line));
    });
    let mut client = LocalStream::connect(&path).unwrap();
    writeln!(client, "hello").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    drop(client);
    let res = rx.recv_timeout(Duration::from_secs(2));
    assert!(res.is_ok(), "客户端句柄全部关闭未解除服务端阻塞读");
}
