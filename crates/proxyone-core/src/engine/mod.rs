//! 异步代理引擎。
//!
//! 数据通路：[`server`] 接收入站连接并按首字节嗅探协议（0x05 → SOCKS5，
//! 其余 → HTTP），[`http`]/[`socks5`] 解析出目标地址后交给 [`router`]，
//! 由 [`upstream`] 按配置拨号建立隧道；[`health`] 周期性经每个上游探测，
//! 驱动 UP/DOWN 状态的滞后切换。
//! SOCKS5 的 UDP ASSOCIATE 交给 [`udp_relay`]（TUN 数据面的 UDP 转发）。
//!
//! 与 GUI 的交互：[`state::StateStore`] 持有全部可观察状态（快照 + 日志），
//! [`handle::EngineHandle`] 负责后台线程与 runtime 的启停控制。

mod b64;
mod cf;
pub mod egress;
mod filelog;
mod handle;
mod health;
mod http;
mod limits;
mod log_agg;
mod rates;
mod router;
mod rules;
mod ruletest;
mod server;
mod socks5;
mod state;
mod stream;
// 仅 Linux 的 TUN 启用序列使用；其余平台不编译调用方
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod tun_gate;
mod tun_watch;
mod udp_relay;
mod upstream;
mod url;

pub use cf::HostStatus;
pub use handle::EngineHandle;
pub use router::{
    RoutePlan, RuleSet, has_upstream, plan_route, plan_route_with_set, plan_route_with_split,
    plan_route_with_upstreams,
};
pub use state::{
    CellKind, CheckSample, HealthStatus, LogEntry, LogLevel, Phase, Snapshot, TimelineCell,
    UpstreamState,
};
