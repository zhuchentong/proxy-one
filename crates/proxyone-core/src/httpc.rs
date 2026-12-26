//! 最小 HTTPS 客户端：手写 HTTP/1.1 + native-tls，支持经网关的 CONNECT 隧道。
//!
//! 自 update.rs 拆出的通用网络层，与 engine 的手写风格一致、无 C 构建依赖
//! （TLS 落到 schannel / openssl）：
//! - 直连：DNS → TCP（带连接超时）→ TLS；
//! - 经网关：对本机网关发 `CONNECT host:443` 建隧道后再 TLS，享受上游故障切换；
//! - [`get_follow`] 跟随最多 3 次 30x 重定向，按块回调下载进度。

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RW_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 64 * 1024 * 1024;

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 解码 HTTP/1.1 `Transfer-Encoding: chunked` 响应体。
///
/// 语法：`<hex>[;ext]\r\n<data>\r\n ... 0\r\n[trailers]\r\n`。
/// 仅接受以 CRLF 严格分隔的块；截断 / 非法长度都视为响应损坏。
fn decode_chunked(mut src: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = find(src, b"\r\n").ok_or_else(|| anyhow!("chunked 响应缺少块头 CRLF"))?;
        let line = std::str::from_utf8(&src[..line_end]).context("chunked 块头不是合法 UTF-8")?;
        let size_str = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("chunked 块长度非法：{size_str:?}"))?;
        src = &src[line_end + 2..];
        if size == 0 {
            // 末尾可选 trailer：逐行消费到空行；容忍服务器直接结束而不发结尾空行
            while !src.is_empty() {
                let p = find(src, b"\r\n").ok_or_else(|| anyhow!("chunked trailer 不完整"))?;
                if p == 0 {
                    return Ok(out);
                }
                src = &src[p + 2..];
            }
            return Ok(out);
        }
        let needed = size
            .checked_add(2)
            .ok_or_else(|| anyhow!("chunked 块长度过大"))?;
        if src.len() < needed {
            bail!("chunked 响应体不完整：缺少 {size} 字节块数据");
        }
        out.extend_from_slice(&src[..size]);
        if &src[size..needed] != b"\r\n" {
            bail!("chunked 块数据后缺少 CRLF");
        }
        src = &src[needed..];
    }
}

fn has_chunked_transfer_encoding(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|(k, _)| k == "transfer-encoding")
        .flat_map(|(_, v)| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("chunked"))
}

fn parse_https_url(url: &str) -> Result<(String, String)> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| anyhow!("仅支持 https URL：{url}"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() {
        bail!("URL 缺少主机：{url}");
    }
    Ok((host.to_string(), format!("/{path}")))
}

/// 经网关建立 CONNECT 隧道（下载请求走自身端口，与验证探针同款握手）
fn connect_via_gateway(
    gateway: &str,
    host: &str,
    connect_timeout: Duration,
    rw_timeout: Duration,
) -> Result<TcpStream> {
    let addr = gateway
        .to_socket_addrs()
        .with_context(|| format!("解析网关地址 {gateway} 失败"))?
        .next()
        .ok_or_else(|| anyhow!("网关地址为空：{gateway}"))?;
    let mut s = TcpStream::connect_timeout(&addr, connect_timeout)
        .with_context(|| format!("连接网关 {gateway} 失败"))?;
    s.set_read_timeout(Some(rw_timeout))?;
    s.set_write_timeout(Some(rw_timeout))?;
    let req = format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n");
    s.write_all(req.as_bytes())?;
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = s.read(&mut buf)?;
        if n == 0 {
            bail!("网关在 CONNECT 阶段关闭了连接");
        }
        head.extend_from_slice(&buf[..n]);
        if let Some(p) = find(&head, b"\r\n\r\n") {
            let line = String::from_utf8_lossy(&head[..p])
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            if !line.contains(" 200") {
                bail!("网关拒绝 CONNECT：{line}");
            }
            if head.len() > p + 4 {
                bail!("隧道内出现意外数据");
            }
            return Ok(s);
        }
        if head.len() > 16 * 1024 {
            bail!("CONNECT 响应头过大");
        }
    }
}

fn connect_direct(
    host: &str,
    connect_timeout: Duration,
    rw_timeout: Duration,
) -> Result<TcpStream> {
    let addr = (host, 443u16)
        .to_socket_addrs()
        .with_context(|| format!("DNS 解析失败：{host}"))?
        .next()
        .ok_or_else(|| anyhow!("DNS 解析为空：{host}"))?;
    let s = TcpStream::connect_timeout(&addr, connect_timeout)
        .with_context(|| format!("连接 {host} 失败"))?;
    s.set_read_timeout(Some(rw_timeout))?;
    s.set_write_timeout(Some(rw_timeout))?;
    Ok(s)
}

/// HTTP 响应：(状态码, 头部键值对（键已小写）, 响应体)
pub(crate) type Response = (u32, Vec<(String, String)>, Vec<u8>);

/// 最小 HTTPS GET：跟随最多 3 次 30x；progress 按读块刷新（每跳开始时清零）
pub fn get_follow(
    gateway: Option<&str>,
    url: &str,
    extra_headers: &str,
    progress: Option<&AtomicU64>,
) -> Result<Response> {
    get_follow_timeout(
        gateway,
        url,
        extra_headers,
        progress,
        CONNECT_TIMEOUT,
        RW_TIMEOUT,
    )
}

/// 单次 HTTPS GET：不跟随重定向，3xx 原样返回（调用方要读 `Location` 时用）。
pub(crate) fn get_no_follow(
    gateway: Option<&str>,
    url: &str,
    extra_headers: &str,
) -> Result<Response> {
    request_once(
        gateway,
        url,
        extra_headers,
        None,
        CONNECT_TIMEOUT,
        RW_TIMEOUT,
    )
}

/// 同 [`get_follow`]，但连接/读写超时由调用方指定（采集类短超时请求用）。
pub(crate) fn get_follow_timeout(
    gateway: Option<&str>,
    url: &str,
    extra_headers: &str,
    progress: Option<&AtomicU64>,
    connect_timeout: Duration,
    rw_timeout: Duration,
) -> Result<Response> {
    let mut url = url.to_string();
    for _ in 0..3 {
        let (status, headers, body) = request_once(
            gateway,
            &url,
            extra_headers,
            progress,
            connect_timeout,
            rw_timeout,
        )?;
        if (300..400).contains(&status) {
            url = headers
                .iter()
                .find(|(k, _)| k == "location")
                .map(|(_, v)| v.clone())
                .ok_or_else(|| anyhow!("重定向缺少 Location"))?;
            continue;
        }
        return Ok((status, headers, body));
    }
    bail!("重定向次数过多")
}

/// 发起一次请求并完整读回响应：头部 + 解码后的响应体。
fn request_once(
    gateway: Option<&str>,
    url: &str,
    extra_headers: &str,
    progress: Option<&AtomicU64>,
    connect_timeout: Duration,
    rw_timeout: Duration,
) -> Result<Response> {
    let (host, path) = parse_https_url(url)?;
    let tcp = match gateway {
        Some(g) => connect_via_gateway(g, &host, connect_timeout, rw_timeout)?,
        None => connect_direct(&host, connect_timeout, rw_timeout)?,
    };
    let conn = native_tls::TlsConnector::builder()
        .build()
        .context("构建 TLS 连接器失败")?;
    let mut tls = conn
        .connect(&host, tcp)
        .with_context(|| format!("TLS 握手失败：{host}"))?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: proxyone/{}\r\n{extra_headers}Connection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    tls.write_all(req.as_bytes())?;
    if let Some(p) = progress {
        p.store(0, Ordering::Relaxed);
    }
    let mut resp = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if let Some(p) = progress {
                    p.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            Err(e) => return Err(anyhow!(e)).context("读取响应失败"),
        }
        if resp.len() > MAX_BODY {
            bail!("响应超过大小上限");
        }
    }
    drop(tls);
    let hp = find(&resp, b"\r\n\r\n").ok_or_else(|| anyhow!("响应缺少头部结束标记"))?;
    let head = String::from_utf8_lossy(&resp[..hp]);
    let status: u32 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let raw = &resp[hp + 4..];
    let body = if has_chunked_transfer_encoding(&headers) {
        decode_chunked(raw)?
    } else {
        // 有 Content-Length 时按其截断 / 校验不完整响应；无则读到 EOF
        if let Some(cl) = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        {
            if raw.len() < cl {
                bail!("响应不完整：{}/{} 字节", raw.len(), cl);
            }
            raw[..cl].to_vec()
        } else {
            raw.to_vec()
        }
    };
    Ok((status, headers, body))
}

#[cfg(test)]
mod tests {
    use super::{decode_chunked, has_chunked_transfer_encoding, parse_https_url};

    #[test]
    fn https_url_splits_host_and_path() {
        let (host, path) =
            parse_https_url("https://api.github.com/repos/a/b/releases/latest").unwrap();
        assert_eq!(host, "api.github.com");
        assert_eq!(path, "/repos/a/b/releases/latest");

        // 无路径 → 根路径；多余端口/凭证保留在 host 中交由连接层处理
        let (host, path) = parse_https_url("https://example.com").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(path, "/");

        assert!(parse_https_url("http://example.com/").is_err());
        assert!(parse_https_url("https:///path-only").is_err());
    }

    #[test]
    fn chunked_body_decodes_single_and_multiple_chunks() {
        // GitHub 偶发以 chunked 返回 JSON，首块长度多为 0x5xxx（形如 5bd4\r\n{...}）
        let json = r#"{"tag_name":"v0.4.1","assets":[]}"#;
        let mut wire = format!("{:x}\r\n", json.len());
        wire.push_str(json);
        wire.push_str("\r\n0\r\n\r\n");
        assert_eq!(decode_chunked(wire.as_bytes()).unwrap(), json.as_bytes());

        let multi = b"5\r\nhello\r\n7;ext=1\r\n, world\r\n0\r\nX-Trailer: y\r\n\r\n";
        assert_eq!(decode_chunked(multi).unwrap(), b"hello, world");
        assert_eq!(
            decode_chunked(b"A\r\n0123456789\r\n0\r\n\r\n").unwrap(),
            b"0123456789"
        );
    }

    #[test]
    fn chunked_body_rejects_malformed_input() {
        assert!(decode_chunked(b"5\r\nabc").is_err()); // 数据不足
        assert!(decode_chunked(b"5\r\nabcdeXX").is_err()); // 块后缺少 CRLF
        assert!(decode_chunked(b"zz\r\n").is_err()); // 非法长度
        assert!(decode_chunked(b"5").is_err()); // 缺少块头 CRLF
    }

    #[test]
    fn detects_chunked_transfer_encoding_header() {
        let hdr = |v: &str| vec![("transfer-encoding".to_string(), v.to_string())];
        assert!(has_chunked_transfer_encoding(&hdr("chunked")));
        assert!(has_chunked_transfer_encoding(&hdr("Chunked")));
        assert!(has_chunked_transfer_encoding(&hdr("gzip, chunked")));
        assert!(!has_chunked_transfer_encoding(&hdr("gzip")));
        assert!(!has_chunked_transfer_encoding(&[]));
    }
}
