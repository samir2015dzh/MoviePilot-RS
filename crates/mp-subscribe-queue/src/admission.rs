//! 同一订阅的搜索与匹配在进程内互斥（Python `SubscriptionExecutionAdmission`）。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// 单调时钟读数（秒）。
type Monotonic = Arc<dyn Fn() -> f64 + Send + Sync>;

struct Inner {
    clock: Monotonic,
    owners: Mutex<Owners>,
}

#[derive(Default)]
struct Owners {
    next_token: u64,
    held: HashMap<i64, u64>,
}

/// 执行准入：每个订阅同时只有一个持有者。
#[derive(Clone)]
pub struct ExecutionAdmission(Arc<Inner>);

impl fmt::Debug for ExecutionAdmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionAdmission").finish_non_exhaustive()
    }
}

impl Default for ExecutionAdmission {
    fn default() -> Self {
        let start = Instant::now();
        Self::with_clock(Arc::new(move || start.elapsed().as_secs_f64()))
    }
}

/// 一次订阅执行的所有权；丢弃时自动释放，执行被取消也不会一直占着订阅。
pub struct ExecutionLease {
    inner: Arc<Inner>,
    token: u64,
    /// 订阅
    pub subscription_id: i64,
    /// 操作类型：`search` 或 `match`
    pub operation: String,
    /// 协作截止时刻（单调时钟秒）
    pub expires_at: f64,
}

impl fmt::Debug for ExecutionLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionLease")
            .field("subscription_id", &self.subscription_id)
            .field("operation", &self.operation)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl ExecutionAdmission {
    /// 以指定的单调时钟创建。
    #[must_use]
    pub fn with_clock(clock: Monotonic) -> Self {
        Self(Arc::new(Inner {
            clock,
            owners: Mutex::default(),
        }))
    }

    /// 不等待地取得订阅的执行权；已有持有者时为 `None`，即使它已超过截止时间：执行者可能仍在提交下载。
    #[must_use]
    pub fn try_acquire(
        &self,
        subscription_id: i64,
        operation: &str,
        ttl_seconds: f64,
    ) -> Option<ExecutionLease> {
        let mut owners = self.0.owners.lock().unwrap_or_else(PoisonError::into_inner);
        if owners.held.contains_key(&subscription_id) {
            return None;
        }
        owners.next_token += 1;
        let token = owners.next_token;
        owners.held.insert(subscription_id, token);
        drop(owners);
        Some(ExecutionLease {
            inner: Arc::clone(&self.0),
            token,
            subscription_id,
            operation: operation.to_owned(),
            expires_at: (self.0.clock)() + ttl_seconds.max(1.0),
        })
    }
}

impl ExecutionLease {
    /// 提前释放；已经释放过时为 `false`。
    pub fn release(&self) -> bool {
        let mut owners = self
            .inner
            .owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if owners.held.get(&self.subscription_id) != Some(&self.token) {
            return false;
        }
        owners.held.remove(&self.subscription_id);
        true
    }

    /// 是否已超过协作截止时间。
    #[must_use]
    pub fn is_expired(&self) -> bool {
        (self.inner.clock)() >= self.expires_at
    }
}

impl Drop for ExecutionLease {
    fn drop(&mut self) {
        self.release();
    }
}
