//! 站点接口返回的时间文本（Python `app/foundation/temporal.py`）。
//!
//! 绝对格式交给 Python 的 dateutil 解析，这里支持站点接口实际会返回的写法：`YYYY-MM-DD`（分隔符也可以是 `/`、`.`）
//! 加可选时间与时区、紧凑写法 `YYYYMMDD[THHMMSS]`、RFC 2822 与英文月份日期（可带星期、序数后缀与上下午）；其他写法按
//! 无法解析处理，保留原文。

use std::fmt::Write as _;
use std::sync::LazyLock;

use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::{Span, Timestamp};
use regex::Regex;
use serde_json::Value;

use crate::value::py_str;

const FORMAT: &str = "%Y-%m-%d %H:%M:%S";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("正则合法")
}

/// 标准日期时间文本。
fn render(datetime: DateTime) -> String {
    datetime.strftime(FORMAT).to_string()
}

/// 本地当前时间。
pub(crate) fn now(tz: &TimeZone) -> DateTime {
    tz.to_datetime(Timestamp::now())
}

/// Unix 秒转本地日期文本。
fn local(seconds: i64, tz: &TimeZone) -> Option<String> {
    Timestamp::from_second(seconds)
        .ok()
        .map(|t| render(tz.to_datetime(t)))
}

/// `format_timestamp`：Unix 秒转本地日期文本；空值、非数字文本与转换失败时返回原值。
pub(crate) fn format_timestamp(value: Option<&Value>, tz: &TimeZone) -> Value {
    let Some(value) = value else {
        return Value::Null;
    };
    let seconds = match value {
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok()
        }
        Value::Number(_) | Value::Bool(_) => crate::value::int(Some(value)),
        _ => None,
    };
    seconds
        .and_then(|s| local(s, tz))
        .map_or_else(|| value.clone(), Value::from)
}

/// 一次绝对时间解析的结果：原文写明的本地时刻与时区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTime {
    /// 原文中的日期与时刻
    pub civil: DateTime,
    /// 原文中的时区；没有写明时为 `None`
    pub offset: Option<Offset>,
}

impl ParsedTime {
    /// 解析写明日期的绝对时间（`dateutil.parser.parse` 的常用写法）；写法不认识时为 `None`。
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        parse_absolute(text)
    }

    /// 换算到宿主时区的标准文本；没有时区时视为已是本地时刻。
    #[must_use]
    pub fn to_local(self, tz: &TimeZone) -> Option<String> {
        match self.offset {
            Some(offset) => offset
                .to_timestamp(self.civil)
                .ok()
                .map(|t| render(tz.to_datetime(t))),
            None => Some(render(self.civil)),
        }
    }

    /// 原文时刻的标准文本，不换算时区。
    pub(crate) fn text(self) -> String {
        render(self.civil)
    }
}

const TIME: &str =
    r"(?P<h>\d{1,2}):(?P<mi>\d{2})(?::(?P<s>\d{2})(?:[.,]\d+)?)?(?:\s*(?P<half>[AaPp][Mm]))?";
const DAY: &str = r"(?P<d>\d{1,2})(?:st|nd|rd|th)?";
const ZONE: &str = r"(?:\s*(?P<z>[Zz]|UTC|GMT|[+-]\d{2}:?(?:\d{2})?))?";

static NUMERIC: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?P<y>\d{{4}})[-/.](?P<m>\d{{1,2}})[-/.](?P<d>\d{{1,2}})(?:(?:\s+|[Tt]){TIME}{ZONE})?$"
    ))
});
static COMPACT: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?P<y>\d{{4}})(?P<m>\d{{2}})(?P<d>\d{{2}})(?:[Tt](?P<h>\d{{2}})(?P<mi>\d{{2}})(?P<s>\d{{2}})?{ZONE})?$"
    ))
});
static DAY_MONTH: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?:[A-Za-z]{{3,9}},?\s+)?{DAY}[-\s]+(?P<mon>[A-Za-z]{{3,9}})\.?,?[-\s]+(?P<y>\d{{4}})(?:,?\s+{TIME}{ZONE})?$"
    ))
});
static MONTH_DAY: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?:[A-Za-z]{{6,9}},?\s+)?(?P<mon>[A-Za-z]{{3,9}})\.?\s+{DAY},?\s+(?P<y>\d{{4}})(?:,?\s+{TIME}{ZONE})?$"
    ))
});

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

fn month_number(name: &str) -> Option<i8> {
    let name = name.to_lowercase();
    if name == "sept" {
        return Some(9);
    }
    MONTHS
        .iter()
        .position(|full| *full == name || full[..3] == name)
        .and_then(|i| i8::try_from(i + 1).ok())
}

fn zone(text: &str) -> Option<Offset> {
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return Some(Offset::UTC);
    }
    let hours: i32 = digits.get(..2)?.parse().ok()?;
    let minutes: i32 = digits.get(2..4).map_or(Some(0), |m| m.parse().ok())?;
    let seconds = (hours * 60 + minutes) * 60;
    Offset::from_seconds(if text.starts_with('-') {
        -seconds
    } else {
        seconds
    })
    .ok()
}

/// 解析写明日期的绝对时间（`dateutil.parser.parse` 的常用写法）。
pub(crate) fn parse_absolute(text: &str) -> Option<ParsedTime> {
    let text = mp_config::py_strip(text);
    let c = [&NUMERIC, &COMPACT, &DAY_MONTH, &MONTH_DAY]
        .iter()
        .find_map(|pattern| pattern.captures(text))?;
    let part = |name: &str| c.name(name).map(|m| m.as_str());
    let small = |name: &str| part(name).map_or(Some(0), |v| v.parse::<i8>().ok());
    let month = match part("mon") {
        Some(name) => month_number(name)?,
        None => small("m")?,
    };
    let hour = match (small("h")?, part("half")) {
        (hour, None) => hour,
        (13.., Some(_)) => return None,
        (hour, Some(half)) => hour % 12 + if half.starts_with(['p', 'P']) { 12 } else { 0 },
    };
    let civil = DateTime::new(
        part("y")?.parse().ok()?,
        month,
        small("d")?,
        hour,
        small("mi")?,
        small("s")?,
        0,
    )
    .ok()?;
    let offset = match part("z") {
        Some(text) => Some(zone(text)?),
        None => None,
    };
    Some(ParsedTime { civil, offset })
}

/// 带时区的 RFC 3339 时间（`datetime.fromisoformat` 且必须写明时区）换算到宿主时区。
pub(crate) fn rfc3339_local(text: &str, tz: &TimeZone) -> Option<String> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"^\d{4}-\d{2}-\d{2}.\d{2}:\d{2}(?::\d{2}(?:[.,]\d+)?)?(?:Z|[+-]\d{2}:?\d{2})$")
    });
    let parsed = ISO.is_match(text).then(|| parse_absolute(text)).flatten()?;
    parsed.offset?;
    parsed.to_local(tz)
}

static DAY_WORD: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)^(?P<word>yesterday|tomorrow|today|一昨日|おととい|明後日|あさって|今天|今日|昨天|昨日|前天|明天|明日|后天|後天)\s*(?P<time>[0-9]{1,2}:[0-9]{2}(?::[0-9]{2})?)?$",
    )
});

fn day_word(text: &str, now: DateTime) -> Option<DateTime> {
    let c = DAY_WORD.captures(text)?;
    let days = match c["word"].to_lowercase().as_str() {
        "今天" | "今日" | "today" => 0,
        "昨天" | "昨日" | "yesterday" => -1,
        "前天" | "一昨日" | "おととい" => -2,
        "明天" | "明日" | "tomorrow" => 1,
        _ => 2,
    };
    let day = now.checked_add(Span::new().days(days)).ok();
    let Some(time) = c.name("time") else {
        return day;
    };
    let parts: Vec<i8> = time
        .as_str()
        .split(':')
        .filter_map(|p| p.parse().ok())
        .collect();
    let time = jiff::civil::Time::new(
        *parts.first()?,
        *parts.get(1)?,
        *parts.get(2).unwrap_or(&0),
        0,
    )
    .ok()?;
    Some(day?.date().to_datetime(time))
}

const UNITS: &str = "seconds|second|secs|sec|minutes|minute|mins|min|hours|hour|hrs|hr|days|day|weeks|week|months|month|years|year|秒钟|秒鐘|秒|分钟|分鐘|分|个小时|個小時|小时|小時|時間|时|時|天|日|个星期|個星期|星期|个周|個週|週間|周|週|个月|個月|か月|ヶ月|ヵ月|月|年";

// Rust 正则没有环视，单位后不能紧跟字母由 `unit_boundary` 检查。
static RELATIVE: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"(?i)^(?P<prefix>in\s+)?(?P<body>(?:(?:\d+|an?)\s*(?:{UNITS})[\s,，、]*(?:and\s+)?)+)(?P<suffix>以前|之前|前|以后|以後|之后|之後|后|後|ago|later|from now)?$"
    ))
});
static RELATIVE_PART: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!(r"(?i)(?P<amount>\d+|an?)\s*(?P<unit>{UNITS})")));

fn relative(text: &str, now: DateTime) -> Option<DateTime> {
    let c = RELATIVE.captures(text)?;
    let suffix = c
        .name("suffix")
        .map_or(String::new(), |m| m.as_str().to_lowercase());
    let prefix = c.name("prefix").is_some();
    if suffix.is_empty() && !prefix {
        return None;
    }
    let future = prefix
        || matches!(
            suffix.as_str(),
            "后" | "後" | "以后" | "以後" | "之后" | "之後" | "later" | "from now"
        );
    let body = &c["body"];
    let mut totals = [0_i64; 7];
    for part in RELATIVE_PART.captures_iter(body) {
        let end = part.get(0)?.end();
        // 单位后紧跟字母（`3 minx`）不是时长；`ago` 等后缀前必有空白。
        if body[end..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            return None;
        }
        let amount = part["amount"].parse::<i64>().unwrap_or(1);
        let unit = part["unit"].to_lowercase();
        let index = match unit.as_str() {
            "years" | "year" | "年" => 0,
            "months" | "month" | "月" | "个月" | "個月" | "か月" | "ヶ月" | "ヵ月" => 1,
            "weeks" | "week" | "周" | "週" | "週間" | "星期" | "个星期" | "個星期" | "个周"
            | "個週" => 2,
            "days" | "day" | "天" | "日" => 3,
            "seconds" | "second" | "secs" | "sec" | "秒" | "秒钟" | "秒鐘" => 6,
            "minutes" | "minute" | "mins" | "min" | "分" | "分钟" | "分鐘" => 5,
            _ => 4,
        };
        totals[index] = totals[index].checked_add(amount)?;
    }
    let sign = if future { 1 } else { -1 };
    let [years, months, weeks, days, hours, minutes, seconds] = totals.map(|v| v * sign);
    Span::new()
        .try_years(years)
        .and_then(|s| s.try_months(months))
        .and_then(|s| s.try_weeks(weeks))
        .and_then(|s| s.try_days(days))
        .and_then(|s| s.try_hours(hours))
        .and_then(|s| s.try_minutes(minutes))
        .and_then(|s| s.try_seconds(seconds))
        .and_then(|span| now.checked_add(span))
        .ok()
}

static CJK_DATE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:(\d{4})\s*年\s*)?(\d{1,2})\s*月\s*(\d{1,2})\s*[日号號]?\s*(.*)$"));
static CJK_TIME: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^(\d{1,2})\s*(?::|时|時|点|點)\s*(\d{1,2})?\s*(?::|分)?\s*(?:(\d{1,2})\s*秒?)?$")
});

fn cjk(text: &str, now: DateTime) -> Option<DateTime> {
    let c = CJK_DATE.captures(text)?;
    let rest = c[4].trim();
    let mut time = [0_i8; 3];
    if !rest.is_empty() {
        let t = CJK_TIME.captures(rest)?;
        for (slot, group) in time.iter_mut().zip(1..) {
            *slot = t.get(group).map_or(0, |m| m.as_str().parse().unwrap_or(-1));
        }
    }
    let year = c
        .get(1)
        .map_or(now.year(), |m| m.as_str().parse().unwrap_or(0));
    DateTime::new(
        year,
        c[2].parse().ok()?,
        c[3].parse().ok()?,
        time[0],
        time[1],
        time[2],
        0,
    )
    .ok()
}

/// `normalize_datetime`：常见绝对或相对日期文本统一为标准日期时间文本；空值或无法解析时返回原值。
pub(crate) fn normalize_datetime(value: Option<&Value>, now: DateTime, tz: &TimeZone) -> Value {
    let original = value.cloned().unwrap_or(Value::Null);
    if !crate::value::truthy(value) {
        return original;
    }
    let mut text = String::new();
    for word in py_str(&original).split_whitespace() {
        let _ = write!(text, "{}{word}", if text.is_empty() { "" } else { " " });
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        let divisor = match text.len() {
            10 => Some(1),
            13 => Some(1_000),
            16 => Some(1_000_000),
            _ => None,
        };
        if let Some(divisor) = divisor {
            return text
                .parse::<i64>()
                .ok()
                .and_then(|n| local(n / divisor, tz))
                .map_or(original, Value::from);
        }
    }
    if matches!(
        text.to_lowercase().as_str(),
        "刚刚" | "剛剛" | "现在" | "現在" | "just now" | "now" | "たった今" | "今"
    ) {
        return render(now).into();
    }
    day_word(&text, now)
        .or_else(|| relative(&text, now))
        .or_else(|| cjk(&text, now))
        .or_else(|| parse_absolute(&text).map(|p| p.civil))
        .map_or(original, |datetime| render(datetime).into())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// `contracts/site_api/time.json`：固定当前时间的日期文本规则。
    #[test]
    fn matches_python_contract() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/site_api/time.json"
        );
        let contract: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
        let part = |i: usize| i8::try_from(contract["now"][i].as_i64().unwrap()).unwrap();
        let year = i16::try_from(contract["now"][0].as_i64().unwrap()).unwrap();
        let now = DateTime::new(year, part(1), part(2), part(3), part(4), part(5), 0).unwrap();
        let mut wrong = Vec::new();
        for case in contract["normalize"].as_array().unwrap() {
            let got = normalize_datetime(Some(&case["value"]), now, &tz);
            if got != case["result"] {
                wrong.push(format!("normalize {case} 实际 {got}"));
            }
        }
        for case in contract["timestamps"].as_array().unwrap() {
            let got = format_timestamp(Some(&case["value"]), &tz);
            if got != case["result"] {
                wrong.push(format!("timestamp {case} 实际 {got}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// 站点页面里的时间不可信：全角数字、残缺的时区不能让整个站点的解析崩溃。
    #[test]
    fn odd_text_is_not_a_crash() {
        let now = DateTime::new(2026, 1, 2, 3, 4, 5, 0).unwrap();
        for text in [
            "今天 １２:３４",
            "today ٣:٤٥",
            "2026-01-02T03:04:05+8",
            "2026-01-02 03:04 +",
        ] {
            let _ = normalize_datetime(Some(&Value::from(text)), now, &TimeZone::UTC);
        }
        assert_eq!(zone("+8"), None);
    }
}
