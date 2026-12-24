//! SOCKS5 入口：握手 / 请求解析交给 `socks5-impl::server`，业务链路不变——
//! CONNECT → [`router::connect_tracked`] → [`CountingStream`] → [`rules::relay`]；
//! UDP ASSOCIATE → [`udp_relay`]（TUN 模式下 tun2proxy 的 UDP 数据面）；
//! BIND 不支持。

use std::sync::Arc;
use std::time::Duration;

use socks5_impl::Address;
use socks5_impl::protocol::Reply;
use socks5_impl::server::auth::NoAuth;
use socks5_impl::server::connection::connect::NeedReply as ConnectNeedReply;
use socks5_impl::server::{AuthAdaptor, ClientConnection, Connect, IncomingConnection};
use tokio::net::TcpStream;

use super::router;
use super::state::EngineCtx;
use super::state::LogLevel;
use super::stream::{CountingStream, noop_callbacks, traffic_callbacks};
use super::udp_relay;

/// 不支持的 SOCKS5 命令告警限流窗口。
const UNSUPPORTED_CMD_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// 该命令码的告警在本窗口内是否应记录（每码独立限流；首个连接恒记录）。
pub(super) fn unsupported_cmd_ratelimit(cmd: u8) -> bool {
    unsupported_cmd_ratelimit_at(cmd, now_ms())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 限流判定（纯逻辑，便于单测注入时间）。
fn should_log(last: Option<u64>, now: u64) -> bool {
    match last {
        None => true,
        Some(l) => now.saturating_sub(l) >= UNSUPPORTED_CMD_LOG_INTERVAL.as_millis() as u64,
    }
}

pub(super) fn unsupported_cmd_ratelimit_at(cmd: u8, now: u64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    // 每个命令码一个「上次记录时刻（ms）」；命令码只有 u8，用固定数组无锁处理
    static LAST_LOG: std::sync::OnceLock<[AtomicU64; 256]> = std::sync::OnceLock::new();
    let arr = LAST_LOG.get_or_init(|| std::array::from_fn(|_| AtomicU64::new(0)));
    let slot = &arr[cmd as usize];
    let last = slot.load(Ordering::Relaxed);
    // 0 表示从未记录（now 恒 > 10s，天然通过）
    if !should_log((last != 0).then_some(last), now) {
        return false;
    }
    slot.store(now, Ordering::Relaxed);
    true
}

pub async fn handle(stream: TcpStream, ctx: Arc<EngineCtx>) {
    stream.set_nodelay(true).ok();
    let timeout = Duration::from_secs(ctx.cfg.general.handshake_timeout_secs.max(1));
    // 无认证入口：客户端须提供 0x00，否则回 0xFF 并断开（与原手写解析一致）
    let auth: AuthAdaptor = Arc::new(NoAuth);
    let conn = match IncomingConnection::new(stream, auth)
        .authenticate_with_timeout(timeout)
        .await
    {
        Ok(c) => c,
        Err(_) => {
            ctx.state.record_handshake_timeout();
            super::log_agg::record(
                &ctx,
                super::log_agg::LogCategory::HandshakeTimeout,
                "SOCKS5 认证握手超时，已断开".into(),
            );
            return;
        }
    };
    let request = match tokio::time::timeout(timeout, conn.wait_request()).await {
        Ok(r) => r,
        Err(_) => {
            ctx.state.record_handshake_timeout();
            super::log_agg::record(
                &ctx,
                super::log_agg::LogCategory::HandshakeTimeout,
                "SOCKS5 请求读取超时，已断开".into(),
            );
            return;
        }
    };
    match request {
        Ok(ClientConnection::Connect(c, addr)) => connect_flow(c, addr, ctx).await,
        Ok(ClientConnection::UdpAssociate(a, _client_declared)) => {
            udp_relay::serve(a, ctx).await;
        }
        Ok(ClientConnection::Bind(b, _)) => {
            if unsupported_cmd_ratelimit(0x02) {
                ctx.log(
                    LogLevel::Warn,
                    "SOCKS5 不支持 BIND 命令（0x02；此告警 10s 内不重复）",
                );
            }
            let _ = b
                .reply(Reply::CommandNotSupported, Address::unspecified_v4())
                .await;
        }
        Err(_) => {}
    }
}

/// CONNECT：选路 → 记账流 → 回复成功 → 双向转发。失败回 0x01 并记日志。
async fn connect_flow(c: Connect<ConnectNeedReply>, addr: Address, ctx: Arc<EngineCtx>) {
    let host = addr.host();
    let port = addr.port();
    match router::connect_tracked(&ctx, "SOCKS5", &host, port).await {
        Ok(router::Connected {
            route,
            stream: up,
            mut guard,
        }) => {
            let (on_write, on_read) = match route.upstream_idx() {
                Some(idx) => traffic_callbacks(ctx.state.clone(), idx),
                None => noop_callbacks(),
            };
            let mut up = CountingStream::new(up, on_write, on_read);
            let ready = match c.reply(Reply::Succeeded, Address::unspecified_v4()).await {
                Ok(r) => r,
                Err(_) => return,
            };
            let mut stream: TcpStream = ready.into();
            let res = super::rules::relay(&mut guard, &mut stream, &mut up).await;
            router::note_upstream_failure(&ctx, route, res.is_err());
        }
        Err(e) => {
            super::log_agg::record(
                &ctx,
                super::log_agg::LogCategory::ConnectFail,
                format!("SOCKS5 {host}:{port} 失败: {e}"),
            );
            let _ = c
                .reply(Reply::GeneralFailure, Address::unspecified_v4())
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_cmd_ratelimit_first_then_suppress_then_release() {
        let t0 = 1_000_000u64;
        // 首次恒记录
        assert!(should_log(None, t0));
        // 窗口内抑制
        assert!(!should_log(Some(t0), t0 + 1_000));
        assert!(!should_log(Some(t0), t0 + 9_999));
        // 窗口到期放行
        assert!(should_log(Some(t0), t0 + 10_000));
        assert!(should_log(Some(t0), t0 + 60_000));
    }

    #[test]
    fn unsupported_cmd_ratelimit_per_cmd_independent() {
        // 两个不同命令码各自独立计数（真实全局状态：用稀疏的码避免与其他测试干扰）
        let a = unsupported_cmd_ratelimit(0xfe);
        let b = unsupported_cmd_ratelimit(0xfd);
        // 第二次同码在窗口内应被抑制（若上面是首次记录）
        assert!(a, "首次应记录");
        assert!(b, "不同命令码首次应记录");
        assert!(!unsupported_cmd_ratelimit(0xfe), "同码窗口内应抑制");
    }
}
