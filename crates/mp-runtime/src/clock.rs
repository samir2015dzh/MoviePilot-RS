//! 运行时时钟：生产用系统时间，测试注入可控时刻。

use std::sync::{Mutex, PoisonError};

use jiff::{SignedDuration, Timestamp, tz::TimeZone};

/// 时间来源。调度、Outbox 与进度时间都从这里取，测试可以换成 [`ManualClock`]。
pub trait Clock: Send + Sync + 'static {
    /// 当前时刻。
    fn now(&self) -> Timestamp;
}

/// 系统时钟。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

/// 手动时钟：只在调用 [`ManualClock::set`]、[`ManualClock::advance`] 时变化。
#[derive(Debug)]
pub struct ManualClock(Mutex<Timestamp>);

impl ManualClock {
    /// 以给定时刻创建。
    #[must_use]
    pub fn new(now: Timestamp) -> Self {
        Self(Mutex::new(now))
    }

    /// 设置当前时刻。
    pub fn set(&self, now: Timestamp) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = now;
    }

    /// 前进一段时间。
    pub fn advance(&self, duration: SignedDuration) {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *now = now.checked_add(duration).unwrap_or(*now);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 截断到微秒（Python `datetime` 的精度），保证时间文本与比较结果和 Python 版一致。
#[must_use]
pub fn truncate_micros(ts: Timestamp) -> Timestamp {
    let nanos = ts.as_nanosecond();
    Timestamp::from_nanosecond(nanos - nanos.rem_euclid(1000)).unwrap_or(ts)
}

/// Python `datetime.now().strftime("%Y-%m-%d %H:%M:%S")`：进程本地时区（`TZ`、`/etc/localtime`）。
#[must_use]
pub fn format_local(ts: Timestamp) -> String {
    ts.to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// Python 带时区 UTC `datetime.isoformat()`：微秒为零时省略小数部分，偏移写成 `+00:00`。
#[must_use]
pub fn utc_isoformat(ts: Timestamp) -> String {
    let ts = truncate_micros(ts);
    let dt = ts.to_zoned_datetime(TimeZone::UTC);
    // 从日历时间取：1970 年以前 `Timestamp` 的小数部分是负数。
    let micros = dt.subsec_nanosecond() / 1000;
    if micros == 0 {
        format!("{}+00:00", dt.strftime("%Y-%m-%dT%H:%M:%S"))
    } else {
        format!("{}.{micros:06}+00:00", dt.strftime("%Y-%m-%dT%H:%M:%S"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_isoformat_matches_python() {
        let ts: Timestamp = "2026-12-07T01:02:03Z".parse().unwrap();
        assert_eq!(utc_isoformat(ts), "2026-12-07T01:02:03+00:00");
        let ts: Timestamp = "2026-12-07T01:02:03.000120999Z".parse().unwrap();
        assert_eq!(utc_isoformat(ts), "2026-12-07T01:02:03.000120+00:00");
        let ts: Timestamp = "0931-10-23T19:30:00.25Z".parse().unwrap();
        assert_eq!(utc_isoformat(ts), "0931-10-23T19:30:00.250000+00:00");
    }

    #[test]
    fn manual_clock_advances() {
        let clock = ManualClock::new(Timestamp::UNIX_EPOCH);
        clock.advance(SignedDuration::from_secs(5));
        assert_eq!(clock.now().as_second(), 5);
    }
}
