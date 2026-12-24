//! 热路径日志聚合：固定槽位按 1 秒窗口汇总，首条保留明细，窗口结束由 rates 输出摘要。

use std::sync::Mutex;
use std::time::Instant;

use super::state::{EngineCtx, LogLevel};

#[derive(Debug, Clone, Copy)]
#[repr(usize)]
pub enum LogCategory {
    Forward = 0,
    ProxyDown = 1,
    OriginUnreachable = 2,
    ConnectFail = 3,
    HandshakeTimeout = 4,
}

const CATEGORY_COUNT: usize = 5;

impl LogCategory {
    fn label(self) -> &'static str {
        match self {
            LogCategory::Forward => "转发",
            LogCategory::ProxyDown => "上游拨号失败",
            LogCategory::OriginUnreachable => "目标不可达",
            LogCategory::ConnectFail => "连接失败",
            LogCategory::HandshakeTimeout => "客户端握手超时",
        }
    }

    fn level(self) -> LogLevel {
        match self {
            LogCategory::Forward => LogLevel::Info,
            _ => LogLevel::Warn,
        }
    }
}

struct Slot {
    window_start: Instant,
    count: u64,
    last_detail: String,
    first_detail: Option<String>,
}

impl Slot {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            last_detail: String::new(),
            first_detail: None,
        }
    }
}

pub struct LogAggregator {
    slots: Mutex<[Slot; CATEGORY_COUNT]>,
}

impl LogAggregator {
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(std::array::from_fn(|_| Slot::new())),
        }
    }
}

impl Default for LogAggregator {
    fn default() -> Self {
        Self::new()
    }
}

/// 记录一条热路径日志：每个窗口的首条立即输出明细，后续仅计数并在窗口结束汇总。
pub fn record(ctx: &EngineCtx, category: LogCategory, detail: String) {
    let mut slots = match ctx.log_agg.slots.lock() {
        Ok(s) => s,
        Err(_) => return,
    };
    let slot = &mut slots[category as usize];
    if slot.window_start.elapsed() >= std::time::Duration::from_secs(1) {
        // 窗口已过期但 flush 尚未执行：先按旧窗口结账，避免跨窗口丢摘要。
        if slot.count > 1
            && let Some(first) = slot.first_detail.take()
        {
            let msg = format!(
                "{}：1s 内 {} 次；首条：{}；最近：{}",
                category.label(),
                slot.count,
                first,
                slot.last_detail
            );
            ctx.log(category.level(), msg);
        }
        slot.window_start = Instant::now();
        slot.count = 0;
        slot.last_detail.clear();
        slot.first_detail = None;
    }
    if slot.count == 0 {
        slot.first_detail = Some(detail.clone());
        ctx.log(category.level(), detail.clone());
    }
    slot.count = slot.count.saturating_add(1);
    slot.last_detail = detail;
}

/// 每秒由采样任务调用：对超过 1 条的窗口输出摘要并重置。
pub fn flush(ctx: &EngineCtx) {
    let mut slots = match ctx.log_agg.slots.lock() {
        Ok(s) => s,
        Err(_) => return,
    };
    for (idx, slot) in slots.iter_mut().enumerate() {
        if slot.window_start.elapsed() < std::time::Duration::from_secs(1) {
            continue;
        }
        if slot.count > 1
            && let Some(first) = slot.first_detail.take()
        {
            let category = match idx {
                0 => LogCategory::Forward,
                1 => LogCategory::ProxyDown,
                2 => LogCategory::OriginUnreachable,
                3 => LogCategory::ConnectFail,
                _ => LogCategory::HandshakeTimeout,
            };
            let msg = format!(
                "{}：1s 内 {} 次；首条：{}；最近：{}",
                category.label(),
                slot.count,
                first,
                slot.last_detail
            );
            ctx.log(category.level(), msg);
        }
        slot.window_start = Instant::now();
        slot.count = 0;
        slot.last_detail.clear();
        slot.first_detail = None;
    }
}
