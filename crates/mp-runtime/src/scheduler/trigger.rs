//! 触发器：间隔、cron、单次（APScheduler `IntervalTrigger`、`CronTrigger`、`DateTrigger`）。

use std::fmt;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

use super::cron::CronTrigger;

/// 间隔触发器（APScheduler `IntervalTrigger`，不支持 `end_date`/`jitter`）。
///
/// 起点默认为创建时刻加一个间隔；之后每次在上一次计划时间上加间隔（错过的轮次由调度器合并）。
/// 间隔为零时按 1 秒处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntervalTrigger {
    /// 间隔（微秒）。
    pub interval_micros: i64,
    /// 起点。
    pub start_date: Timestamp,
}

impl IntervalTrigger {
    /// 以创建时刻 `now` 构造：起点为 `now + interval`。
    #[must_use]
    pub fn new(interval: SignedDuration, now: Timestamp) -> Self {
        let mut micros = i64::try_from(interval.as_micros()).unwrap_or(i64::MAX);
        if micros <= 0 {
            micros = 1_000_000;
        }
        Self {
            interval_micros: micros,
            start_date: now
                .checked_add(SignedDuration::from_micros(micros))
                .unwrap_or(Timestamp::MAX),
        }
    }

    /// 下一次触发时间。
    #[must_use]
    pub fn next_fire_time(&self, previous: Option<Timestamp>, now: Timestamp) -> Option<Timestamp> {
        let next = match previous {
            Some(previous) => previous
                .as_microsecond()
                .checked_add(self.interval_micros)?,
            None if self.start_date > now => self.start_date.as_microsecond(),
            None => {
                let diff = now.as_microsecond() - self.start_date.as_microsecond();
                let n = diff.div_euclid(self.interval_micros)
                    + i64::from(diff.rem_euclid(self.interval_micros) != 0);
                self.start_date.as_microsecond() + self.interval_micros * n
            }
        };
        Timestamp::from_microsecond(next).ok()
    }
}

/// 调度触发器。
#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    /// 固定间隔。
    Interval(IntervalTrigger),
    /// cron 表达式。
    Cron(CronTrigger),
    /// 单次：到期执行一次后移除。
    Date(Timestamp),
}

impl Trigger {
    /// 以 `now` 为创建时刻的间隔触发器。
    #[must_use]
    pub fn interval(interval: SignedDuration, now: Timestamp) -> Self {
        Self::Interval(IntervalTrigger::new(interval, now))
    }

    /// 下一次触发时间（APScheduler `get_next_fire_time(previous, now)`）。
    #[must_use]
    pub fn next_fire_time(&self, previous: Option<Timestamp>, now: Timestamp) -> Option<Timestamp> {
        match self {
            Self::Interval(t) => t.next_fire_time(previous, now),
            Self::Cron(t) => t.next_fire_time(previous, now),
            Self::Date(run_date) => previous.is_none().then_some(*run_date),
        }
    }

    /// 用于日志显示的时区（单次触发器按 UTC）。
    #[must_use]
    pub fn timezone(&self) -> TimeZone {
        match self {
            Self::Cron(t) => t.timezone().clone(),
            _ => TimeZone::UTC,
        }
    }
}

impl fmt::Display for Trigger {
    /// 与 `APScheduler` `str(trigger)` 近似：`interval[0:05:00]`、`cron[...]`、`date[...]`。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interval(t) => {
                let secs = t.interval_micros / 1_000_000;
                let (days, rest) = (secs / 86_400, secs % 86_400);
                let body = format!("{}:{:02}:{:02}", rest / 3600, rest % 3600 / 60, rest % 60);
                match days {
                    0 => write!(f, "interval[{body}]"),
                    1 => write!(f, "interval[1 day, {body}]"),
                    d => write!(f, "interval[{d} days, {body}]"),
                }
            }
            Self::Cron(t) => t.fmt(f),
            Self::Date(ts) => write!(f, "date[{}]", ts.strftime("%Y-%m-%d %H:%M:%S UTC")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_sequence() {
        let now: Timestamp = "2026-12-07T00:00:00Z".parse().unwrap();
        let t = Trigger::interval(SignedDuration::from_mins(5), now);
        let first = t.next_fire_time(None, now).unwrap();
        assert_eq!(first, "2026-12-07T00:05:00Z".parse().unwrap());
        let later: Timestamp = "2026-12-07T00:12:00Z".parse().unwrap();
        assert_eq!(
            t.next_fire_time(None, later).unwrap(),
            "2026-12-07T00:15:00Z".parse().unwrap()
        );
        assert_eq!(
            t.next_fire_time(Some(first), later).unwrap(),
            "2026-12-07T00:10:00Z".parse().unwrap()
        );
        assert_eq!(t.to_string(), "interval[0:05:00]");
    }
}
