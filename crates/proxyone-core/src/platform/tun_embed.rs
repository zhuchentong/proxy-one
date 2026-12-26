//! tun2proxy 数据面嵌入（TUN 模式的转发内核）。
//!
//! `setup = false` 纯数据面：系统路由/DNS 由 [`super::tun_routes`] 管理，
//! 本模块只负责 tun2proxy 会话生命周期（spike 判据 1 实证：SIGTERM
//! cancel → `干净退出，共 N 个会话`）。
//!
//! 数据面行为（spike 实证）：
//! - `dns = Virtual`：fake-IP 合成应答（池默认 198.18.0.0/15，AAAA 返回
//!   NODATA），真实解析发生在上游代理侧——域名语义完整进入引擎；
//! - 非 DNS 的 UDP 会话经引擎 SOCKS5 入口的 UDP ASSOCIATE 走
//!   `engine::udp_relay`（`tun.udp_enabled = false` 时回归旧行为：以 0x07 拒绝，
//!   迫使 QUIC 等回落 TCP）；
//! - 日志经 `log` 门面桥进引擎日志环（全局单例桥，target 可随引擎重启换绑）。
//!
//! TUN 数据面支持 Linux 与 Windows（Windows 后端为 wintun；数据面接口两平台
//! 一致——适配器名 + SOCKS5 入口 + fake-IP，路由/DNS/豁免由各平台模块管理）。

/// 数据面启动规格。
#[derive(Debug, Clone)]
pub struct TunEmbedSpec {
    pub tun_name: String,
    /// 引擎 SOCKS5 入口 URL，如 `socks5://127.0.0.1:8888`。
    pub proxy_url: String,
    pub mtu: u16,
    pub fake_ip_pool: String,
    pub ipv6_enabled: bool,
    /// tun2proxy 会话上限（TCP/UDP 共享）。
    pub max_sessions: usize,
    /// tun2proxy TCP 会话空闲超时（秒）。
    pub tcp_timeout_secs: u64,
    /// tun2proxy UDP 会话空闲超时（秒）。
    pub udp_timeout_secs: u64,
    /// 是否允许真实单播 IPv4 ICMP 直连转发（仅 Linux 生效）。
    pub icmp_forward: bool,
    /// Linux 直连 ICMP socket 的 SO_MARK（0 表示不直连）。
    pub icmp_mark: u32,
}

/// 进程是否具备创建 TUN 设备 / 改路由所需能力。
///
/// - Linux：实测法——创建 UDP socket 尝试 `SO_MARK` setsockopt——`EPERM` 即缺
///   `cap_net_admin`。比 CapEff 位解析可靠（直接验证内核行为）。
/// - Windows：等价能力是「管理员令牌」（wintun 建适配器与改路由都要求提升），
///   经 `TokenElevation` 查询。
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
    #[cfg(target_os = "windows")]
    {
        is_elevated()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// 当前进程令牌是否已提升（管理员）。TUN 权限在 Windows 上没有 setcap 等价物，
/// 判定与授予都归结为「是否以管理员运行」。
#[cfg(target_os = "windows")]
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut ret = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

// ---------------- 日志桥（全局单例，target 可随引擎重启换绑） ----------------

/// 引擎日志环的写入端（`&str` 一行）。
type LogSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

static LOGGER_TARGET: std::sync::Mutex<Option<LogSink>> = std::sync::Mutex::new(None);

#[cfg(any(target_os = "linux", target_os = "windows"))]
struct BridgeLogger;

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn should_bridge_message(msg: &str) -> bool {
    // general_run_async 不使用 args.verbosity；逐会话生命周期日志在桥接层过滤。
    if msg.starts_with("Beginning ") || msg.starts_with("Ending ") {
        return false;
    }
    // ICMP 等非 TCP/UDP 传输、无法解析的网络包会被 tun2proxy 记录 INFO 后丢弃；
    // 它们不参与代理转发，不外溢成引擎日志噪声。
    if msg.starts_with("#0 unhandled transport") || msg.starts_with("#0 unknown transport") {
        return false;
    }
    true
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl log::Log for BridgeLogger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let text = record.args().to_string();
        if !should_bridge_message(&text) {
            return;
        }
        if let Some(f) = LOGGER_TARGET.lock().unwrap().as_ref() {
            f(&format!("[TUN] {text}"));
        }
    }
    fn flush(&self) {}
}

fn set_log_target(logger: std::sync::Arc<dyn Fn(&str) + Send + Sync>) {
    *LOGGER_TARGET.lock().unwrap() = Some(logger);
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn ensure_log_bridge() {
    let _ = log::set_boxed_logger(Box::new(BridgeLogger));
    log::set_max_level(log::LevelFilter::Info);
}

// ---------------- 生命周期 ----------------

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub struct TunEmbedHandle {
    token: tun2proxy::CancellationToken,
    join: Option<tokio::task::JoinHandle<std::io::Result<usize>>>,
    /// 数据面退出标记：运行期为 `None`，任务结束时置为带原因的 `Some`
    /// （正常停止也会置位，是否「意外」由调用方结合是否发起过停止判断）。
    exit: tokio::sync::watch::Receiver<Option<String>>,
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct TunEmbedHandle;

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl TunEmbedHandle {
    /// 数据面是否已退出；已退出时返回原因文本。
    pub fn exited(&self) -> Option<String> {
        self.exit.borrow().clone()
    }

    /// 订阅数据面退出（`None` = 运行中）。
    pub fn exit_watcher(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.exit.clone()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl TunEmbedHandle {
    pub fn exited(&self) -> Option<String> {
        None
    }

    pub fn exit_watcher(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        tokio::sync::watch::channel(None).1
    }
}

/// 数据面在启用过程中自行退出（典型：新建的适配器刚起来就被系统重新配置，
/// 读包返回 EOF）。
///
/// 这类退出与配置无关、重建一次即可恢复，所以单独成类型：启用序列据此回滚
/// 重试，而不是把一次系统侧的竞态报成「TUN 启用失败」。
#[derive(Debug, thiserror::Error)]
#[error("数据面在启用过程中退出（{0}）")]
pub struct DataPlaneExited(pub String);

/// 错误是否为「数据面在启用过程中自行退出」（可重试）。
pub fn is_data_plane_exit(e: &std::io::Error) -> bool {
    e.get_ref()
        .is_some_and(|inner| inner.downcast_ref::<DataPlaneExited>().is_some())
}

/// 等数据面稳定到 `deadline`：期间退出立即返回原因，撑到截止时刻返回 `None`。
///
/// `deadline` 已过则只看一眼当前状态，不再等待（启用序列的前序步骤已耗尽窗口时
/// 零开销）。
pub async fn settle(
    exit: &tokio::sync::watch::Receiver<Option<String>>,
    deadline: std::time::Instant,
) -> Option<String> {
    loop {
        if let Some(reason) = exit.borrow().clone() {
            return Some(reason);
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let mut changed = exit.clone();
        match tokio::time::timeout(deadline - now, changed.changed()).await {
            // 超时或状态变化：回到循环头按当前状态判定（截止时刻的最后一眼也在那里）
            Err(_) | Ok(Ok(())) => {}
            // 任务没留下退出信息就结束了（panic 等）：changed() 此后会立刻连续返回
            // 错误，必须在这里收口而不是回到循环头
            Ok(Err(_sender_dropped)) => {
                return Some(
                    exit.borrow()
                        .clone()
                        .unwrap_or_else(|| "任务异常结束".to_string()),
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn build_args(spec: &TunEmbedSpec) -> std::io::Result<tun2proxy::Args> {
    use std::str::FromStr;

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
    args.virtual_dns_pool = tproxy_config::IpCidr::from_str(&spec.fake_ip_pool).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("TUN fake_ip_pool 非法: {e:?}"),
        )
    })?;
    args.max_sessions = spec.max_sessions;
    args.tcp_timeout = spec.tcp_timeout_secs;
    args.udp_timeout = spec.udp_timeout_secs;
    // general_run_async 不使用 verbosity；桥接层负责过滤逐会话日志。
    args.verbosity = tun2proxy::LevelFilter::Info;
    Ok(args)
}

/// 启动 tun2proxy 数据面（spawn 到当前 runtime；调用方需持有返回的 handle
/// 以便 [`stop`]）。
///
/// # Errors
/// 代理地址解析失败；tun 设备创建失败（通常为缺 `cap_net_admin`，可用
/// [`has_cap_net_admin`] 预检）。
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub async fn start(
    spec: &TunEmbedSpec,
    logger: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) -> std::io::Result<TunEmbedHandle> {
    set_log_target(logger);
    ensure_log_bridge();

    let args = build_args(spec)?;

    let token = tun2proxy::CancellationToken::new();
    let run_token = token.clone();
    let run_spec = spec.clone();
    let (exit_tx, exit_rx) = tokio::sync::watch::channel(None);
    let join = tokio::spawn(async move {
        let n = tun2proxy::general_run_async_with_icmp(
            args,
            run_spec.mtu,
            false,
            run_token,
            tun2proxy::IcmpOptions {
                forward: run_spec.icmp_forward && cfg!(target_os = "linux"),
                egress_mark: if cfg!(target_os = "linux") {
                    run_spec.icmp_mark
                } else {
                    0
                },
            },
        )
        .await;
        let exit = match &n {
            Ok(sessions) => format!("数据面已停止（共 {sessions} 个会话）"),
            Err(e) => format!("数据面错误退出: {e}"),
        };
        if let Some(f) = LOGGER_TARGET.lock().unwrap().as_ref() {
            f(&format!("TUN {exit}"));
        }
        let _ = exit_tx.send(Some(exit));
        n
    });
    Ok(TunEmbedHandle {
        token,
        join: Some(join),
        exit: exit_rx,
    })
}

/// 停止数据面：先给存量连接 `drain_secs` 排水窗口，再 cancel 并等待退出，
/// 返回本次生命周期累计会话数。
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub async fn stop(h: TunEmbedHandle, drain_secs: u64) -> std::io::Result<usize> {
    // 停止之前数据面就已退出：结果已在退出处报告（运行期由退出监视回滚，启用期
    // 走重试），这里只回收任务，不把同一次失败再报成「停止异常」
    let pre_exited = h.exited().is_some();
    if drain_secs > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(drain_secs)).await;
    }
    h.token.cancel();
    let Some(join) = h.join else {
        return Ok(0);
    };
    match join.await {
        Ok(n) => n,
        Err(_) if pre_exited => Ok(0),
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub async fn start(
    _spec: &TunEmbedSpec,
    _logger: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) -> std::io::Result<TunEmbedHandle> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "TUN 仅支持 Linux",
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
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

    #[test]
    fn data_plane_exit_is_recognisable_through_io_error() {
        let e = std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            DataPlaneExited("数据面错误退出: Accept Error".into()),
        );
        assert!(is_data_plane_exit(&e));
        assert!(e.to_string().contains("Accept Error"));
        // 同一段文字的普通错误不算：只有带类型的才是「启用过程中退出」
        assert!(!is_data_plane_exit(&std::io::Error::other(
            "数据面在启用过程中退出（Accept Error）"
        )));
    }

    #[tokio::test]
    async fn settle_returns_the_reason_when_the_data_plane_exits_early() {
        let (tx, rx) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _ = tx.send(Some("数据面错误退出: Accept Error".into()));
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(
            settle(&rx, deadline).await.as_deref(),
            Some("数据面错误退出: Accept Error")
        );
    }

    #[tokio::test]
    async fn settle_waits_out_the_window_when_the_data_plane_survives() {
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let started = std::time::Instant::now();
        let window = std::time::Duration::from_millis(60);
        assert_eq!(settle(&rx, started + window).await, None);
        assert!(started.elapsed() >= window);
    }

    #[tokio::test]
    async fn settle_does_not_wait_when_the_window_already_elapsed() {
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let before = std::time::Instant::now();
        assert_eq!(settle(&rx, before).await, None);
        assert!(before.elapsed() < std::time::Duration::from_millis(50));
    }

    #[tokio::test]
    async fn settle_treats_a_vanished_sender_as_an_exit() {
        let (tx, rx) = tokio::sync::watch::channel(None);
        // 任务 panic：没留下退出信息，发送端直接消失
        drop(tx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(settle(&rx, deadline).await.as_deref(), Some("任务异常结束"));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn build_args_maps_session_and_timeout_limits() {
        let spec = TunEmbedSpec {
            tun_name: "proxyone".into(),
            proxy_url: "socks5://127.0.0.1:8888".into(),
            mtu: 1400,
            fake_ip_pool: "198.18.0.0/15".into(),
            ipv6_enabled: false,
            max_sessions: 512,
            tcp_timeout_secs: 120,
            udp_timeout_secs: 45,
            icmp_forward: false,
            icmp_mark: 0,
        };
        let args = build_args(&spec).unwrap();
        assert_eq!(args.max_sessions, 512);
        assert_eq!(args.tcp_timeout, 120);
        assert_eq!(args.udp_timeout, 45);
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn bridge_filters_per_session_lifecycle_logs() {
        assert!(!should_bridge_message("Beginning TCP 1.2.3.4:443"));
        assert!(!should_bridge_message("Ending TCP 1.2.3.4:443"));
        assert!(should_bridge_message("TUN data plane started"));
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn bridge_filters_unhandled_packet_noise() {
        assert!(!should_bridge_message(
            "#0 unhandled transport - Ip Protocol 1 (ICMP - Internet Control Message), length 155"
        ));
        assert!(!should_bridge_message("#0 unknown transport - 64 bytes"));
        assert!(should_bridge_message(
            "Failed to create UDP connection: timed out"
        ));
    }
}
