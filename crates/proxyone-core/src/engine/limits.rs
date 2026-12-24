//! 入站连接治理：全生命周期连接许可与超限拒绝槽位。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 连接上限：许可从 accept 后持有到连接任务结束（含嗅探/认证/转发/UDP ASSOCIATE）。
pub struct ConnectionLimiter {
    permits: Option<Arc<Semaphore>>,
    reject_slots: Arc<Semaphore>,
    rejected: AtomicU64,
}

impl ConnectionLimiter {
    pub fn new(limit: usize) -> Self {
        Self {
            permits: (limit > 0).then(|| Arc::new(Semaphore::new(limit))),
            // 超限拒绝也需要读一点首字节，限制并发拒绝任务避免被拒绝风暴放大。
            reject_slots: Arc::new(Semaphore::new(16)),
            rejected: AtomicU64::new(0),
        }
    }

    /// 尝试获取一个连接许可。
    ///
    /// - `Ok(None)`：未设置上限；
    /// - `Ok(Some(permit))`：获得许可，Drop 自动释放；
    /// - `Err(())`：已达上限。
    pub fn try_acquire(&self) -> Result<Option<OwnedSemaphorePermit>, ()> {
        let Some(sem) = self.permits.as_ref() else {
            return Ok(None);
        };
        sem.clone().try_acquire_owned().map(Some).map_err(|_| ())
    }

    pub fn try_reject_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.reject_slots.clone().try_acquire_owned().ok()
    }

    pub fn record_rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
    }

    pub fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_limit_is_unlimited() {
        let limiter = ConnectionLimiter::new(0);
        assert!(matches!(limiter.try_acquire(), Ok(None)));
    }

    #[test]
    fn permits_are_released_on_drop() {
        let limiter = ConnectionLimiter::new(1);
        let permit = limiter.try_acquire().unwrap();
        assert!(permit.is_some());
        assert!(limiter.try_acquire().is_err());
        drop(permit);
        assert!(limiter.try_acquire().unwrap().is_some());
    }

    #[test]
    fn reject_slots_are_bounded() {
        let limiter = ConnectionLimiter::new(1);
        let mut slots = Vec::new();
        for _ in 0..16 {
            slots.push(limiter.try_reject_slot().expect("slot available"));
        }
        assert!(limiter.try_reject_slot().is_none());
        slots.pop();
        assert!(limiter.try_reject_slot().is_some());
    }
}
