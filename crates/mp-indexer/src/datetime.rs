//! 站点日期文本解析，语义对齐上游 moviepilot-rust 扩展（chrono `parse_from_str`）。
//!
//! 生产环境的通用解析走 Rust 扩展，日期过滤器 `dateparse` 用 chrono 的 `NaiveDateTime`/`NaiveDate`
//! 按站点格式解析，失败再试几种常见格式与 RFC 3339。这里不引入 chrono，按其解析规则实现同等的
//! 格式解析：格式里的空白匹配任意多个空白（含零个）；数字字段先跳过前导空白再取 1 到字段宽度个数字；
//! 年份可带正负号；整段输入必须恰好用完。当前时间用 `jiff` 取本地时区。

use jiff::{Span, ZonedDateTime as Zoned};

/// 统一输出格式 `%Y-%m-%d %H:%M:%S` 的日期时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Civil {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

impl Civil {
    /// 按 `%Y-%m-%d %H:%M:%S` 输出（年份至少四位）。
    pub(crate) fn render(self) -> String {
        let year = if self.year < 0 {
            format!("-{:04}", -i64::from(self.year))
        } else {
            format!("{:04}", self.year)
        };
        format!(
            "{year}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.month, self.day, self.hour, self.minute, self.second
        )
    }

    fn from_zoned(zoned: &Zoned) -> Self {
        let datetime = zoned.datetime();
        Self {
            year: i32::from(datetime.year()),
            month: u32::try_from(datetime.month()).unwrap_or(1),
            day: u32::try_from(datetime.day()).unwrap_or(1),
            hour: u32::try_from(datetime.hour()).unwrap_or(0),
            minute: u32::try_from(datetime.minute()).unwrap_or(0),
            second: u32::try_from(datetime.second()).unwrap_or(0),
        }
    }
}

/// 本地当前时间的标准文本。
pub(crate) fn now_text() -> String {
    Civil::from_zoned(&Zoned::now()).render()
}

#[derive(Default)]
struct Parsed {
    year: Option<i64>,
    year_mod_100: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    ordinal: Option<i64>,
    hour: Option<i64>,
    hour12: Option<i64>,
    pm: Option<bool>,
    minute: Option<i64>,
    second: Option<i64>,
}

fn set(slot: &mut Option<i64>, value: i64) -> Option<()> {
    match *slot {
        Some(existing) if existing != value => None,
        _ => {
            *slot = Some(value);
            Some(())
        }
    }
}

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
const WEEKDAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

fn scan_number(input: &str, max_width: usize) -> Option<(i64, &str)> {
    let digits = input
        .bytes()
        .take(max_width)
        .take_while(u8::is_ascii_digit)
        .count();
    if digits == 0 {
        return None;
    }
    let value = input[..digits].parse::<i64>().ok()?;
    Some((value, &input[digits..]))
}

/// 匹配英文名称：短名（前三个字母）必须匹配，后续若与全名一致则一并吃掉（chrono `short_or_long`）。
fn scan_name<'a>(input: &'a str, names: &[&str], allow_long: bool) -> Option<(usize, &'a str)> {
    let lower: String = input
        .chars()
        .take(9)
        .collect::<String>()
        .to_ascii_lowercase();
    for (index, name) in names.iter().enumerate() {
        if lower.len() >= 3 && lower.is_char_boundary(3) && lower[..3] == name[..3] {
            let mut rest = &input[3..];
            if allow_long {
                let tail = &name[3..];
                if rest.len() >= tail.len()
                    && rest.is_char_boundary(tail.len())
                    && rest[..tail.len()].eq_ignore_ascii_case(tail)
                {
                    rest = &rest[tail.len()..];
                }
            }
            return Some((index, rest));
        }
    }
    None
}

fn scan_offset(input: &str) -> Option<&str> {
    let rest = input.strip_prefix(['+', '-'])?;
    let (_, rest) = scan_exact_digits(rest, 2)?;
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    let (_, rest) = scan_exact_digits(rest, 2)?;
    Some(rest)
}

fn scan_exact_digits(input: &str, width: usize) -> Option<(i64, &str)> {
    if input.len() < width || !input.as_bytes()[..width].iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some((input[..width].parse().ok()?, &input[width..]))
}

/// 展开组合指令（`%T`、`%D`、`%F`、`%R`）。
fn expand(format: &str) -> String {
    format
        .replace("%T", "%H:%M:%S")
        .replace("%D", "%m/%d/%y")
        .replace("%F", "%Y-%m-%d")
        .replace("%R", "%H:%M")
}

#[allow(clippy::too_many_lines)]
fn parse_items(input: &str, format: &str) -> Option<Parsed> {
    let format = expand(format);
    let mut parsed = Parsed::default();
    let mut rest = input;
    let mut chars = format.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            rest = rest.trim_start();
            continue;
        }
        if ch != '%' {
            let mut literal = String::from(ch);
            while let Some(&next) = chars.peek() {
                if next == '%' || next.is_whitespace() {
                    break;
                }
                literal.push(next);
                chars.next();
            }
            rest = rest.strip_prefix(literal.as_str())?;
            continue;
        }
        let mut spec = chars.next()?;
        // chrono 的填充修饰符只影响输出，解析时忽略。
        if matches!(spec, '-' | '_' | '0') {
            spec = chars.next()?;
        }
        match spec {
            '%' => rest = rest.strip_prefix('%')?,
            'Y' => {
                rest = rest.trim_start();
                let (value, next) = if let Some(after) = rest.strip_prefix('-') {
                    let (value, next) = scan_number(after, usize::MAX)?;
                    (-value, next)
                } else if let Some(after) = rest.strip_prefix('+') {
                    scan_number(after, usize::MAX)?
                } else {
                    scan_number(rest, 4)?
                };
                set(&mut parsed.year, value)?;
                rest = next;
            }
            'y' | 'm' | 'd' | 'e' | 'H' | 'k' | 'I' | 'l' | 'M' | 'S' | 'j' | 'f' => {
                rest = rest.trim_start();
                let width = match spec {
                    'j' => 3,
                    'f' => 9,
                    _ => 2,
                };
                let (value, next) = scan_number(rest, width)?;
                rest = next;
                match spec {
                    'y' => set(&mut parsed.year_mod_100, value)?,
                    'm' => set(&mut parsed.month, value)?,
                    'd' | 'e' => set(&mut parsed.day, value)?,
                    'H' | 'k' => set(&mut parsed.hour, value)?,
                    'I' | 'l' => set(&mut parsed.hour12, value)?,
                    'M' => set(&mut parsed.minute, value)?,
                    'S' => set(&mut parsed.second, value)?,
                    'j' => set(&mut parsed.ordinal, value)?,
                    _ => {}
                }
            }
            'b' | 'h' | 'B' => {
                let (index, next) = scan_name(rest, &MONTHS, spec == 'B')?;
                set(&mut parsed.month, i64::try_from(index).ok()? + 1)?;
                rest = next;
            }
            'a' | 'A' => {
                let (_, next) = scan_name(rest, &WEEKDAYS, spec == 'A')?;
                rest = next;
            }
            'p' | 'P' => {
                let head = rest.get(..2)?;
                let pm = if head.eq_ignore_ascii_case("am") {
                    false
                } else if head.eq_ignore_ascii_case("pm") {
                    true
                } else {
                    return None;
                };
                if parsed.pm.is_some_and(|existing| existing != pm) {
                    return None;
                }
                parsed.pm = Some(pm);
                rest = &rest[2..];
            }
            'z' => rest = scan_offset(rest.trim_start())?,
            _ => return None,
        }
    }
    rest.is_empty().then_some(parsed)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

impl Parsed {
    fn year(&self) -> Option<i64> {
        self.year.or_else(|| {
            self.year_mod_100
                .filter(|value| (0..100).contains(value))
                .map(|value| {
                    if value < 70 {
                        2000 + value
                    } else {
                        1900 + value
                    }
                })
        })
    }

    fn date(&self) -> Option<(i32, u32, u32)> {
        let year = self.year()?;
        let (month, day) = match (self.month, self.day, self.ordinal) {
            (Some(month), Some(day), _) => (month, day),
            (None, None, Some(ordinal)) => {
                let mut remaining = ordinal;
                let mut month = 1;
                while month <= 12 && remaining > days_in_month(year, month) {
                    remaining -= days_in_month(year, month);
                    month += 1;
                }
                (month, remaining)
            }
            _ => return None,
        };
        if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
            return None;
        }
        Some((
            i32::try_from(year).ok()?,
            u32::try_from(month).ok()?,
            u32::try_from(day).ok()?,
        ))
    }

    fn time(&self) -> Option<(u32, u32, u32)> {
        let hour = match (self.hour, self.hour12, self.pm) {
            (Some(hour), None, _) => hour,
            (None, Some(hour12), Some(pm)) if (1..=12).contains(&hour12) => {
                hour12 % 12 + if pm { 12 } else { 0 }
            }
            (Some(hour), Some(hour12), Some(pm))
                if hour % 12 == hour12 % 12 && (hour >= 12) == pm =>
            {
                hour
            }
            _ => return None,
        };
        let minute = self.minute?;
        let second = self.second.unwrap_or(0);
        if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..=60).contains(&second) {
            return None;
        }
        Some((
            u32::try_from(hour).ok()?,
            u32::try_from(minute).ok()?,
            u32::try_from(second.min(59)).ok()?,
        ))
    }
}

/// chrono `NaiveDateTime::parse_from_str`，失败再按 `NaiveDate::parse_from_str` 取当天零点。
fn parse_with_format(value: &str, format: &str) -> Option<Civil> {
    let parsed = parse_items(value, format)?;
    let (year, month, day) = parsed.date()?;
    let (hour, minute, second) = match parsed.time() {
        Some(time) => time,
        None if parsed.hour.is_none() && parsed.hour12.is_none() && parsed.minute.is_none() => {
            (0, 0, 0)
        }
        None => return None,
    };
    Some(Civil {
        year,
        month,
        day,
        hour,
        minute,
        second,
    })
}

/// RFC 3339（chrono `DateTime::parse_from_rfc3339`），按原偏移的本地时刻输出。
fn parse_rfc3339(value: &str) -> Option<Civil> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let (year, rest) = scan_exact_digits(value, 4)?;
    let rest = rest.strip_prefix('-')?;
    let (month, rest) = scan_exact_digits(rest, 2)?;
    let rest = rest.strip_prefix('-')?;
    let (day, rest) = scan_exact_digits(rest, 2)?;
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let (hour, rest) = scan_exact_digits(rest, 2)?;
    let rest = rest.strip_prefix(':')?;
    let (minute, rest) = scan_exact_digits(rest, 2)?;
    let rest = rest.strip_prefix(':')?;
    let (second, mut rest) = scan_exact_digits(rest, 2)?;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &after[digits..];
    }
    let rest = if let Some(after) = rest.strip_prefix(['Z', 'z']) {
        after
    } else {
        let sign = rest.strip_prefix(['+', '-'])?;
        let (_, after) = scan_exact_digits(sign, 2)?;
        let after = after.strip_prefix(':')?;
        let (_, after) = scan_exact_digits(after, 2)?;
        after
    };
    if !rest.is_empty() || month == 0 || month > 12 || day == 0 || day > days_in_month(year, month)
    {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(Civil {
        year: i32::try_from(year).ok()?,
        month: u32::try_from(month).ok()?,
        day: u32::try_from(day).ok()?,
        hour: u32::try_from(hour).ok()?,
        minute: u32::try_from(minute).ok()?,
        second: u32::try_from(second.min(59)).ok()?,
    })
}

/// 尝试站点常见日期格式（上游 `parse_common_date_value`）。
pub(crate) fn parse_common_date_value(value: &str) -> Option<String> {
    if let Some(parsed) = parse_rfc3339(value) {
        return Some(parsed.render());
    }
    [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d",
        "%b %d %Y, %H:%M",
        "%H:%M:%S%d/%m/%Y",
    ]
    .iter()
    .find_map(|format| parse_with_format(value, format))
    .map(Civil::render)
}

/// 按站点格式解析日期（上游 `format_date_value`）：`now` 取当前本地时间，其次站点格式，再试常见格式。
pub(crate) fn format_date_value(value: &str, format: &str) -> Option<String> {
    let value = value.replace('\n', " ").trim().to_string();
    if value.is_empty() {
        return None;
    }
    if value.eq_ignore_ascii_case("now") {
        return Some(now_text());
    }
    if let Some(parsed) = parse_with_format(&value, format) {
        return Some(parsed.render());
    }
    parse_common_date_value(&value)
}

/// 判断是否已是 `%Y-%m-%d %H:%M:%S` 标准文本（chrono 严格解析）。
pub(crate) fn is_standard_datetime(value: &str) -> bool {
    parse_with_format(value, "%Y-%m-%d %H:%M:%S").is_some_and(|_| {
        parse_items(value, "%Y-%m-%d %H:%M:%S").is_some_and(|parsed| parsed.second.is_some())
    })
}

/// 英文相对时间（`2 hours ago`），先试常见绝对格式（上游 `parse_english_elapsed_date`）。
pub(crate) fn parse_english_elapsed_date(value: &str) -> Option<String> {
    use std::sync::LazyLock;
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(\d+)\s*(second|minute|hour|day|week|month|year)s?\s*ago")
            .expect("固定正则")
    });
    if let Some(parsed) = parse_common_date_value(value) {
        return Some(parsed);
    }
    let captures = PATTERN.captures(value)?;
    let amount = captures.get(1)?.as_str().parse::<i64>().ok()?;
    let seconds = match captures.get(2)?.as_str().to_ascii_lowercase().as_str() {
        "second" => amount,
        "minute" => amount.checked_mul(60)?,
        "hour" => amount.checked_mul(3600)?,
        "day" => amount.checked_mul(86_400)?,
        "week" => amount.checked_mul(7 * 86_400)?,
        "month" => amount.checked_mul(30 * 86_400)?,
        "year" => amount.checked_mul(365 * 86_400)?,
        _ => return None,
    };
    let span = Span::new().try_seconds(seconds).ok()?;
    let then = Zoned::now().checked_sub(span).ok()?;
    Some(Civil::from_zoned(&then).render())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrono_style_parsing() {
        let parse = |value: &str, format: &str| parse_with_format(value, format).map(Civil::render);
        assert_eq!(
            parse("2026/12/06 07:08", "%Y/%m/%d %H:%M").as_deref(),
            Some("2026-12-06 07:08:00")
        );
        assert_eq!(
            parse("2026-1-5  3:04:05", "%Y-%m-%d %H:%M:%S").as_deref(),
            Some("2026-01-05 03:04:05")
        );
        assert_eq!(
            parse("2026-12-0112:13:14", "%Y-%m-%d%H:%M:%S").as_deref(),
            Some("2026-12-01 12:13:14")
        );
        assert_eq!(
            parse("2026-12-01", "%Y-%m-%d").as_deref(),
            Some("2026-12-01 00:00:00")
        );
        assert_eq!(
            parse("Dec 03 2026, 10:20", "%b %d %Y, %H:%M").as_deref(),
            Some("2026-12-03 10:20:00")
        );
        assert_eq!(
            parse("03 December 2026 10:20 PM", "%d %B %Y %I:%M %p").as_deref(),
            Some("2026-12-03 22:20:00")
        );
        assert!(parse("2026-02-30", "%Y-%m-%d").is_none());
        assert!(parse("2026-12-01 10:00 extra", "%Y-%m-%d %H:%M").is_none());
        assert!(parse("2026-12-01 10", "%Y-%m-%d %H").is_none());
    }

    #[test]
    fn rfc3339_keeps_original_offset() {
        assert_eq!(
            parse_common_date_value("2026-10-03T10:20:30+08:00").as_deref(),
            Some("2026-10-03 10:20:30")
        );
        assert_eq!(
            parse_common_date_value("2026-10-03T10:20:30.5Z").as_deref(),
            Some("2026-10-03 10:20:30")
        );
        assert!(parse_common_date_value("2026-10-03T10:20:30").is_none());
    }

    #[test]
    fn standard_datetime_check() {
        assert!(is_standard_datetime("2026-12-01 08:09:10"));
        assert!(!is_standard_datetime("2026-12-01 08:09"));
        assert!(!is_standard_datetime("20天"));
    }
}
