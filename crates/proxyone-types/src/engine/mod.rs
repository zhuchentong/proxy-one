//! 引擎可观测状态的数据模型：快照、时间线与 CF 优选池状态。
//!
//! 仅含可序列化的纯数据，供 `proxyone-protocol` 直接引用；
//! 引擎运行时（`StateStore` / `EngineHandle` / `PoolRuntime`）在 `proxyone-core`。

pub mod cf;
pub mod state;

pub use cf::HostStatus;
pub use state::{
    CellKind, CheckSample, HealthStatus, LogEntry, LogLevel, Phase, Snapshot, TimelineCell,
    UpstreamState,
};
