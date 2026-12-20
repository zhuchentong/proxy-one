//! tun2proxy 数据面嵌入（TUN 模式的转发内核）。
//!
//! `setup = false` 纯数据面：系统路由/DNS 由 [`super::tun_routes`] 管理，
//! 本模块只负责 tun2proxy 会话生命周期（tun-spike 判据 1 实证：SIGTERM
//! cancel → `干净退出，共 N 个会话`）。
//!
//! 数据面行为（spike 实证）：
//! - `dns = Virtual`：fake-IP 合成应答（池默认 198.18.0.0/15，AAAA 返回
//!   NODATA），真实解析发生在上游代理侧——域名语义完整进入引擎；
//! - 非 DNS 的 UDP 会话会被引擎以 0x07 拒绝（UDP ASSOCIATE 未实现），迫使
//!   QUIC 等回落 TCP；
//! - 日志经 `log` 门面桥进引擎日志环（全局单例桥，target 可随引擎重启换绑）。
//!
//! TUN 数据面仅 Linux；其余平台 `start` 返回 `Unsupported`。

/// 数据面启动规格。
#[derive(Debug, Clone)]
pub struct TunEmbedSpec {
    pub tun_name: String,
    /// 引擎 SOCKS5 入口 URL，如 `socks5://127.0.0.1:8888`。
    pub proxy_url: String,
    pub mtu: u16,
    pub fake_ip_pool: String,
    pub ipv6_enabled: bool,
}

/// 进程是否具备创建 TUN 设备 / 打标出站所需能力（`cap_net_admin`）。
///
/// 实测法：创建 UDP socket 尝试 `SO_MARK` setsockopt——`EPERM` 即缺能力。
/// 比 CapEff 位解析可靠（直接验证内核行为）。
pub fn has_cap_net_admin() -> bool {
    #[cfg(target_os = "linux")]
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return false;
        }
        let mark: libc::c_uint = 666;
        let rc = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_MARK,
            &mark as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
        );
        libc::close(fd);
        rc == 0
    }
    #[cfg(not(target_os = "linux"))]
    false
}

// ---------------- 日志桥（全局单例，target 可随引擎重启换绑） ----------------

static LOGGER_TARGET: std::sync::Mutex<Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
struct BridgeLogger;

#[cfg(target_os = "linux")]
impl log::Log for BridgeLogger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if let Some(f) = LOGGER_TARGET.lock().unwrap().as_ref() {
            f(&format!("[TUN] {}", record.args()));
        }
    }
    fn flush(&self) {}
}

fn set_log_target(logger: std::sync::Arc<dyn Fn(&str) + Send + Sync>) {
    *LOGGER_TARGET.lock().unwrap() = Some(logger);
}

#[cfg(target_os = "linux")]
fn ensure_log_bridge() {
    let _ = log::set_boxed_logger(Box::new(BridgeLogger));
    log::set_max_level(log::LevelFilter::Info);
}

// ---------------- 生命周期 ----------------

#[cfg(target_os = "linux")]
pub struct TunEmbedHandle {
    token: tun2proxy::CancellationToken,
    join: Option<tokio::task::JoinHandle<std::io::Result<usize>>>,
}

#[cfg(not(target_os = "linux"))]
pub struct TunEmbedHandle;

/// 启动 tun2proxy 数据面（spawn 到当前 runtime；调用方需持有返回的 handle
/// 以便 [`stop`]）。
///
/// # Errors
/// 代理地址解析失败；tun 设备创建失败（通常为缺 `cap_net_admin`，可用
/// [`has_cap_net_admin`] 预检）。
#[cfg(target_os = "linux")]
pub async fn start(
    spec: &TunEmbedSpec,
    logger: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) -> std::io::Result<TunEmbedHandle> {
    use std::str::FromStr;

    set_log_target(logger);
    ensure_log_bridge();

    let mut args = tun2proxy::Args::default();
    args.proxy = tun2proxy::ProxyParameters::try_from(spec.proxy_url.as_str()).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("TUN 代理地址解析失败: {e:?}"),
        )
    })?;
    args.dns = tun2proxy::ArgDns::Virtual;
    args.dns_addr = "8.8.8.8".parse().unwrap();
    args.tun = Some(spec.tun_name.clone());
    args.setup = false;
    args.ipv6_enabled = spec.ipv6_enabled;
    args.mtu = spec.mtu;
    args.virtual_dns_pool =
        tproxy_config::IpCidr::from_str(&spec.fake_ip_pool).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("TUN fake_ip_pool 非法: {e:?}"),
            )
        })?;
    args.verbosity = tun2proxy::LevelFilter::Info;

    let token = tun2proxy::CancellationToken::new();
    let run_token = token.clone();
    let run_spec = spec.clone();
    let join = tokio::spawn(async move {
        let n = tun2proxy::general_run_async(args, run_spec.mtu, false, run_token).await;
        if let Some(f) = LOGGER_TARGET.lock().unwrap().as_ref() {
            match &n {
                Ok(sessions) => f(&format!("TUN 数据面已停止（共 {sessions} 个会话）")),
                Err(e) => f(&format!("TUN 数据面错误退出: {e}")),
            }
        }
        n
    });
    Ok(TunEmbedHandle {
        token,
        join: Some(join),
    })
}

/// 停止数据面：先给存量连接 `drain_secs` 排水窗口，再 cancel 并等待退出，
/// 返回本次生命周期累计会话数。
#[cfg(target_os = "linux")]
pub async fn stop(h: TunEmbedHandle, drain_secs: u64) -> std::io::Result<usize> {
    if drain_secs > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(drain_secs)).await;
    }
    h.token.cancel();
    let Some(join) = h.join else {
        return Ok(0);
    };
    match join.await {
        Ok(n) => n,
        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::Other, e.to_string())),
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn start(
    _spec: &TunEmbedSpec,
    _logger: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) -> std::io::Result<TunEmbedHandle> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux",
    ))
}

#[cfg(not(target_os = "linux"))]
pub async fn stop(_h: TunEmbedHandle, _drain_secs: u64) -> std::io::Result<usize> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_probe_does_not_panic() {
        // 结果依环境而定（测试进程通常无 cap_net_admin），只验证探测安全
        let _ = has_cap_net_admin();
    }
}
