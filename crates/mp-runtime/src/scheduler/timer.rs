//! 调度表达式工具（Python `app/runtime/scheduling.py` 的 `TimerUtils`）。
//!
//! 只移植调度器与后续工单需要的部分：单次/cron 触发配置的校验与规范化、构建触发器、
//! 计算下一次执行时间，以及仪表盘“下次运行”的时间差文本。随机定时器等业务工具留给业务工单。

use std::fmt::Write as _;

use jiff::civil::{Date, DateTime, ISOWeekDate, Time, Weekday};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};

use super::cron::CronTrigger;
use super::trigger::Trigger;

/// `trigger_type` 不合法。
pub const ERR_TRIGGER_TYPE: &str = "trigger_type 仅支持 date 或 cron";
/// `trigger` 为空。
pub const ERR_TRIGGER_EMPTY: &str = "trigger 不能为空";
/// cron 段数不是五段。
pub const ERR_CRON_FIELDS: &str = "cron 必须是标准五段表达式：分 时 日 月 周";
/// 单次时间不是 ISO 8601。
pub const ERR_DATE_FORMAT: &str = "date 时间必须使用 ISO 8601 格式，例如 2026-07-19 20:30:00";
/// 单次时间不在未来。
pub const ERR_DATE_PAST: &str = "单次任务的触发时间必须晚于当前时间";

/// 触发类型（Python `TimerUtils.SCHEDULE_TRIGGER_TYPES`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleTriggerType {
    /// 单次。
    Date,
    /// 五段 cron。
    Cron,
}

impl ScheduleTriggerType {
    /// 文本值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Cron => "cron",
        }
    }
}

/// 校验并规范化单次时间或五段 cron 表达式（Python `normalize_schedule_trigger`）。
///
/// 返回规范化后的类型与值：cron 合并多余空白，单次时间换算到 `tz` 后输出
/// `isoformat(timespec="seconds")`。`now` 仅在 `require_future` 时使用。
///
/// # Errors
///
/// 返回与 Python 相同的错误文本（cron 内部错误沿用 `APScheduler` 的英文信息）。
pub fn normalize_schedule_trigger(
    trigger_type: &str,
    trigger_value: &str,
    tz: &TimeZone,
    require_future: bool,
    now: Timestamp,
) -> Result<(ScheduleTriggerType, String), String> {
    let normalized_type = trigger_type.trim().to_lowercase();
    let normalized_value = trigger_value.trim();
    let kind = match normalized_type.as_str() {
        "date" => ScheduleTriggerType::Date,
        "cron" => ScheduleTriggerType::Cron,
        _ => return Err(ERR_TRIGGER_TYPE.to_owned()),
    };
    if normalized_value.is_empty() {
        return Err(ERR_TRIGGER_EMPTY.to_owned());
    }
    if kind == ScheduleTriggerType::Cron {
        let parts: Vec<&str> = normalized_value.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(ERR_CRON_FIELDS.to_owned());
        }
        let joined = parts.join(" ");
        CronTrigger::from_crontab(&joined, tz.clone())?;
        return Ok((kind, joined));
    }
    let parsed = parse_isoformat(normalized_value).ok_or_else(|| ERR_DATE_FORMAT.to_owned())?;
    let (instant, text) = if let Some(offset) = parsed.offset {
        let instant = offset
            .to_timestamp(parsed.civil)
            .map_err(|_| ERR_DATE_FORMAT.to_owned())?;
        (instant, isoformat_seconds(instant, tz))
    } else {
        // pytz `localize` 保留输入的墙上时间（夏令时空档里也一样），只附加偏移。
        let offset = pytz_offset(tz, parsed.civil);
        let instant = offset
            .to_timestamp(parsed.civil)
            .map_err(|_| ERR_DATE_FORMAT.to_owned())?;
        let text = format!(
            "{}{}",
            parsed.civil.strftime("%Y-%m-%dT%H:%M:%S"),
            format_offset(offset)
        );
        (instant, text)
    };
    if require_future && instant <= now {
        return Err(ERR_DATE_PAST.to_owned());
    }
    Ok((kind, text))
}

/// 构建单次或 cron 触发器（Python `build_schedule_trigger`）。
///
/// # Errors
///
/// 配置不合法时返回 [`normalize_schedule_trigger`] 的错误文本。
pub fn build_schedule_trigger(
    trigger_type: &str,
    trigger_value: &str,
    tz: &TimeZone,
    now: Timestamp,
) -> Result<Trigger, String> {
    let (kind, value) = normalize_schedule_trigger(trigger_type, trigger_value, tz, false, now)?;
    match kind {
        ScheduleTriggerType::Cron => Ok(Trigger::Cron(CronTrigger::from_crontab(
            &value,
            tz.clone(),
        )?)),
        ScheduleTriggerType::Date => {
            let parsed = parse_isoformat(&value).ok_or_else(|| ERR_DATE_FORMAT.to_owned())?;
            let offset = parsed.offset.ok_or_else(|| ERR_DATE_FORMAT.to_owned())?;
            let instant = offset
                .to_timestamp(parsed.civil)
                .map_err(|_| ERR_DATE_FORMAT.to_owned())?;
            Ok(Trigger::Date(instant, tz.clone()))
        }
    }
}

/// 计算触发配置的下一次执行时间（Python `get_schedule_next_run_time`）。
///
/// # Errors
///
/// 配置不合法时返回错误文本。
pub fn schedule_next_run_time(
    trigger_type: &str,
    trigger_value: &str,
    tz: &TimeZone,
    now: Timestamp,
) -> Result<Option<Timestamp>, String> {
    let trigger = build_schedule_trigger(trigger_type, trigger_value, tz, now)?;
    Ok(trigger.next_fire_time(None, now))
}

/// 目标时间与当前时间的正向差（Python `TimerUtils.time_difference`）：
/// `1天2小时3分钟`，不足一分钟时为 `N秒`；时间已过或为空时返回空串。
#[must_use]
pub fn time_difference(target: Option<Timestamp>, now: Timestamp) -> String {
    let Some(target) = target else {
        return String::new();
    };
    let diff = target.as_microsecond() - now.as_microsecond();
    if diff < 0 {
        return String::new();
    }
    let total_seconds = diff / 1_000_000;
    let days = total_seconds / 86_400;
    let seconds = total_seconds % 86_400;
    let (hours, remainder) = (seconds / 3600, seconds % 3600);
    let (minutes, second) = (remainder / 60, remainder % 60);
    let mut text = String::new();
    if days > 0 {
        let _ = write!(text, "{days}天");
    }
    if hours > 0 {
        let _ = write!(text, "{hours}小时");
    }
    if minutes > 0 {
        let _ = write!(text, "{minutes}分钟");
    }
    if text.is_empty() && second > 0 {
        text = format!("{second}秒");
    }
    text
}

/// 按 pytz `localize(is_dst=False)` 把无时区墙上时间放进时区：空档与重叠都取标准时间偏移。
///
/// 夏令时偏移大于标准偏移（北半球常见规则）时，空档取变换前偏移、重叠取变换后偏移。
#[must_use]
pub fn pytz_localize(tz: &TimeZone, civil: DateTime) -> Option<Timestamp> {
    pytz_offset(tz, civil).to_timestamp(civil).ok()
}

/// [`pytz_localize`] 选用的偏移。
fn pytz_offset(tz: &TimeZone, civil: DateTime) -> Offset {
    match tz.to_ambiguous_timestamp(civil).offset() {
        AmbiguousOffset::Unambiguous { offset } => offset,
        AmbiguousOffset::Gap { before, after } | AmbiguousOffset::Fold { before, after } => {
            before.min(after)
        }
    }
}

/// Python `datetime.isoformat(timespec="seconds")`（在 `tz` 内）。
#[must_use]
pub fn isoformat_seconds(ts: Timestamp, tz: &TimeZone) -> String {
    let zoned = ts.to_zoned_datetime(tz.clone());
    format!(
        "{}{}",
        zoned.strftime("%Y-%m-%dT%H:%M:%S"),
        format_offset(zoned.offset())
    )
}

/// Python `utcoffset` 文本：`+08:00`，秒不为零时追加 `:SS`。
#[must_use]
pub fn format_offset(offset: Offset) -> String {
    let total = offset.seconds();
    let sign = if total < 0 { '-' } else { '+' };
    let abs = total.unsigned_abs();
    let (h, m, s) = (abs / 3600, abs % 3600 / 60, abs % 60);
    if s == 0 {
        format!("{sign}{h:02}:{m:02}")
    } else {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    }
}

/// `datetime.fromisoformat` 的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoDateTime {
    /// 墙上时间。
    pub civil: DateTime,
    /// 显式偏移。
    pub offset: Option<Offset>,
}

fn digits(text: &str, len: usize) -> Option<i64> {
    if text.len() != len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_date(text: &str) -> Option<(Date, usize)> {
    let bytes = text.as_bytes();
    if bytes.len() >= 8 && bytes.get(4) == Some(&b'-') && bytes.get(5) == Some(&b'W') {
        // 扩展周日期：YYYY-Www 或 YYYY-Www-D
        let year = i16::try_from(digits(&text[0..4], 4)?).ok()?;
        let week = i8::try_from(digits(&text[6..8], 2)?).ok()?;
        let (weekday, used) = if bytes.get(8) == Some(&b'-') {
            (i8::try_from(digits(text.get(9..10)?, 1)?).ok()?, 10)
        } else {
            (1, 8)
        };
        let weekday = Weekday::from_monday_one_offset(weekday).ok()?;
        let date = ISOWeekDate::new(year, week, weekday).ok()?.date();
        return Some((date, used));
    }
    if bytes.get(4) == Some(&b'-') {
        let year = digits(text.get(0..4)?, 4)?;
        if bytes.get(7) != Some(&b'-') {
            return None;
        }
        let month = digits(text.get(5..7)?, 2)?;
        let day = digits(text.get(8..10)?, 2)?;
        let date = Date::new(
            i16::try_from(year).ok()?,
            i8::try_from(month).ok()?,
            i8::try_from(day).ok()?,
        )
        .ok()?;
        return Some((date, 10));
    }
    let year = digits(text.get(0..4)?, 4)?;
    let month = digits(text.get(4..6)?, 2)?;
    let day = digits(text.get(6..8)?, 2)?;
    let date = Date::new(
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
    )
    .ok()?;
    Some((date, 8))
}

/// 解析 `HH[:MM[:SS[.f]]]` 或基本格式 `HH[MM[SS[.f]]]`，返回 (时, 分, 秒, 微秒)。
fn parse_clock(text: &str) -> Option<(i64, i64, i64, i64)> {
    let (main, fraction) = match text.find(['.', ',']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let parts: Vec<i64> = if main.contains(':') {
        let pieces: Vec<&str> = main.split(':').collect();
        if pieces.len() > 3 {
            return None;
        }
        pieces
            .iter()
            .map(|p| digits(p, 2))
            .collect::<Option<Vec<_>>>()?
    } else {
        if main.is_empty() || main.len() % 2 != 0 || main.len() > 6 {
            return None;
        }
        (0..main.len() / 2)
            .map(|i| digits(&main[i * 2..i * 2 + 2], 2))
            .collect::<Option<Vec<_>>>()?
    };
    let micros = match fraction {
        None => 0,
        Some(frac) => {
            if parts.len() != 3 || frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut six: String = frac.chars().take(6).collect();
            while six.len() < 6 {
                six.push('0');
            }
            six.parse().ok()?
        }
    };
    Some((
        parts[0],
        parts.get(1).copied().unwrap_or(0),
        parts.get(2).copied().unwrap_or(0),
        micros,
    ))
}

fn parse_offset(text: &str) -> Option<Offset> {
    if text == "Z" {
        return Some(Offset::UTC);
    }
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (h, m, s, micros) = parse_clock(&text[1..])?;
    if micros != 0 || h >= 24 || m >= 60 || s >= 60 {
        return None;
    }
    Offset::from_seconds(i32::try_from(sign * (h * 3600 + m * 60 + s)).ok()?).ok()
}

/// Python 3.11+ `datetime.fromisoformat` 的常用子集。
///
/// 支持 `YYYY-MM-DD`、`YYYYMMDD`、`YYYY-Www[-D]`，日期与时间之间任意单个分隔符，
/// 时间 `HH[:MM[:SS[.ffffff]]]` 或基本格式，小数点或逗号，`24:00` 进位到次日，
/// 偏移 `Z`、`±HH[:MM[:SS]]`、`±HHMM`。其余 Python 也接受的罕见写法按格式错误处理。
#[must_use]
pub fn parse_isoformat(text: &str) -> Option<IsoDateTime> {
    if !text.is_ascii() {
        return None;
    }
    let (date, used) = parse_date(text)?;
    let rest = &text[used..];
    if rest.is_empty() {
        return Some(IsoDateTime {
            civil: date.to_datetime(Time::midnight()),
            offset: None,
        });
    }
    let time_text = &rest[1..];
    let tz_index = time_text.find(['+', '-', 'Z']);
    let (clock, offset) = match tz_index {
        Some(index) => (
            &time_text[..index],
            Some(parse_offset(&time_text[index..])?),
        ),
        None => (time_text, None),
    };
    let (h, m, s, micros) = parse_clock(clock)?;
    let civil = if h == 24 {
        if m != 0 || s != 0 || micros != 0 {
            return None;
        }
        date.tomorrow().ok()?.to_datetime(Time::midnight())
    } else {
        let time = Time::new(
            i8::try_from(h).ok()?,
            i8::try_from(m).ok()?,
            i8::try_from(s).ok()?,
            i32::try_from(micros * 1000).ok()?,
        )
        .ok()?;
        date.to_datetime(time)
    };
    Some(IsoDateTime { civil, offset })
}

/// `now + seconds`（负数按 0），供一次性任务计算触发时刻。
#[must_use]
pub fn after_seconds(now: Timestamp, seconds: f64) -> Timestamp {
    let seconds = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    now.checked_add(SignedDuration::from_secs_f64(seconds.min(1e9)))
        .unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shanghai() -> TimeZone {
        TimeZone::get("Asia/Shanghai").unwrap()
    }

    #[test]
    fn normalizes_like_python() {
        let now: Timestamp = "2026-07-01T00:00:00Z".parse().unwrap();
        let tz = shanghai();
        assert_eq!(
            normalize_schedule_trigger(" CRON ", "0  3 * *   *", &tz, false, now).unwrap(),
            (ScheduleTriggerType::Cron, "0 3 * * *".to_owned())
        );
        assert_eq!(
            normalize_schedule_trigger("date", "2026-07-19 20:30", &tz, true, now)
                .unwrap()
                .1,
            "2026-07-19T20:30:00+08:00"
        );
        assert_eq!(
            normalize_schedule_trigger("date", "2026-07-19T12:30:00Z", &tz, true, now)
                .unwrap()
                .1,
            "2026-07-19T20:30:00+08:00"
        );
        assert_eq!(
            normalize_schedule_trigger("interval", "1", &tz, false, now).unwrap_err(),
            ERR_TRIGGER_TYPE
        );
        assert_eq!(
            normalize_schedule_trigger("date", "2026-06-01", &tz, true, now).unwrap_err(),
            ERR_DATE_PAST
        );
        assert_eq!(
            normalize_schedule_trigger("date", "2026-7-1", &tz, true, now).unwrap_err(),
            ERR_DATE_FORMAT
        );
    }

    #[test]
    fn time_difference_text() {
        let now: Timestamp = "2026-07-01T00:00:00Z".parse().unwrap();
        let at = |s: &str| Some(s.parse::<Timestamp>().unwrap());
        assert_eq!(
            time_difference(at("2026-07-02T02:03:04Z"), now),
            "1天2小时3分钟"
        );
        assert_eq!(time_difference(at("2026-07-01T00:00:30Z"), now), "30秒");
        assert_eq!(time_difference(at("2026-06-30T00:00:30Z"), now), "");
        assert_eq!(time_difference(None, now), "");
    }
}
