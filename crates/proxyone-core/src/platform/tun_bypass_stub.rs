//! 非 Linux 平台：旁路表自动同步仅 Linux 生效，这里提供空实现保持接线可编译。
//!
//! Windows 本期保持既有行为：`bypass_cidrs` 仅 `/32`、启动时装入 main 表并由
//! `OwnedBypass` 账本管理；CIDR 网段与 main 路由复制列为后续独立任务。

use std::sync::Arc;

use tokio::sync::watch;

use crate::platform::tun_exempt::LogSink;
use crate::platform::tun_routes_spec::TunRouteSpec;

pub struct BypassWatcher;

impl BypassWatcher {
    pub fn new(_spec: &TunRouteSpec, _logger: LogSink) -> Self {
        Self
    }

    pub async fn run(self: Arc<Self>, _stop: watch::Receiver<bool>) {}

    pub async fn teardown(&self) {}
}
