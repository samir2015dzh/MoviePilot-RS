//! 日志行格式：Python `logging.Formatter` 的 `%` 风格模板与时间字段。
//!
//! 只支持本项目日志记录上有意义的属性：`name`、`levelname`、`levelno`、`asctime`、`msecs`、
//! `created`、`message`、`correlation_id`、`process`，以及控制台专有的 `leveltext`。
//! 转换符支持 `s`、`d`、`i`、`f`/`F`，标志 `-`、`0`、`+`、空格、`#`，宽度与精度（不支持 `*`）。

use std::fmt;

use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use mp_config::float_repr;

use crate::level::{CRITICAL, DEBUG, ERROR, INFO, WARNING, level_name};

/// 默认控制台格式（`LOG_CONSOLE_FORMAT`）。
pub const DEFAULT_CONSOLE_FORMAT: &str =
    "%(leveltext)s[%(name)s] %(asctime)s [%(correlation_id)s] %(message)s";
/// 默认文件格式（`LOG_FILE_FORMAT`）。
pub const DEFAULT_FILE_FORMAT: &str =
    "【%(levelname)s】%(asctime)s [%(correlation_id)s] - %(message)s";

/// 模板用于哪一路输出：文件记录没有 `leveltext`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// 控制台
    Console,
    /// 文件
    File,
}

/// 模板无法使用的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError(pub String);

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FormatError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Name,
    LevelName,
    LevelNo,
    AscTime,
    Msecs,
    Created,
    Message,
    CorrelationId,
    LevelText,
    Process,
}

impl Key {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "name" => Self::Name,
            "levelname" => Self::LevelName,
            "levelno" => Self::LevelNo,
            "asctime" => Self::AscTime,
            "msecs" => Self::Msecs,
            "created" => Self::Created,
            "message" => Self::Message,
            "correlation_id" => Self::CorrelationId,
            "leveltext" => Self::LevelText,
            "process" => Self::Process,
            _ => return None,
        })
    }

    fn is_text(self) -> bool {
        matches!(
            self,
            Self::Name
                | Self::LevelName
                | Self::AscTime
                | Self::Message
                | Self::CorrelationId
                | Self::LevelText
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conv {
    Str,
    Int,
    Float,
}

#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
struct Flags {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
}

#[derive(Debug, Clone)]
struct Field {
    key: Key,
    flags: Flags,
    width: Option<usize>,
    precision: Option<usize>,
    conv: Conv,
}

#[derive(Debug, Clone)]
enum Part {
    Text(String),
    Field(Field),
}

/// 解析后的 `%` 风格模板。
#[derive(Debug, Clone)]
pub struct LogFormat {
    source: String,
    parts: Vec<Part>,
}

/// 一条日志记录中可供模板引用的属性。
#[derive(Debug, Clone)]
pub struct Record<'a> {
    /// 日志器名称：控制台为 `moviepilot` 或 `plugins/<插件>`，文件记录为空串
    pub name: &'a str,
    /// 等级数值
    pub level: u8,
    /// 创建时间（Unix 秒，浮点）
    pub created: f64,
    /// 毫秒部分（浮点，见 [`file_times`]、[`console_times`]）
    pub msecs: f64,
    /// `asctime`：`%Y-%m-%d %H:%M:%S,mmm`
    pub asctime: &'a str,
    /// 消息正文
    pub message: &'a str,
    /// 关联 ID，无请求上下文时为 `-`
    pub correlation_id: &'a str,
    /// 控制台的彩色等级文本，文件记录为 `None`
    pub leveltext: Option<&'a str>,
    /// 进程号
    pub process: u32,
}

impl LogFormat {
    /// 解析模板；与 `logging.Formatter(validate=True)` 一样要求至少有一个 `%(...)` 字段。
    /// 不支持的属性、转换符或文本属性配数值转换符都报错（Python 会在每条日志格式化时出错并丢弃记录）。
    pub fn parse(source: &str, target: Target) -> Result<Self, FormatError> {
        let err = |msg: String| FormatError(format!("日志格式 '{source}' 无效：{msg}"));
        let mut parts = Vec::new();
        let mut text = String::new();
        let mut chars = source.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '%' {
                text.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => text.push('%'),
                Some('(') => {
                    let mut name = String::new();
                    loop {
                        match chars.next() {
                            Some(')') => break,
                            Some(c) => name.push(c),
                            None => return Err(err("缺少右括号".into())),
                        }
                    }
                    let key =
                        Key::parse(&name).ok_or_else(|| err(format!("不支持的属性 {name}")))?;
                    if key == Key::LevelText && target == Target::File {
                        return Err(err("文件日志没有 leveltext 属性".into()));
                    }
                    let mut flags = Flags::default();
                    while let Some(&c) = chars.peek() {
                        match c {
                            '-' => flags.left = true,
                            '0' => flags.zero = true,
                            '+' => flags.plus = true,
                            ' ' => flags.space = true,
                            '#' => {}
                            _ => break,
                        }
                        chars.next();
                    }
                    let digits = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                        let mut value: Option<usize> = None;
                        while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                            value = Some(
                                value
                                    .unwrap_or(0)
                                    .saturating_mul(10)
                                    .saturating_add(d as usize),
                            );
                            chars.next();
                        }
                        value
                    };
                    let width = digits(&mut chars);
                    let precision = if chars.peek() == Some(&'.') {
                        chars.next();
                        Some(digits(&mut chars).unwrap_or(0))
                    } else {
                        None
                    };
                    while matches!(chars.peek(), Some('h' | 'l' | 'L')) {
                        chars.next();
                    }
                    let conv = match chars.next() {
                        Some('s') => Conv::Str,
                        Some('d' | 'i') => Conv::Int,
                        Some('f' | 'F') => Conv::Float,
                        Some(other) => return Err(err(format!("不支持的转换符 {other}"))),
                        None => return Err(err("格式不完整".into())),
                    };
                    if key.is_text() && conv != Conv::Str {
                        return Err(err(format!("{name} 是文本，不能用数值转换")));
                    }
                    if !text.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut text)));
                    }
                    parts.push(Part::Field(Field {
                        key,
                        flags,
                        width,
                        precision,
                        conv,
                    }));
                }
                _ => return Err(err("只支持 %(属性)转换符 与 %%".into())),
            }
        }
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }
        if !parts.iter().any(|p| matches!(p, Part::Field(_))) {
            return Err(err("没有任何 %(属性) 字段".into()));
        }
        Ok(Self {
            source: source.to_owned(),
            parts,
        })
    }

    /// 默认格式（必定可以解析）。
    #[must_use]
    pub fn default_for(target: Target) -> Self {
        let source = match target {
            Target::Console => DEFAULT_CONSOLE_FORMAT,
            Target::File => DEFAULT_FILE_FORMAT,
        };
        Self::parse(source, target).unwrap_or_else(|_| unreachable!("默认日志格式无效"))
    }

    /// 模板原文。
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// 渲染一条记录（不含行尾换行）。
    #[must_use]
    pub fn render(&self, record: &Record<'_>) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => out.push_str(text),
                Part::Field(field) => render_field(&mut out, field, record),
            }
        }
        out
    }
}

enum Value<'a> {
    Text(&'a str),
    Int(i64),
    Float(f64),
}

fn render_field(out: &mut String, field: &Field, record: &Record<'_>) {
    let level_name = level_name(record.level);
    let value = match field.key {
        Key::Name => Value::Text(record.name),
        Key::LevelName => Value::Text(&level_name),
        Key::LevelNo => Value::Int(i64::from(record.level)),
        Key::AscTime => Value::Text(record.asctime),
        Key::Msecs => Value::Float(record.msecs),
        Key::Created => Value::Float(record.created),
        Key::Message => Value::Text(record.message),
        Key::CorrelationId => Value::Text(record.correlation_id),
        Key::LevelText => Value::Text(record.leveltext.unwrap_or_default()),
        Key::Process => Value::Int(i64::from(record.process)),
    };
    let body = match (field.conv, value) {
        (Conv::Str, Value::Text(text)) => {
            let text: String = match field.precision {
                Some(p) => text.chars().take(p).collect(),
                None => text.to_owned(),
            };
            return pad(out, &text, field, false);
        }
        (Conv::Str, Value::Int(v)) => v.to_string(),
        (Conv::Str, Value::Float(v)) => float_repr(v),
        // 解析时已排除文本配数值转换。
        (Conv::Int | Conv::Float, Value::Text(_)) => String::new(),
        (Conv::Int, Value::Int(v)) => int_body(v, field),
        #[allow(clippy::cast_possible_truncation)]
        (Conv::Int, Value::Float(v)) => int_body(v.trunc() as i64, field),
        #[allow(clippy::cast_precision_loss)]
        (Conv::Float, Value::Int(v)) => float_body(v as f64, field),
        (Conv::Float, Value::Float(v)) => float_body(v, field),
    };
    pad(out, &body, field, true);
}

fn sign(negative: bool, field: &Field) -> &'static str {
    if negative {
        "-"
    } else if field.flags.plus {
        "+"
    } else if field.flags.space {
        " "
    } else {
        ""
    }
}

fn int_body(v: i64, field: &Field) -> String {
    let mut digits = v.unsigned_abs().to_string();
    if let Some(p) = field.precision
        && digits.len() < p
    {
        digits = format!("{}{digits}", "0".repeat(p - digits.len()));
    }
    format!("{}{digits}", sign(v < 0, field))
}

fn float_body(v: f64, field: &Field) -> String {
    let precision = field.precision.unwrap_or(6);
    format!(
        "{}{:.*}",
        sign(v.is_sign_negative() && v != 0.0, field),
        precision,
        v.abs()
    )
}

fn pad(out: &mut String, body: &str, field: &Field, numeric: bool) {
    let len = body.chars().count();
    let fill = field.width.unwrap_or(0).saturating_sub(len);
    if fill == 0 {
        out.push_str(body);
    } else if field.flags.left {
        out.push_str(body);
        out.extend(std::iter::repeat_n(' ', fill));
    } else if numeric && field.flags.zero {
        let sign_len = body
            .chars()
            .next()
            .filter(|c| matches!(c, '-' | '+' | ' '))
            .map_or(0, char::len_utf8);
        out.push_str(&body[..sign_len]);
        out.extend(std::iter::repeat_n('0', fill));
        out.push_str(&body[sign_len..]);
    } else {
        out.extend(std::iter::repeat_n(' ', fill));
        out.push_str(body);
    }
}

/// 控制台等级文本（Python `CustomFormatter`）：`click.style(levelname + ":")` 加对齐空格。
#[must_use]
pub fn leveltext(level: u8) -> String {
    let name = level_name(level);
    let color = match level {
        DEBUG => Some(36),
        INFO => Some(32),
        WARNING => Some(33),
        ERROR => Some(31),
        CRITICAL => Some(91),
        _ => None,
    };
    let pad = " ".repeat(8usize.saturating_sub(name.chars().count()));
    match color {
        Some(code) => format!("\x1b[{code}m{name}:\x1b[0m{pad}"),
        None => format!("{name}:{pad}"),
    }
}

fn local_seconds(seconds: i64, tz: &TimeZone) -> String {
    Timestamp::from_second(seconds)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(tz.clone())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// 由 `(created, msecs)` 推导 `asctime`：`time.localtime(created)` 向下取整到秒，毫秒按 `%03d` 截断。
#[allow(clippy::cast_possible_truncation)]
fn asctime(created: f64, msecs: f64, tz: &TimeZone) -> String {
    format!(
        "{},{:03}",
        local_seconds(created.floor() as i64, tz),
        msecs.trunc() as i64
    )
}

/// 文件记录的时间字段 `(created, msecs, asctime)`。
///
/// Python 的文件日志用 `datetime.now().timestamp()`（微秒精度的浮点秒），毫秒取
/// `(created - int(created)) * 1000` 后截断，因此会出现 `2.007` 秒记成 `,006` 这样的浮点误差，
/// 这里按同样的浮点运算复刻。
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn file_times(ts: &ZonedDateTime) -> (f64, f64, String) {
    let instant = ts.timestamp();
    let created = instant.as_second() as f64 + f64::from(instant.subsec_microsecond()) / 1e6;
    let msecs = (created - created.trunc()) * 1000.0;
    (created, msecs, asctime(created, msecs, ts.time_zone()))
}

/// 控制台记录的时间字段 `(created, msecs, asctime)`（Python 3.14 `LogRecord`）。
///
/// `created = time_ns() / 1e9`，`msecs = (ns % 1e9) // 1e6`；若 `created` 因浮点进位跨到下一秒，
/// 毫秒记为 0（因此 `.999999999` 秒会显示成下一秒的 `,000`）。
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::float_cmp
)]
pub fn console_times(ts: &ZonedDateTime) -> (f64, f64, String) {
    let ns = ts.timestamp().as_nanosecond();
    let created = ns as f64 / 1e9;
    let mut msecs = (ns.rem_euclid(1_000_000_000) / 1_000_000) as f64;
    if msecs == 999.0 && i128::from(created.trunc() as i64) != ns.div_euclid(1_000_000_000) {
        msecs = 0.0;
    }
    (created, msecs, asctime(created, msecs, ts.time_zone()))
}
