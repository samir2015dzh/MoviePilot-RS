//! `APScheduler` 3.x `CronTrigger` 的移植（`apscheduler/triggers/cron/*`，3.11.x）。
//!
//! 语义与 `APScheduler` 相同，与常见 cron 实现不同的地方：
//!
//! - 所有字段同时满足才触发（日与星期是“且”，不是 Vixie cron 的“或”）。
//! - 星期从周一开始：`0` = 周一 … `6` = 周日（`from_crontab` 不做换算，`7` 非法）。
//! - 支持 `*`、`*/n`、`a`、`a-b`、`a-b/n`、逗号列表，月份与星期名称（不区分大小写，按前缀匹配，
//!   与 Python `re.match` 一致），日字段的 `last`、`1st mon`…`5th sun`、`last fri`。
//! - 计算在配置时区的墙上时间进行；字段进位按 `APScheduler` 先算墙上时间差再在 UTC 上相加，
//!   时间对象保留 Python 的 `fold` 与夏令时空档里的“虚构”墙上时间（见 [`PyDateTime`]）。
//!
//! 差异：数字只接受 ASCII 数字（Python 的 `\d` 与 `int()` 还接受其他 Unicode 数字）。

use std::fmt;
use std::sync::LazyLock;

use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use regex::Regex;

/// 带 `fold` 的墙上时间（Python 带 `tzinfo` 的 `datetime`）。
///
/// 夏令时空档里的墙上时间可以“虚构”存在：字段读取按墙上时间，换算瞬时按 PEP 495
/// （`fold=0` 取变换前的偏移，`fold=1` 取变换后的偏移）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyDateTime {
    /// 墙上时间（微秒精度）。
    pub civil: DateTime,
    /// PEP 495 `fold`。
    pub fold: bool,
}

impl PyDateTime {
    /// 瞬时转为时区内的墙上时间（Python `astimezone`）。
    #[must_use]
    pub fn from_timestamp(ts: Timestamp, tz: &TimeZone) -> Self {
        let civil = ts.to_zoned_datetime(tz.clone()).datetime();
        let fold = match tz.to_ambiguous_timestamp(civil).offset() {
            AmbiguousOffset::Fold { after, .. } => tz.to_offset(ts) == after,
            _ => false,
        };
        Self { civil, fold }
    }

    /// 墙上时间换算成瞬时。
    #[must_use]
    pub fn timestamp(&self, tz: &TimeZone) -> Timestamp {
        let offset = match tz.to_ambiguous_timestamp(self.civil).offset() {
            AmbiguousOffset::Unambiguous { offset } => offset,
            AmbiguousOffset::Gap { before, after } | AmbiguousOffset::Fold { before, after } => {
                if self.fold {
                    after
                } else {
                    before
                }
            }
        };
        offset
            .to_timestamp(self.civil)
            .unwrap_or(if self.civil.year() > 0 {
                Timestamp::MAX
            } else {
                Timestamp::MIN
            })
    }
}

const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// 字段（APScheduler `FIELD_NAMES` 顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldName {
    Year,
    Month,
    Day,
    Week,
    DayOfWeek,
    Hour,
    Minute,
    Second,
}

const FIELD_NAMES: [FieldName; 8] = [
    FieldName::Year,
    FieldName::Month,
    FieldName::Day,
    FieldName::Week,
    FieldName::DayOfWeek,
    FieldName::Hour,
    FieldName::Minute,
    FieldName::Second,
];

impl FieldName {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Year => "year",
            Self::Month => "month",
            Self::Day => "day",
            Self::Week => "week",
            Self::DayOfWeek => "day_of_week",
            Self::Hour => "hour",
            Self::Minute => "minute",
            Self::Second => "second",
        }
    }

    const fn min(self) -> i64 {
        match self {
            Self::Year => 1970,
            Self::Month | Self::Day | Self::Week => 1,
            Self::DayOfWeek | Self::Hour | Self::Minute | Self::Second => 0,
        }
    }

    const fn max(self) -> i64 {
        match self {
            Self::Year => 9999,
            Self::Month => 12,
            Self::Day => 31,
            Self::Week => 53,
            Self::DayOfWeek => 6,
            Self::Hour => 23,
            Self::Minute | Self::Second => 59,
        }
    }

    /// 非“真实”字段（周、星期）不能直接设置，只能通过推进日期满足。
    const fn real(self) -> bool {
        !matches!(self, Self::Week | Self::DayOfWeek)
    }

    /// `APScheduler` `DEFAULT_VALUES`。
    const fn default_expr(self) -> &'static str {
        match self {
            Self::Year | Self::Week | Self::DayOfWeek => "*",
            Self::Month | Self::Day => "1",
            Self::Hour | Self::Minute | Self::Second => "0",
        }
    }

    fn value(self, dt: DateTime) -> i64 {
        match self {
            Self::Year => i64::from(dt.year()),
            Self::Month => i64::from(dt.month()),
            Self::Day => i64::from(dt.day()),
            Self::Week => i64::from(dt.date().iso_week_date().week()),
            Self::DayOfWeek => i64::from(dt.date().weekday().to_monday_zero_offset()),
            Self::Hour => i64::from(dt.hour()),
            Self::Minute => i64::from(dt.minute()),
            Self::Second => i64::from(dt.second()),
        }
    }

    fn get_max(self, dt: DateTime) -> i64 {
        if self == Self::Day {
            i64::from(dt.date().days_in_month())
        } else {
            self.max()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Expr {
    /// `*` 或 `*/step`。
    All { step: Option<i64> },
    /// `a`、`a-b`、`a/step`、`a-b/step`，以及月份、星期名称区间（打印形式不同）。
    Range {
        first: i64,
        last: Option<i64>,
        step: Option<i64>,
        names: Option<&'static [&'static str]>,
    },
    /// `1st mon` … `last sun`。
    WeekdayPosition { option: usize, weekday: i64 },
    /// `last`。
    LastDayOfMonth,
}

static ALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\*(?:/(?P<step>\d+))?$").expect("正则"));
static RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<first>\d+)(?:-(?P<last>\d+))?(?:/(?P<step>\d+))?$").expect("正则")
});
static NAME_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?P<first>[a-z]+)(?:-(?P<last>[a-z]+))?").expect("正则"));
static POSITION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?P<option>1st|2nd|3rd|4th|5th|last) +(?P<weekday>(?:\d+|\w+))")
        .expect("正则")
});
static LAST_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^last").expect("正则"));
static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" *, *").expect("正则"));

const POSITION_OPTIONS: [&str; 6] = ["1st", "2nd", "3rd", "4th", "5th", "last"];

fn parse_int(text: &str) -> Result<i64, String> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid literal for int() with base 10: '{text}'"));
    }
    text.parse::<i64>().map_err(|e| e.to_string())
}

impl Expr {
    fn validate_range(&self, field: FieldName) -> Result<(), String> {
        let (min, max) = (field.min(), field.max());
        match self {
            Self::All { step } => {
                let range = max - min;
                if let Some(step) = step
                    && *step > range
                {
                    return Err(format!(
                        "the step value ({step}) is higher than the total range of the expression ({range})"
                    ));
                }
                Ok(())
            }
            Self::Range {
                first, last, step, ..
            } => {
                let range = max - min;
                if let Some(step) = step
                    && *step > range
                {
                    return Err(format!(
                        "the step value ({step}) is higher than the total range of the expression ({range})"
                    ));
                }
                if *first < min {
                    return Err(format!(
                        "the first value ({first}) is lower than the minimum value ({min})"
                    ));
                }
                if let Some(last) = last
                    && *last > max
                {
                    return Err(format!(
                        "the last value ({last}) is higher than the maximum value ({max})"
                    ));
                }
                // Python 的 `self.last or MAX` 把 0 当作未设置。
                let value_range = last.filter(|l| *l != 0).unwrap_or(max) - first;
                if let Some(step) = step
                    && *step > value_range
                {
                    return Err(format!(
                        "the step value ({step}) is higher than the total range of the expression ({value_range})"
                    ));
                }
                Ok(())
            }
            Self::WeekdayPosition { .. } | Self::LastDayOfMonth => Ok(()),
        }
    }

    fn next_value(&self, dt: DateTime, field: FieldName) -> Option<i64> {
        match self {
            Self::All { step } => {
                let minval = field.min();
                let maxval = field.get_max(dt);
                let start = field.value(dt).max(minval);
                let next = match step {
                    Some(step) => start + (step - (start - minval)).rem_euclid(*step),
                    None => start,
                };
                (next <= maxval).then_some(next)
            }
            Self::Range {
                first, last, step, ..
            } => {
                let startval = field.value(dt);
                let minval = field.min().max(*first);
                let maxval = match last {
                    Some(last) => field.get_max(dt).min(*last),
                    None => field.get_max(dt),
                };
                let mut next = minval.max(startval);
                if let Some(step) = step {
                    next += (step - (next - minval)).rem_euclid(*step);
                }
                (next <= maxval).then_some(next)
            }
            Self::WeekdayPosition { option, weekday } => {
                let first = Date::new(dt.year(), dt.month(), 1).ok()?;
                let first_wday = i64::from(first.weekday().to_monday_zero_offset());
                let last_day = i64::from(first.days_in_month());
                let mut first_hit = weekday - first_wday + 1;
                if first_hit <= 0 {
                    first_hit += 7;
                }
                let option = i64::try_from(*option).unwrap_or(0);
                let target = if option < 5 {
                    first_hit + option * 7
                } else {
                    first_hit + ((last_day - first_hit).div_euclid(7)) * 7
                };
                (target <= last_day && target >= i64::from(dt.day())).then_some(target)
            }
            Self::LastDayOfMonth => Some(i64::from(dt.date().days_in_month())),
        }
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All { step: Some(step) } => write!(f, "*/{step}"),
            Self::All { step: None } => f.write_str("*"),
            Self::Range {
                first,
                last,
                step,
                names: Some(names),
            } => {
                let offset = i64::from(names.len() == 12);
                let name = |v: i64| names[usize::try_from(v - offset).unwrap_or(0)];
                let _ = step;
                match last {
                    Some(last) if last != first => write!(f, "{}-{}", name(*first), name(*last)),
                    _ => f.write_str(name(*first)),
                }
            }
            Self::Range {
                first,
                last,
                step,
                names: None,
            } => {
                match last {
                    Some(last) if last != first => write!(f, "{first}-{last}")?,
                    _ => write!(f, "{first}")?,
                }
                if let Some(step) = step {
                    write!(f, "/{step}")?;
                }
                Ok(())
            }
            Self::WeekdayPosition { option, weekday } => write!(
                f,
                "{} {}",
                POSITION_OPTIONS[*option],
                WEEKDAYS[usize::try_from(*weekday).unwrap_or(0)]
            ),
            Self::LastDayOfMonth => f.write_str("last"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    name: FieldName,
    is_default: bool,
    exprs: Vec<Expr>,
}

fn name_index(names: &[&str], text: &str) -> Option<usize> {
    let lower = text.to_lowercase();
    names.iter().position(|n| *n == lower)
}

impl Field {
    fn compile(name: FieldName, exprs: &str, is_default: bool) -> Result<Self, String> {
        let mut compiled = Vec::new();
        for expr in SEPARATOR.split(exprs.trim()) {
            compiled.push(Self::compile_expr(name, expr)?);
        }
        Ok(Self {
            name,
            is_default,
            exprs: compiled,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn compile_expr(name: FieldName, expr: &str) -> Result<Expr, String> {
        let validate = |e: Expr| -> Result<Expr, String> {
            e.validate_range(name)
                .map_err(|err| format!("Error validating expression {}: {err}", py_repr(expr)))?;
            Ok(e)
        };
        if let Some(caps) = ALL_RE.captures(expr) {
            let step = caps
                .name("step")
                .map(|m| parse_int(m.as_str()))
                .transpose()?;
            if step == Some(0) {
                return Err("Increment must be higher than 0".into());
            }
            return validate(Expr::All { step });
        }
        if let Some(caps) = RANGE_RE.captures(expr) {
            let first = parse_int(&caps["first"])?;
            let mut last = caps
                .name("last")
                .map(|m| parse_int(m.as_str()))
                .transpose()?;
            let step = caps
                .name("step")
                .map(|m| parse_int(m.as_str()))
                .transpose()?;
            if step == Some(0) {
                return Err("Increment must be higher than 0".into());
            }
            if last.is_none() && step.is_none() {
                last = Some(first);
            }
            if let Some(l) = last
                && first > l
            {
                return Err(
                    "The minimum value in a range must not be higher than the maximum".into(),
                );
            }
            return validate(Expr::Range {
                first,
                last,
                step,
                names: None,
            });
        }
        let named = |names: &'static [&'static str],
                     offset: i64,
                     kind: &str|
         -> Result<Option<Expr>, String> {
            let Some(caps) = NAME_RANGE_RE.captures(expr) else {
                return Ok(None);
            };
            let first_text = &caps["first"];
            let first = name_index(names, first_text)
                .ok_or_else(|| format!("Invalid {kind} name \"{first_text}\""))?;
            let last = match caps.name("last") {
                Some(m) => Some(
                    name_index(names, m.as_str())
                        .ok_or_else(|| format!("Invalid {kind} name \"{}\"", m.as_str()))?,
                ),
                None => None,
            };
            let to_i = |v: usize| i64::try_from(v).unwrap_or(0) + offset;
            let first = to_i(first);
            let last = Some(last.map_or(first, to_i));
            if let Some(l) = last
                && first > l
            {
                return Err(
                    "The minimum value in a range must not be higher than the maximum".into(),
                );
            }
            validate(Expr::Range {
                first,
                last,
                step: None,
                names: Some(names),
            })
            .map(Some)
        };
        match name {
            FieldName::Month => {
                if let Some(e) = named(&MONTHS, 1, "month")? {
                    return Ok(e);
                }
            }
            FieldName::DayOfWeek => {
                if let Some(e) = named(&WEEKDAYS, 0, "weekday")? {
                    return Ok(e);
                }
            }
            FieldName::Day => {
                if let Some(caps) = POSITION_RE.captures(expr) {
                    let option =
                        name_index(&POSITION_OPTIONS, &caps["option"]).ok_or_else(|| {
                            format!("Invalid weekday position \"{}\"", &caps["option"])
                        })?;
                    let weekday = name_index(&WEEKDAYS, &caps["weekday"])
                        .ok_or_else(|| format!("Invalid weekday name \"{}\"", &caps["weekday"]))?;
                    return validate(Expr::WeekdayPosition {
                        option,
                        weekday: i64::try_from(weekday).unwrap_or(0),
                    });
                }
                if LAST_RE.is_match(expr) {
                    return validate(Expr::LastDayOfMonth);
                }
            }
            _ => {}
        }
        Err(format!(
            "Unrecognized expression \"{expr}\" for field \"{}\"",
            name.as_str()
        ))
    }

    fn next_value(&self, dt: DateTime) -> Option<i64> {
        let mut smallest: Option<i64> = None;
        for expr in &self.exprs {
            let value = expr.next_value(dt, self.name);
            // 与 Python 一致：smallest 为 None 时直接取本次结果（可能仍是 None）。
            if smallest.is_none() || value.is_some_and(|v| Some(v) < smallest) {
                smallest = value;
            }
        }
        smallest
    }
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.exprs.iter().map(ToString::to_string).collect();
        f.write_str(&parts.join(","))
    }
}

/// Python `repr(str)` 的简化形式（仅用于错误信息）。
fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "\\'"))
    }
}

/// cron 触发器（APScheduler `CronTrigger`，不支持 `start_date`/`end_date`/`jitter`）。
#[derive(Debug, Clone, PartialEq)]
pub struct CronTrigger {
    fields: Vec<Field>,
    tz: TimeZone,
}

impl CronTrigger {
    /// 由五段 crontab 表达式构造（APScheduler `CronTrigger.from_crontab`）。
    pub fn from_crontab(expr: &str, tz: TimeZone) -> Result<Self, String> {
        let values: Vec<&str> = expr.split_whitespace().collect();
        if values.len() != 5 {
            return Err(format!(
                "Wrong number of fields; got {}, expected 5",
                values.len()
            ));
        }
        Self::new(
            &[
                (FieldName::Minute, values[0]),
                (FieldName::Hour, values[1]),
                (FieldName::Day, values[2]),
                (FieldName::Month, values[3]),
                (FieldName::DayOfWeek, values[4]),
            ],
            tz,
        )
    }

    /// 按关键字字段构造（`year`、`month`、`day`、`week`、`day_of_week`、`hour`、`minute`、`second`）。
    pub fn from_fields(fields: &[(&str, &str)], tz: TimeZone) -> Result<Self, String> {
        let mut named = Vec::new();
        for (name, value) in fields {
            let field = FIELD_NAMES
                .iter()
                .copied()
                .find(|f| f.as_str() == *name)
                .ok_or_else(|| format!("未知的 cron 字段：{name}"))?;
            named.push((field, *value));
        }
        Self::new(&named, tz)
    }

    fn new(values: &[(FieldName, &str)], tz: TimeZone) -> Result<Self, String> {
        let mut remaining: Vec<(FieldName, &str)> = values.to_vec();
        let mut fields = Vec::new();
        let mut assign_defaults = false;
        for name in FIELD_NAMES {
            let field = if let Some(pos) = remaining.iter().position(|(n, _)| *n == name) {
                let (_, expr) = remaining.remove(pos);
                assign_defaults = remaining.is_empty();
                Field::compile(name, expr, false)?
            } else if assign_defaults {
                Field::compile(name, name.default_expr(), true)?
            } else {
                Field::compile(name, "*", true)?
            };
            fields.push(field);
        }
        Ok(Self { fields, tz })
    }

    /// 触发器时区。
    #[must_use]
    pub fn timezone(&self) -> &TimeZone {
        &self.tz
    }

    fn increment_field_value(
        &self,
        dateval: &PyDateTime,
        mut fieldnum: isize,
    ) -> (PyDateTime, isize) {
        let mut values: [i64; 8] = [0; 8];
        let mut i: isize = 0;
        let len = isize::try_from(self.fields.len()).unwrap_or(8);
        while i < len {
            let index = usize::try_from(i).unwrap_or(0);
            let field = &self.fields[index];
            if !field.name.real() {
                if i == fieldnum {
                    fieldnum -= 1;
                    i -= 1;
                } else {
                    i += 1;
                }
                continue;
            }
            match i.cmp(&fieldnum) {
                std::cmp::Ordering::Less => {
                    values[index] = field.name.value(dateval.civil);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    values[index] = field.name.min();
                    i += 1;
                }
                std::cmp::Ordering::Equal => {
                    let value = field.name.value(dateval.civil);
                    let maxval = field.name.get_max(dateval.civil);
                    if value == maxval {
                        fieldnum -= 1;
                        i -= 1;
                        // 年份也已到头：永远不会触发（如 2 月 31 日），交给调用方结束查找。
                        if i < 0 {
                            return (dateval.clone(), -1);
                        }
                    } else {
                        values[index] = value + 1;
                        i += 1;
                    }
                }
            }
        }
        let Some(target) = civil_from(&values, 0) else {
            return (dateval.clone(), -1);
        };
        // APScheduler：墙上时间差加到 UTC 瞬时上（`datetime_utc_add`）。
        let naive_old = dateval.civil;
        let difference = target.duration_since(naive_old);
        let instant = dateval
            .timestamp(&self.tz)
            .checked_add(difference)
            .unwrap_or(Timestamp::MAX);
        (PyDateTime::from_timestamp(instant, &self.tz), fieldnum)
    }

    fn set_field_value(
        &self,
        dateval: &PyDateTime,
        fieldnum: usize,
        new_value: i64,
    ) -> Option<PyDateTime> {
        let mut values: [i64; 8] = [0; 8];
        for (i, field) in self.fields.iter().enumerate() {
            if field.name.real() {
                values[i] = match i.cmp(&fieldnum) {
                    std::cmp::Ordering::Less => field.name.value(dateval.civil),
                    std::cmp::Ordering::Greater => field.name.min(),
                    std::cmp::Ordering::Equal => new_value,
                };
            }
        }
        Some(PyDateTime {
            civil: civil_from(&values, 0)?,
            fold: dateval.fold,
        })
    }

    /// 下一次触发时间（APScheduler `get_next_fire_time`），没有时返回 `None`。
    #[must_use]
    pub fn next_fire_time(&self, previous: Option<Timestamp>, now: Timestamp) -> Option<Timestamp> {
        let start = match previous {
            Some(previous) => {
                let plus = previous.checked_add(SignedDuration::from_micros(1)).ok()?;
                let start = now.min(plus);
                if start == previous {
                    start.checked_add(SignedDuration::from_micros(1)).ok()?
                } else {
                    start
                }
            }
            None => now,
        };
        // datetime_ceil：有微秒时进到下一秒。
        let micros = start.subsec_microsecond();
        let start = if micros > 0 {
            start
                .checked_add(SignedDuration::from_micros(1_000_000 - i64::from(micros)))
                .ok()?
        } else {
            start
        };
        let start = Timestamp::from_second(start.as_second()).ok()?;
        let mut next_date = PyDateTime::from_timestamp(start, &self.tz);
        let len = isize::try_from(self.fields.len()).unwrap_or(8);
        let mut fieldnum: isize = 0;
        let mut guard = 0u32;
        while (0..len).contains(&fieldnum) {
            guard += 1;
            if guard > 100_000 {
                return None;
            }
            let index = usize::try_from(fieldnum).unwrap_or(0);
            let field = &self.fields[index];
            let curr_value = field.name.value(next_date.civil);
            match field.next_value(next_date.civil) {
                None => {
                    (next_date, fieldnum) = self.increment_field_value(&next_date, fieldnum - 1);
                }
                Some(next_value) if next_value > curr_value => {
                    if field.name.real() {
                        next_date = self.set_field_value(&next_date, index, next_value)?;
                        fieldnum += 1;
                    } else {
                        (next_date, fieldnum) = self.increment_field_value(&next_date, fieldnum);
                    }
                }
                Some(_) => fieldnum += 1,
            }
        }
        (fieldnum >= 0).then(|| next_date.timestamp(&self.tz))
    }
}

fn civil_from(values: &[i64; 8], _unused: u8) -> Option<DateTime> {
    // 下标与 FIELD_NAMES 对应：0 year 1 month 2 day 5 hour 6 minute 7 second。
    let year = i16::try_from(values[0]).ok()?;
    let month = i8::try_from(values[1]).ok()?;
    let day = i8::try_from(values[2]).ok()?;
    let hour = i8::try_from(values[5]).ok()?;
    let minute = i8::try_from(values[6]).ok()?;
    let second = i8::try_from(values[7]).ok()?;
    DateTime::new(year, month, day, hour, minute, second, 0).ok()
}

impl fmt::Display for CronTrigger {
    /// `APScheduler` `str(trigger)`：`cron[minute='0', hour='3']`。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let options: Vec<String> = self
            .fields
            .iter()
            .filter(|field| !field.is_default)
            .map(|field| format!("{}='{field}'", field.name.as_str()))
            .collect();
        write!(f, "cron[{}]", options.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shanghai() -> TimeZone {
        TimeZone::get("Asia/Shanghai").unwrap()
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn daily_backup() {
        let trigger = CronTrigger::from_crontab("0 3 * * *", shanghai()).unwrap();
        let next = trigger
            .next_fire_time(None, at("2026-12-07T10:00:00+08:00"))
            .unwrap();
        assert_eq!(next, at("2026-12-08T03:00:00+08:00"));
        assert_eq!(
            trigger.to_string(),
            "cron[month='*', day='*', day_of_week='*', hour='3', minute='0']"
        );
    }

    /// 语法正确、但日期不存在的表达式没有下一次触发，不能一直找下去。
    #[test]
    fn impossible_dates_never_fire() {
        for expression in ["0 0 31 2 *", "0 0 30 2 *", "0 0 31 4 *", "0 0 31 2,4,6 *"] {
            let trigger = CronTrigger::from_crontab(expression, shanghai()).unwrap();
            let now = at("2026-12-29T10:00:00+08:00");
            assert_eq!(trigger.next_fire_time(None, now), None, "{expression}");
        }
        let leap = CronTrigger::from_crontab("0 0 29 2 *", shanghai()).unwrap();
        let next = leap.next_fire_time(None, at("2026-12-29T10:00:00+08:00"));
        assert_eq!(next, Some(at("2028-02-29T00:00:00+08:00")));
    }

    #[test]
    fn weekday_zero_is_monday() {
        // 2026-12-07 是周一。
        let trigger = CronTrigger::from_crontab("30 1 * * 0", shanghai()).unwrap();
        let next = trigger
            .next_fire_time(None, at("2026-12-07T02:00:00+08:00"))
            .unwrap();
        assert_eq!(next, at("2026-12-14T01:30:00+08:00"));
    }

    #[test]
    fn rejects_invalid() {
        let err = CronTrigger::from_crontab("61 * * * *", shanghai()).unwrap_err();
        assert_eq!(
            err,
            "Error validating expression '61': the last value (61) is higher than the maximum value (59)"
        );
        assert!(CronTrigger::from_crontab("* * * *", shanghai()).is_err());
        let err = CronTrigger::from_crontab("x * * * *", shanghai()).unwrap_err();
        assert_eq!(err, "Unrecognized expression \"x\" for field \"minute\"");
    }
}
