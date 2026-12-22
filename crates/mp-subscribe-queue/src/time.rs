//! 队列各表的时间文本：UTC，截断到秒；同一格式的文本次序即时间次序。

use jiff::{SignedDuration, Timestamp, tz::TimeZone};

/// `isoformat(timespec="seconds")`。
#[must_use]
pub fn text(ts: Timestamp) -> String {
    ts.to_zoned_datetime(TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string()
}

/// 若干秒之后（负数为之前）；超出可表示范围时取原时刻。
#[must_use]
pub fn after(ts: Timestamp, seconds: i64) -> String {
    text(
        ts.checked_add(SignedDuration::from_secs(seconds))
            .unwrap_or(ts),
    )
}

/// 若干秒之后，保留小数再截断。
pub(crate) fn after_secs_f64(ts: Timestamp, seconds: f64) -> String {
    let later = SignedDuration::try_from_secs_f64(seconds)
        .ok()
        .and_then(|delay| ts.checked_add(delay).ok());
    text(later.unwrap_or(ts))
}
