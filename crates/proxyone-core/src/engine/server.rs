//! 入站监听：接受 TCP 连接，按首字节嗅探协议并分发到对应处理器。

use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::watch;

use super::http;
use super::socks5;
use super::state::{EngineCtx, LogLevel};

const OVER_LIMIT_RESPONSE_HTTP: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const OVER_LIMIT_REJECT_PEEK: Duration = Duration::from_millis(200);

pub async fn run(listener: TcpListener, ctx: Arc<EngineCtx>, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            r = listener.accept() => match r {
                Ok((s, _peer)) => match ctx.conn_limiter.try_acquire() {
                    Ok(permit) => {
                        let ctx = ctx.clone();
                        tokio::spawn(handle(s, ctx, permit));
                    }
                    Err(()) => {
                        ctx.conn_limiter.record_rejected();
                        // 拒绝任务也受独立小槽位限制；槽位用尽直接丢弃连接。
                        if let Some(slot) = ctx.conn_limiter.try_reject_slot() {
                            tokio::spawn(reject_over_limit(s, slot));
                        }
                    }
                },
                Err(e) => {
                    ctx.log(LogLevel::Error, format!("accept 失败: {e}"));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    ctx.log(LogLevel::Info, "监听循环已退出");
}

/// 超限快速失败：最多读首字节识别协议，HTTP 返回 503，SOCKS5 回复无可接受认证方法。
async fn reject_over_limit(mut stream: TcpStream, _slot: OwnedSemaphorePermit) {
    let mut first = [0u8; 1];
    let n = match tokio::time::timeout(OVER_LIMIT_REJECT_PEEK, stream.peek(&mut first)).await {
        Ok(Ok(n)) => n,
        _ => return,
    };
    if n == 0 {
        return;
    }
    match first[0] {
        0x05 => {
            let _ = stream.write_all(&[0x05, 0xFF]).await;
        }
        0x04 => {}
        _ => {
            let _ = stream.write_all(OVER_LIMIT_RESPONSE_HTTP).await;
        }
    }
}

/// 首字节嗅探：0x05 → SOCKS5；0x04 → SOCKS4（明确拒绝）；其余 → HTTP/1.1。
async fn handle(stream: TcpStream, ctx: Arc<EngineCtx>, _permit: Option<OwnedSemaphorePermit>) {
    let mut first = [0u8; 1];
    let timeout = Duration::from_secs(ctx.cfg.general.handshake_timeout_secs.max(1));
    let n = match tokio::time::timeout(timeout, stream.peek(&mut first)).await {
        Ok(Ok(n)) => n,
        Ok(Err(_)) => return,
        Err(_) => {
            ctx.state.record_handshake_timeout();
            super::log_agg::record(
                &ctx,
                super::log_agg::LogCategory::HandshakeTimeout,
                "客户端首字节嗅探超时，已断开".into(),
            );
            return;
        }
    };
    if n == 0 {
        return;
    }
    match first[0] {
        0x05 => socks5::handle(stream, ctx).await,
        0x04 => {
            ctx.log(
                LogLevel::Warn,
                "收到 SOCKS4 请求，已拒绝（仅支持 SOCKS5/HTTP）",
            );
        }
        _ => http::handle(stream, ctx).await,
    }
}
