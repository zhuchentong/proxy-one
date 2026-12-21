//! TUN 启用闸门：启用前取基线，启用后经 TUN 自检；不带病运行。

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::config::Config;

use super::{egress, stream, url};

/// 经 TUN 自检的总超时。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 启用前基线探测的超时（此时没有 TUN，放宽一些）。
const BASELINE_TIMEOUT: Duration = Duration::from_secs(8);
/// test_url 的主机是 IP 字面量时，用它检查 DNS 是否被 TUN 接管。
const DNS_PROBE_NAME: &str = "www.gstatic.com";
const UA: &str = "proxyone-tun-gate";

/// 经 TUN 自检的结果。
pub struct GateResult {
    /// 不打标的 DNS 查询是否被 TUN 内的虚拟 DNS 接管（答案是 fake-IP）。
    pub dns_hijacked: bool,
    /// 给日志看的摘要。
    pub detail: String,
}

/// 与健康检查一致的「通了」判定。
pub fn reachable(code: u16) -> bool {
    (200..400).contains(&code)
}

/// 写出一个 HTTP 请求，读到响应头后返回状态码。
async fn http_roundtrip<S>(mut s: S, req: &str) -> Result<u16, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    s.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送请求失败: {e}"))?;
    let (head, _left) = stream::read_head(&mut s, 16 * 1024)
        .await
        .map_err(|e| format!("读取响应失败: {e}"))?;
    let line = String::from_utf8_lossy(head.split(|&b| b == b'\n').next().unwrap_or(&[]));
    line.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| format!("响应行异常: {}", line.trim()))
}

/// 启用前基线：经引擎入口（普通代理模式）访问一次 test_url，返回状态码。
pub async fn baseline(cfg: &Config) -> Result<u16, String> {
    let (host, port, path) = url::parse_http_target(&cfg.health.test_url)?;
    let listen = cfg.general.listen.trim_start_matches("http://");
    let fut = async {
        let s = tokio::net::TcpStream::connect(listen)
            .await
            .map_err(|e| format!("连接入口 {listen} 失败: {e}"))?;
        http_roundtrip(
            s,
            &format!(
                "GET http://{host}:{port}{path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {UA}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await
    };
    tokio::time::timeout(BASELINE_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| Err("8 秒内无响应".to_string()))
}

/// 启用后自检：不打标的 DNS + 不打标的 TCP，都必须穿过 TUN 才能成功。
pub async fn probe(cfg: &Config) -> Result<GateResult, String> {
    let (host, port, path) = url::parse_http_target(&cfg.health.test_url)?;
    let bare = host.trim_matches(['[', ']']);
    let literal = bare.parse::<IpAddr>().is_ok();
    let name = if literal { DNS_PROBE_NAME } else { bare };
    let pool: cidr::Ipv4Cidr = cfg
        .tun
        .fake_ip_pool
        .parse()
        .map_err(|e| format!("fake_ip_pool 无效: {e}"))?;
    let fut = async {
        let dns = egress::dns_lookup_plain(name).await;
        let fake = dns
            .as_ref()
            .ok()
            .and_then(|v| v.first().map(|ip| pool.contains(ip)));
        let addr: SocketAddr = if literal {
            format!("{host}:{port}")
                .parse()
                .map_err(|_| format!("test_url 主机无效: {host}"))?
        } else {
            let e = dns
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            let ip = dns
                .as_ref()
                .ok()
                .and_then(|v| v.first().copied())
                .ok_or_else(|| format!("DNS 查询 {name} 失败: {e}"))?;
            (ip, port).into()
        };
        let s = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| format!("经 TUN 连接 {addr} 失败: {e}"))?;
        let code = http_roundtrip(
            s,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {UA}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await?;
        if !reachable(code) {
            return Err(format!("经 TUN 访问 {host} 返回 HTTP {code}"));
        }
        let dns_note = match fake {
            Some(true) => format!("{name} 解析为 fake-IP，HTTP {code}"),
            Some(false) => format!("{name} 解析为真实地址 {addr}，HTTP {code}"),
            None => format!("{addr}，HTTP {code}；DNS 劫持未检查"),
        };
        Ok(GateResult {
            dns_hijacked: fake.unwrap_or(false),
            detail: dns_note,
        })
    };
    tokio::time::timeout(PROBE_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| Err("5 秒内无响应".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn roundtrip_reads_status_line() {
        let (client, mut server) = tokio::io::duplex(256);
        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            let n = server.read(&mut buf).await.unwrap_or(0);
            server
                .write_all(b"HTTP/1.1 204 No Content\r\nX: y\r\n\r\n")
                .await
                .unwrap();
            buf[..n].to_vec()
        });
        let code = http_roundtrip(
            client,
            "GET / HTTP/1.1\r\nHost: a\r\nUser-Agent: proxyone-tun-gate\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(code, 204);
        let req = String::from_utf8(srv.await.unwrap()).unwrap();
        assert!(req.starts_with("GET / HTTP/1.1\r\n"));
    }

    #[tokio::test]
    async fn roundtrip_rejects_garbage_status_line() {
        let (client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            let _ = server.write_all(b"garbage\r\n\r\n").await;
        });
        let r = http_roundtrip(client, "GET / HTTP/1.1\r\nHost: a\r\n\r\n").await;
        assert!(r.is_err());
    }
}
