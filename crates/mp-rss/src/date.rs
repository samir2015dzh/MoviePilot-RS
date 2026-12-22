//! 条目发布时间的解析：上游扩展用 chrono 依次尝试 RFC 3339、RFC 2822 与七种固定格式，这里按同样的规则实现。
//!
//! 没有写明时区的视为宿主本地时间，其余换算过去；结果舍去小数秒；闰秒按 59 秒处理。

use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::{Offset, TimeZone};
use mp_site_access::ParsedTime;

/// 年份超出 Python `datetime` 支持的 1–9999 年：扩展在这里抛错，整份报文转交容错解析。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct YearOutOfRange;

/// 换算到宿主时区的时刻；写法不认识时为 `Ok(None)`。
pub(crate) fn parse(text: &str, tz: &TimeZone) -> Result<Option<DateTime>, YearOutOfRange> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(parsed) = rfc3339(text).or_else(|| rfc2822(text)) {
        return parsed.local(tz);
    }
    let stripped = [" GMT", " UTC"]
        .iter()
        .find_map(|suffix| text.strip_suffix(suffix));
    let formats: &[&str] = &[
        "%a, %d %b %Y %H:%M:%S",
        "%d %b %Y %H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%d",
        "%Y/%m/%d",
    ];
    // 带 `GMT`、`UTC` 后缀时只尝试前四种带秒的格式。
    let (text, formats) = stripped.map_or((text, formats), |t| (t.trim_end(), &formats[..4]));
    formats
        .iter()
        .find_map(|format| by_format(text, format))
        .map_or(Ok(None), |mut fields| {
            fields.offset = stripped.map(|_| 0);
            fields.local(tz)
        })
}

/// 解析出的字段；年份可能超出 jiff 的范围，单独保存。
#[derive(Debug, Clone, Copy, Default)]
struct Fields {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    weekday: Option<Weekday>,
    /// 相对 UTC 的秒数；没有写明时区时为 `None`
    offset: Option<i32>,
}

impl Fields {
    /// 字段合法时返回自身（chrono 在解析阶段就检查日期、时刻与星期是否相符）。
    fn checked(self) -> Option<Self> {
        let small = |v: i64| i8::try_from(v).ok();
        // 公历每 400 年一轮，超出范围的年份映射到同相位的年份检查日期与星期。
        if !(-262_143..=262_142).contains(&self.year) {
            return None;
        }
        let year = i16::try_from(self.year.rem_euclid(400) + 2000).ok()?;
        let date = Date::new(year, small(self.month)?, small(self.day)?).ok()?;
        if self.weekday.is_some_and(|w| w != date.weekday()) {
            return None;
        }
        let valid = (0..24).contains(&self.hour)
            && (0..60).contains(&self.minute)
            && (0..=60).contains(&self.second)
            && self.offset.is_none_or(|offset| offset.abs() < 86_400);
        valid.then_some(self)
    }

    /// 换算到宿主时区。
    fn local(self, tz: &TimeZone) -> Result<Option<DateTime>, YearOutOfRange> {
        let part = |v: i64| i8::try_from(v).unwrap_or(0);
        let year = i16::try_from(self.year)
            .ok()
            .filter(|y| (-9998..=9999).contains(y))
            .ok_or(YearOutOfRange)?;
        let civil = DateTime::new(
            year,
            part(self.month),
            part(self.day),
            part(self.hour),
            part(self.minute),
            part(self.second.min(59)),
            0,
        )
        .map_err(|_| YearOutOfRange)?;
        let local = match self.offset {
            Some(offset) => Offset::from_seconds(offset)
                .and_then(|offset| offset.to_timestamp(civil))
                .map(|at| tz.to_datetime(at))
                .map_err(|_| YearOutOfRange)?,
            None => civil,
        };
        if (1..=9999).contains(&local.year()) {
            Ok(Some(local))
        } else {
            Err(YearOutOfRange)
        }
    }
}

/// 读取 `min..=max` 位数字。
fn number(text: &str, min: usize, max: usize) -> Option<(&str, i64)> {
    let digits = text
        .bytes()
        .take(max)
        .take_while(u8::is_ascii_digit)
        .count();
    if digits < min {
        return None;
    }
    let value = text[..digits].bytes().try_fold(0_i64, |n, b| {
        n.checked_mul(10)?.checked_add(i64::from(b - b'0'))
    })?;
    Some((&text[digits..], value))
}

/// 必须至少有一个空白，并跳过全部空白。
fn space(text: &str) -> Option<&str> {
    let rest = text.trim_start();
    (rest.len() < text.len()).then_some(rest)
}

/// 三个字母的英文缩写（忽略大小写，按字节比较）。
fn short_name(text: &str, names: &[&str]) -> Option<(usize, usize)> {
    let head = text.as_bytes().get(..3)?;
    names
        .iter()
        .position(|name| head.eq_ignore_ascii_case(name.as_bytes()))
        .map(|index| (index, 3))
}

const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

fn weekday(text: &str) -> Option<(&str, Weekday)> {
    let (index, len) = short_name(text, &WEEKDAYS)?;
    let weekday = Weekday::from_monday_zero_offset(i8::try_from(index).ok()?).ok()?;
    Some((&text[len..], weekday))
}

fn month(text: &str) -> Option<(&str, i64)> {
    let (index, len) = short_name(text, &MONTHS)?;
    Some((&text[len..], i64::try_from(index).ok()? + 1))
}

/// `±HH:MM`；`colon` 为真时时分之间必须有冒号，为假时不能有。
fn numeric_offset(text: &str, colon: bool) -> Option<(&str, i32)> {
    let (negative, rest) = if let Some(rest) = text.strip_prefix('+') {
        (false, rest)
    } else if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else {
        (true, text.strip_prefix('\u{2212}').filter(|_| colon)?)
    };
    let (rest, hours) = number(rest, 2, 2)?;
    let rest = if colon { rest.strip_prefix(':')? } else { rest };
    let (rest, minutes) = number(rest, 2, 2)?;
    if minutes > 59 {
        return None;
    }
    let seconds = i32::try_from(hours * 3600 + minutes * 60).ok()?;
    Some((rest, if negative { -seconds } else { seconds }))
}

/// RFC 3339；日期与时刻之间也可以是空格。
fn rfc3339(text: &str) -> Option<Fields> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 || !text.is_char_boundary(19) {
        return None;
    }
    let two = |at: usize| {
        let (a, b) = (bytes[at], bytes[at + 1]);
        (a.is_ascii_digit() && b.is_ascii_digit())
            .then(|| i64::from(a - b'0') * 10 + i64::from(b - b'0'))
    };
    let separators = bytes[4] == b'-'
        && bytes[7] == b'-'
        && matches!(bytes[10], b't' | b'T' | b' ')
        && bytes[13] == b':'
        && bytes[16] == b':';
    if !separators {
        return None;
    }
    let mut fields = Fields {
        year: two(0)? * 100 + two(2)?,
        month: two(5)?,
        day: two(8)?,
        hour: two(11)?,
        minute: two(14)?,
        second: two(17)?,
        ..Fields::default()
    };
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let (after, _) = number(fraction, 1, 9)?;
        rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    if let Some(after) = rest.strip_prefix(['Z', 'z']) {
        rest = after;
        fields.offset = Some(0);
    } else {
        let (after, offset) = numeric_offset(rest, true)?;
        rest = after;
        fields.offset = Some(offset);
    }
    if rest.is_empty() {
        fields.checked()
    } else {
        None
    }
}

/// RFC 2822 的时区：数字偏移、英文缩写或单字母军用时区（按 UTC 处理）。
fn offset_2822(text: &str) -> Option<(&str, i32)> {
    let letters = text.bytes().take_while(u8::is_ascii_alphabetic).count();
    if letters == 0 {
        return numeric_offset(text, false);
    }
    let (name, rest) = text.split_at(letters);
    let hours = match name.to_ascii_lowercase().as_str() {
        "gmt" | "ut" | "z" => 0,
        "edt" => -4,
        "est" | "cdt" => -5,
        "cst" | "mdt" => -6,
        "mst" | "pdt" => -7,
        "pst" => -8,
        name if name.len() == 1 && name != "j" => 0,
        _ => return None,
    };
    Some((rest, hours * 3600))
}

/// 跳过一段可嵌套的括号注释。
fn comment(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if !text.starts_with('(') {
        return None;
    }
    let (mut depth, mut escaped) = (0_usize, false);
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[index + 1..]);
                }
            }
            _ => {}
        }
    }
    None
}

fn rfc2822(text: &str) -> Option<Fields> {
    let mut fields = Fields::default();
    let mut rest = text.trim_start();
    if let Some((after, day)) = weekday(rest) {
        rest = after.strip_prefix(',')?;
        fields.weekday = Some(day);
    }
    (rest, fields.day) = number(rest.trim_start(), 1, 2)?;
    (rest, fields.month) = month(space(rest)?)?;
    let year_text = space(rest)?;
    let (after, year) = number(year_text, 2, usize::MAX)?;
    fields.year = match (year_text.len() - after.len(), year) {
        (2, 0..=49) => year + 2000,
        (2 | 3, _) => year + 1900,
        _ => year,
    };
    (rest, fields.hour) = number(space(after)?, 2, 2)?;
    rest = rest.trim_start().strip_prefix(':')?.trim_start();
    (rest, fields.minute) = number(rest, 2, 2)?;
    if let Some(after) = rest.trim_start().strip_prefix(':') {
        (rest, fields.second) = number(after, 2, 2)?;
    }
    let (after, offset) = offset_2822(space(rest)?)?;
    fields.offset = Some(offset);
    rest = after;
    while let Some(after) = comment(rest) {
        rest = after;
    }
    if rest.is_empty() {
        fields.checked()
    } else {
        None
    }
}

/// `NaiveDateTime::parse_from_str`：数字前可有空白，格式中的空白匹配任意个空白。
fn by_format(text: &str, format: &str) -> Option<Fields> {
    let mut fields = Fields::default();
    let mut rest = text;
    let mut items = format.chars();
    while let Some(item) = items.next() {
        if item != '%' {
            rest = if item == ' ' {
                rest.trim_start()
            } else {
                rest.strip_prefix(item)?
            };
            continue;
        }
        let spec = items.next()?;
        if spec == 'a' {
            let (after, day) = weekday(rest)?;
            fields.weekday = Some(day);
            rest = after;
            continue;
        }
        if spec == 'b' {
            (rest, fields.month) = month(rest)?;
            continue;
        }
        rest = rest.trim_start();
        let slot = match spec {
            'Y' => {
                let signed = rest
                    .strip_prefix('-')
                    .map(|r| (r, -1))
                    .or_else(|| rest.strip_prefix('+').map(|r| (r, 1)));
                let (after, year) = match signed {
                    Some((after, sign)) => {
                        let (after, year) = number(after, 1, usize::MAX)?;
                        (after, year * sign)
                    }
                    None => number(rest, 1, 4)?,
                };
                fields.year = year;
                rest = after;
                continue;
            }
            'm' => &mut fields.month,
            'd' => &mut fields.day,
            'H' => &mut fields.hour,
            'M' => &mut fields.minute,
            _ => &mut fields.second,
        };
        (rest, *slot) = number(rest, 1, 2)?;
    }
    if rest.is_empty() {
        fields.checked()
    } else {
        None
    }
}

/// 容错解析使用的日期规则（dateutil 的常用写法）；写法不认识时为 `None`。
///
/// 没有写明时区的按宿主本地时间处理；dateutil 不认识 `EST` 等缩写，同样当作没有时区。
pub(crate) fn lenient(text: &str) -> Option<ParsedTime> {
    let text = mp_config::py_strip(text);
    let parse = |text: &str| {
        ParsedTime::parse(text).or_else(|| {
            let formats = [
                "%Y-%m-%d %H:%M:%S",
                "%Y-%m-%d %H:%M",
                "%Y/%m/%d %H:%M:%S",
                "%Y/%m/%d %H:%M",
            ];
            let fields = formats.iter().find_map(|format| by_format(text, format))?;
            let part = |v: i64| i8::try_from(v).ok();
            let civil = DateTime::new(
                i16::try_from(fields.year).ok()?,
                part(fields.month)?,
                part(fields.day)?,
                part(fields.hour)?,
                part(fields.minute)?,
                part(fields.second)?,
                0,
            );
            Some(ParsedTime {
                civil: civil.ok()?,
                offset: None,
            })
        })
    };
    parse(text)
        .or_else(|| {
            let (rest, name) = text.rsplit_once(' ')?;
            let zone =
                (1..=5).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_uppercase());
            parse(rest.trim_end()).filter(|_| zone)
        })
        .filter(|parsed| parsed.civil.year() > 0)
}

/// `strftime("%Y-%m-%d %H:%M:%S")`。
pub(crate) fn text(at: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        at.year(),
        at.month(),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}
