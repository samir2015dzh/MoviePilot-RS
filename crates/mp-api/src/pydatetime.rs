//! pydantic 对 `datetime` 参数的宽松解析（`speedate`）：RFC 3339 及其变体、只有日期、以及 Unix 时间戳。
//!
//! 先按日期时间解析，不成功再按日期解析；两次都不成功时，错误说明取自按日期解析的那一次。

use jiff::SignedDuration;
use jiff::civil::{Date, DateTime, Time, date};

use crate::response::ValidationIssue;

/// 绝对值超过它的时间戳按毫秒解释。
const MS_WATERSHED: i64 = 20_000_000_000;
/// `9999-12-31T23:59:59`。
const MAX_SECONDS: i64 = 253_402_300_799;
/// `0000-01-01T00:00:00`。
const MIN_SECONDS: i64 = -62_167_219_200;

const TOO_SHORT: &str = "input is too short";
const EXTRA: &str = "unexpected extra characters at the end of the input";
const TOO_LARGE: &str = "dates after 9999 are not supported as unix timestamps";
const TOO_SMALL: &str = "dates before 0000 are not supported as unix timestamps";

/// Python `datetime`：本地时刻与可选的时区偏移。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PyDateTime {
    local: DateTime,
    offset: Option<i64>,
}

impl PyDateTime {
    /// 换算为 UTC 的本地时刻（Python `astimezone(timezone.utc)`）；没有时区时为 `None`，超出公元 1 年至
    /// 9999 年时为 `Some(Err)`。
    #[must_use]
    pub fn utc(&self) -> Option<Result<DateTime, String>> {
        let offset = SignedDuration::from_secs(self.offset?);
        Some(
            self.local
                .checked_sub(offset)
                .ok()
                .filter(|utc| utc.year() >= 1)
                .ok_or_else(|| "日期超出范围".to_owned()),
        )
    }

    /// 同 [`Self::utc`]，没有时区时直接当作 UTC。
    pub(crate) fn utc_or_naive(&self) -> Result<DateTime, String> {
        self.utc().unwrap_or(Ok(self.local))
    }
}

/// 解析参数值；不成功时给出与 pydantic 相同的问题。
pub(crate) fn parse(location: &[&str], raw: &str) -> Result<PyDateTime, ValidationIssue> {
    let bytes = raw.as_bytes();
    let parsed = date_time(bytes).or_else(|| timestamp(raw)).map_or_else(
        || date_only(bytes).map(|day| (day, None)),
        |(local, offset)| Ok((local, offset)),
    );
    match parsed {
        Ok((local, _)) if local.year() < 1 => Err(ValidationIssue::new(
            location,
            "Input should be a valid datetime, year 0 is out of range",
            "datetime_parsing",
        )),
        Ok((local, offset)) => Ok(PyDateTime { local, offset }),
        Err(reason) => Err(ValidationIssue::new(
            location,
            format!("Input should be a valid datetime or date, {reason}"),
            "datetime_from_date_parsing",
        )),
    }
}

/// 从 `at` 起的 `count` 位十进制数。
fn digits(bytes: &[u8], at: usize, count: usize) -> Option<i16> {
    let digits = bytes.get(at..at + count)?;
    digits.iter().try_fold(0, |value, b| {
        b.is_ascii_digit().then(|| value * 10 + i16::from(b - b'0'))
    })
}

fn small(bytes: &[u8], at: usize) -> Option<i8> {
    digits(bytes, at, 2).and_then(|value| i8::try_from(value).ok())
}

/// 开头的 `YYYY-MM-DD`。
fn leading_date(bytes: &[u8]) -> Result<Date, &'static str> {
    const SEPARATOR: &str = "invalid date separator, expected `-`";
    if bytes.len() < 10 {
        return Err(TOO_SHORT);
    }
    let year = digits(bytes, 0, 4).ok_or("invalid character in year")?;
    if bytes[4] != b'-' {
        return Err(SEPARATOR);
    }
    let month = small(bytes, 5).ok_or("invalid character in month")?;
    if bytes[7] != b'-' {
        return Err(SEPARATOR);
    }
    let day = small(bytes, 8).ok_or("invalid character in day")?;
    if !(1..=12).contains(&month) {
        return Err("month value is outside expected range of 1-12");
    }
    Date::new(year, month, day).map_err(|_| "day value is outside expected range")
}

/// 日期、分隔符、时间与可选时区。
fn date_time(bytes: &[u8]) -> Option<(DateTime, Option<i64>)> {
    let date = leading_date(bytes).ok()?;
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' ' | b'_')) || bytes.get(13) != Some(&b':') {
        return None;
    }
    let (hour, minute) = (small(bytes, 11)?, small(bytes, 14)?);
    let mut at = 16;
    let (mut second, mut nanos) = (0, 0);
    if bytes.get(at) == Some(&b':') {
        second = small(bytes, 17)?;
        at = 19;
        if matches!(bytes.get(at), Some(b'.' | b',')) {
            let fraction = bytes[at + 1..].iter().take_while(|b| b.is_ascii_digit());
            let count = fraction.clone().count();
            if count == 0 {
                return None;
            }
            // 只保留微秒，多出的位截断。
            nanos = fraction
                .map(|b| i32::from(b - b'0'))
                .chain(std::iter::repeat(0))
                .take(6)
                .fold(0, |value, digit| value * 10 + digit)
                * 1000;
            at += 1 + count;
        }
    }
    let time = Time::new(hour, minute, second, nanos).ok()?;
    let rest = &bytes[at..];
    let offset = if rest.is_empty() {
        None
    } else {
        Some(offset(rest)?)
    };
    Some((date.to_datetime(time), offset))
}

/// `Z`、`±HH:MM` 或 `±HHMM`，单位为秒。
fn offset(rest: &[u8]) -> Option<i64> {
    let (sign, rest) = match rest {
        [b'Z' | b'z'] => return Some(0),
        [b'+', rest @ ..] => (1, rest),
        // 连字符，或数学减号 U+2212。
        [b'-', rest @ ..] | [0xE2, 0x88, 0x92, rest @ ..] => (-1, rest),
        _ => return None,
    };
    let minutes = match rest {
        [_, _, b':', _, _] => 3,
        [_, _, _, _] => 2,
        _ => return None,
    };
    let (hour, minute) = (small(rest, 0)?, small(rest, minutes)?);
    (hour < 24 && minute < 60).then(|| sign * (i64::from(hour) * 3600 + i64::from(minute) * 60))
}

/// 从 1970-01-01 起的秒与微秒。
fn from_unix(seconds: i64, micros: i64) -> Result<DateTime, &'static str> {
    if seconds > MAX_SECONDS {
        return Err(TOO_LARGE);
    }
    if seconds < MIN_SECONDS {
        return Err(TOO_SMALL);
    }
    date(1970, 1, 1)
        .at(0, 0, 0, 0)
        .checked_add(SignedDuration::from_secs(seconds) + SignedDuration::from_micros(micros))
        .map_err(|_| TOO_LARGE)
}

fn from_integer(value: i64) -> Result<DateTime, &'static str> {
    if value.unsigned_abs() > MS_WATERSHED.unsigned_abs() {
        from_unix(value.div_euclid(1000), value.rem_euclid(1000) * 1000)
    } else {
        from_unix(value, 0)
    }
}

/// 可带正负号的十进制整数；超出 64 位时不算。
fn integer(raw: &str) -> Option<i64> {
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| raw.parse().ok())
        .flatten()
}

/// Unix 时间戳，时区固定为 UTC。小数要求整数部分之后紧跟小数点。
fn timestamp(raw: &str) -> Option<(DateTime, Option<i64>)> {
    if let Some(value) = integer(raw) {
        return from_integer(value).ok().map(|local| (local, Some(0)));
    }
    let unsigned = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let (whole, _) = unsigned.split_once('.')?;
    if !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    #[allow(clippy::cast_precision_loss)]
    let seconds = if value.abs() > MS_WATERSHED as f64 {
        value / 1000.0
    } else {
        value
    };
    let floor = seconds.floor();
    #[allow(clippy::cast_possible_truncation)]
    let (whole, micros) = (floor as i64, ((seconds - floor) * 1e6).round() as i64);
    from_unix(whole, micros).ok().map(|local| (local, Some(0)))
}

/// 只有日期，或超出范围的时间戳。
fn date_only(bytes: &[u8]) -> Result<DateTime, &'static str> {
    let result = leading_date(bytes).and_then(|day| {
        if bytes.len() > 10 {
            Err(EXTRA)
        } else {
            Ok(day.to_datetime(Time::midnight()))
        }
    });
    result.map_err(|reason| {
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(integer)
            .map(from_integer)
        {
            // 能换算的整数已经按时间戳接受，走到这里的都超出范围。
            Some(Err(range)) => range,
            _ => reason,
        }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// 与真实 pydantic 逐条比较：接受与否、错误类型与文案、本地时刻、时区偏移与换算后的 UTC。
    #[test]
    fn parsing_matches_pydantic() {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../contracts/subscribe_activity/rules.json"
        ))
        .unwrap();
        let text = |value: DateTime| value.strftime("%Y-%m-%dT%H:%M:%S.%6f").to_string();
        for case in contract["datetimes"].as_array().unwrap() {
            let parsed = parse(&["query", "since"], case["raw"].as_str().unwrap());
            if let Some(error) = case.get("error") {
                let issue = parsed.unwrap_err();
                assert_eq!(error["type"], issue.error_type, "{case}");
                assert_eq!(error["msg"], issue.message, "{case}");
                continue;
            }
            let parsed = parsed.unwrap_or_else(|issue| panic!("{case}: {issue:?}"));
            assert_eq!(case["local"], text(parsed.local), "{case}");
            assert_eq!(case["offset"].as_i64(), parsed.offset, "{case}");
            let utc = parsed
                .utc()
                .map(|utc| utc.map_or_else(|_| "OverflowError".to_owned(), text));
            assert_eq!(case["utc"].as_str(), utc.as_deref(), "{case}");
        }
    }
}
