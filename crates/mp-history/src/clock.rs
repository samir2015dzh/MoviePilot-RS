//! 历史与整理任务使用的时间文本。
//!
//! 表中的时间列都是字符串：历史 `date`、任务 `updated_at` 是宿主本地时间
//! `%Y-%m-%d %H:%M:%S`；租约时间是固定宽度的 UTC `%Y-%m-%d %H:%M:%S.%f`，按字典序比较；
//! AI 队列时间是固定宽度的 UTC ISO 文本（总带六位微秒）；外部登记审计时间是 Python
//! `datetime.now(timezone.utc).isoformat()`（微秒为零时省略小数）。

use std::sync::Arc;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_runtime::clock::{Clock, SystemClock, truncate_micros, utc_isoformat};

/// 时刻来源与宿主本地时区。生产用系统时钟与系统时区（`TZ`），测试和契约回放注入固定值。
#[derive(Clone)]
pub struct HistoryClock {
    clock: Arc<dyn Clock>,
    tz: TimeZone,
}

impl std::fmt::Debug for HistoryClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryClock")
            .field("tz", &self.tz)
            .finish_non_exhaustive()
    }
}

impl Default for HistoryClock {
    fn default() -> Self {
        Self::system()
    }
}

impl HistoryClock {
    /// 系统时钟与系统时区。
    #[must_use]
    pub fn system() -> Self {
        Self::new(Arc::new(SystemClock), TimeZone::system())
    }

    /// 指定时刻来源与本地时区。
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, tz: TimeZone) -> Self {
        Self { clock, tz }
    }

    /// 当前时刻（截断到微秒，与 Python `datetime` 精度一致）。
    #[must_use]
    pub fn now(&self) -> Timestamp {
        truncate_micros(self.clock.now())
    }

    /// 宿主本地时区。
    #[must_use]
    pub fn tz(&self) -> &TimeZone {
        &self.tz
    }

    /// `time.strftime("%Y-%m-%d %H:%M:%S", time.localtime())`。
    #[must_use]
    pub fn local_text(&self) -> String {
        local_text_at(self.now(), &self.tz)
    }

    /// 租约比较用的固定宽度 UTC 时间（`%Y-%m-%d %H:%M:%S.%f`）。
    #[must_use]
    pub fn lease_text(&self) -> String {
        lease_text_at(self.now())
    }

    /// AI 队列的固定宽度 UTC ISO 时间（`isoformat(timespec="microseconds")`）。
    #[must_use]
    pub fn queue_text(&self) -> String {
        queue_text_at(self.now())
    }

    /// `datetime.now(timezone.utc).isoformat()`。
    #[must_use]
    pub fn utc_isoformat(&self) -> String {
        utc_isoformat(self.now())
    }
}

/// 指定时刻的本地时间文本。
#[must_use]
pub fn local_text_at(ts: Timestamp, tz: &TimeZone) -> String {
    ts.to_zoned_datetime(tz.clone())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// 指定时刻的租约时间文本。
#[must_use]
pub fn lease_text_at(ts: Timestamp) -> String {
    let ts = truncate_micros(ts);
    let dt = ts.to_zoned_datetime(TimeZone::UTC);
    format!(
        "{}.{:06}",
        dt.strftime("%Y-%m-%d %H:%M:%S"),
        ts.subsec_microsecond()
    )
}

/// 指定时刻的 AI 队列时间文本。
#[must_use]
pub fn queue_text_at(ts: Timestamp) -> String {
    let ts = truncate_micros(ts);
    let dt = ts.to_zoned_datetime(TimeZone::UTC);
    format!(
        "{}.{:06}+00:00",
        dt.strftime("%Y-%m-%dT%H:%M:%S"),
        ts.subsec_microsecond()
    )
}

/// 时刻加上若干秒（溢出时保持原值）。
#[must_use]
pub fn add_seconds(ts: Timestamp, seconds: i64) -> Timestamp {
    ts.checked_add(SignedDuration::from_secs(seconds))
        .unwrap_or(ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_python() {
        let ts: Timestamp = "2026-01-02T03:04:05.000007Z".parse().unwrap();
        assert_eq!(lease_text_at(ts), "2026-01-02 03:04:05.000007");
        assert_eq!(queue_text_at(ts), "2026-01-02T03:04:05.000007+00:00");
        let tz = TimeZone::get("Asia/Shanghai").unwrap();
        assert_eq!(local_text_at(ts, &tz), "2026-01-02 11:04:05");
        let whole: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
        assert_eq!(queue_text_at(whole), "2026-01-02T03:04:05.000000+00:00");
    }
}
