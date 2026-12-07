//! 日志时钟：生产用系统本地时间，测试注入固定时刻。

use std::sync::{Mutex, PoisonError};

use jiff::ZonedDateTime;

/// 日志时间来源。返回带本地时区的时刻，时间戳与本地时间都从它推导。
pub trait Clock: Send + Sync + 'static {
    /// 当前时刻（本地时区）。
    fn now(&self) -> ZonedDateTime;
}

/// 系统时钟：与 Python `time.localtime` 一样遵循 `TZ` 与 `/etc/localtime`。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> ZonedDateTime {
        ZonedDateTime::now()
    }
}

/// 固定时钟：返回最近一次 [`FixedClock::set`] 的时刻，供测试逐字节比对。
#[derive(Debug)]
pub struct FixedClock(Mutex<ZonedDateTime>);

impl FixedClock {
    /// 以给定时刻创建。
    #[must_use]
    pub fn new(now: ZonedDateTime) -> Self {
        Self(Mutex::new(now))
    }

    /// 修改当前时刻。
    pub fn set(&self, now: ZonedDateTime) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = now;
    }
}

impl Clock for FixedClock {
    fn now(&self) -> ZonedDateTime {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
