//! 与 jinja2 默认 `Template(...)` 语义对齐的模板引擎（基于 minijinja）。
//!
//! Python 版用 `jinja2.Template(template_string).render(context)` 渲染命名模板：默认 `Undefined`
//! （输出为空、可迭代、取属性报错）、不转义 HTML、去掉末尾一个换行、值按 Python `str()` 输出。
//! 这里在 minijinja 上补齐这些差异：
//!
//! - 输出：`None`、`True`/`False`、浮点数（`8.0`、`0.3333333333333333`）、列表与字典按 Python
//!   `str()`/`repr()` 输出。
//! - 过滤器：`default`/`d`（只替换未定义值，`boolean=true` 时也替换假值）、`int`（Python `int()`，
//!   失败回退 `int(float())`，再失败取默认值；未定义值报错）、`string`、`format`（Python `%` 格式化）、
//!   `round`（银行家舍入）、`abs`、`length`/`count`、`truncate`（jinja2 的 `leeway=5` 规则）、
//!   `lower`/`upper`/`title`/`capitalize`/`trim`/`replace`（含次数）、`first`/`last`、`join`。
//! - 方法：字符串的 `zfill`、`format`（Python `str.format` 的常用子集），其余交给
//!   `minijinja-contrib` 的 Python 兼容方法（`split`、`startswith`、`upper`、`replace`、`strip` 等）。
//! - 错误：未知过滤器/测试报 jinja2 同款消息（`No filter named 'x'.`），语法错误与运行期错误保留
//!   minijinja 的说明文字。
//!
//! 已知差异（契约里固定为“仍与 Python 不同”）：不支持字符串的 `%` 运算符（`'%02d' % x`）；
//! `~` 拼接时 `None`、布尔值写成 minijinja 的 `none`/`true`；错误消息文字与 jinja2 不同（只保证同样报错）。

use std::fmt::Write as _;
use std::sync::LazyLock;

use minijinja::value::{Rest, Value, ValueKind, from_args};
use minijinja::{AutoEscape, Environment, Error, ErrorKind, State};

/// 模板渲染错误，`kind` 取 jinja2 的异常类型名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateError {
    /// jinja2 异常类型名（`TemplateSyntaxError`、`TemplateAssertionError`、`UndefinedError`、`TypeError`、
    /// `ValueError`）。
    pub kind: &'static str,
    /// 错误说明（未知过滤器/测试与 jinja2 一致，其余为 minijinja 的说明）。
    pub message: String,
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TemplateError {}

impl From<Error> for TemplateError {
    fn from(error: Error) -> Self {
        let detail = error.detail().unwrap_or_default().to_owned();
        let (kind, message) = match error.kind() {
            ErrorKind::SyntaxError | ErrorKind::BadEscape => ("TemplateSyntaxError", detail),
            ErrorKind::UnknownFilter => (
                "TemplateAssertionError",
                unknown_name(&detail, "filter")
                    .map_or(detail.clone(), |name| format!("No filter named '{name}'.")),
            ),
            ErrorKind::UnknownTest => (
                "TemplateAssertionError",
                unknown_name(&detail, "test")
                    .map_or(detail.clone(), |name| format!("No test named '{name}'.")),
            ),
            ErrorKind::UndefinedError | ErrorKind::UnknownMethod => ("UndefinedError", detail),
            ErrorKind::InvalidOperation
            | ErrorKind::MissingArgument
            | ErrorKind::TooManyArguments
            | ErrorKind::UnknownFunction => ("TypeError", detail),
            _ => ("ValueError", detail),
        };
        let message = if message.is_empty() {
            error.kind().to_string()
        } else {
            message
        };
        Self { kind, message }
    }
}

/// 从 `filter x is unknown` 中取出名称。
fn unknown_name<'a>(detail: &'a str, what: &str) -> Option<&'a str> {
    detail
        .strip_prefix(what)?
        .strip_prefix(' ')?
        .strip_suffix(" is unknown")
}

static ENV: LazyLock<Environment<'static>> = LazyLock::new(environment);

/// 构造与 jinja2 默认环境对齐的 minijinja 环境。
fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.set_formatter(|out, state, value| {
        charge(state, value)?;
        out.write_str(&py_str(value)).map_err(Error::from)
    });
    env.set_unknown_method_callback(unknown_method);
    env.add_filter("default", default_filter);
    env.add_filter("d", default_filter);
    env.add_filter("int", int_filter);
    env.add_filter("string", string_filter);
    env.add_filter("format", format_filter);
    env.add_filter("round", round_filter);
    env.add_filter("abs", abs_filter);
    env.add_filter("length", length_filter);
    env.add_filter("count", length_filter);
    env.add_filter("truncate", truncate_filter);
    env.add_filter("lower", |s: &State, v: &Value| {
        text_filter(s, v, str::to_lowercase)
    });
    env.add_filter("upper", |s: &State, v: &Value| {
        text_filter(s, v, str::to_uppercase)
    });
    env.add_filter("title", |s: &State, v: &Value| {
        text_filter(s, v, title_case)
    });
    env.add_filter("capitalize", |s: &State, v: &Value| {
        text_filter(s, v, capitalize)
    });
    env.add_filter("trim", trim_filter);
    env.add_filter("replace", replace_filter);
    env.add_filter("first", |s: &State, v: &Value| edge_filter(s, v, true));
    env.add_filter("last", |s: &State, v: &Value| edge_filter(s, v, false));
    env.add_filter("join", join_filter);
    env
}

/// 以 jinja2 语义渲染模板。
pub fn render(template: &str, context: Value) -> Result<String, TemplateError> {
    let template = ENV.template_from_str(template)?;
    Ok(template.render(context)?)
}

/// 沙箱渲染的指令与数据预算（1 单位约为一条指令或 64 字节数据），耗尽即报错，死循环与成倍放大都会停下。
const SANDBOX_FUEL: u64 = 500_000;
/// 沙箱渲染的模板长度上限（字节）。
const SANDBOX_TEMPLATE_BYTES: usize = 64 * 1024;
/// 沙箱渲染的结果长度上限（字节）。
const SANDBOX_OUTPUT_BYTES: usize = 256 * 1024;
/// 沙箱渲染的宏递归上限。
const SANDBOX_RECURSION: usize = 32;
/// 单次过滤器或方法产生的文本上限（字节）；格式化的宽度与精度另取 [`MAX_FIELD_WIDTH`]。
const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// 格式化的宽度与精度上限。
const MAX_FIELD_WIDTH: usize = 10_000;

/// 沙箱环境：没有模板加载器（不能读文件、不能包含其他模板），只多出运行预算。
static SANDBOX: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = environment();
    env.set_fuel(Some(SANDBOX_FUEL));
    env.set_recursion_limit(SANDBOX_RECURSION);
    env
});

/// 渲染用户配置的模板：语义同 [`render`]，另限制模板长度、运行预算、递归与结果长度，超出时报错。
///
/// 预算只约束模板自身的工作量；调用方应放在阻塞线程里执行。
pub fn render_sandboxed(template: &str, context: Value) -> Result<String, TemplateError> {
    let too_large = |what: &str| TemplateError {
        kind: "ValueError",
        message: format!("{what}超出长度限制"),
    };
    if template.len() > SANDBOX_TEMPLATE_BYTES {
        return Err(too_large("模板"));
    }
    let text = SANDBOX.template_from_str(template)?.render(context)?;
    if text.len() > SANDBOX_OUTPUT_BYTES {
        return Err(too_large("模板渲染结果"));
    }
    Ok(text)
}

/// 有运行预算时，把一个值转成文本前先按节点数与字符串长度计费：同一列表可以被反复引用，展开后的大小远超它占用的内存。
fn charge(state: &State, value: &Value) -> Result<(), Error> {
    if state.fuel_levels().is_none() {
        return Ok(());
    }
    charge_nodes(state, value)
}

fn charge_nodes(state: &State, value: &Value) -> Result<(), Error> {
    match value.kind() {
        ValueKind::String => {
            state.consume_fuel(1 + value.as_str().unwrap_or_default().len() as u64 / 64)
        }
        ValueKind::Seq | ValueKind::Iterable => {
            state.consume_fuel(1)?;
            value
                .try_iter()?
                .try_for_each(|item| charge_nodes(state, &item))
        }
        ValueKind::Map => {
            state.consume_fuel(1)?;
            value.try_iter()?.try_for_each(|key| {
                charge_nodes(state, &key)?;
                charge_nodes(state, &value.get_item(&key).unwrap_or_default())
            })
        }
        _ => state.consume_fuel(1),
    }
}

/// 即将产生的文本不得超过上限。
fn check_text_size(bytes: Option<usize>) -> Result<(), Error> {
    if bytes.is_some_and(|bytes| bytes <= MAX_TEXT_BYTES) {
        Ok(())
    } else {
        Err(type_error("result is too large"))
    }
}

/// 格式化的宽度或精度不得超过上限。
fn check_field_width(width: usize) -> Result<(), Error> {
    if width <= MAX_FIELD_WIDTH {
        Ok(())
    } else {
        Err(type_error("Too many decimal digits in format string"))
    }
}

/// JSON 值转模板值（对象保持键顺序）。
#[must_use]
pub fn json_value(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::from(()),
        serde_json::Value::Bool(b) => Value::from(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from(i)
            } else if let Some(u) = n.as_u64() {
                Value::from(u)
            } else {
                Value::from(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        serde_json::Value::String(s) => Value::from(s.as_str()),
        serde_json::Value::Array(items) => {
            Value::from(items.iter().map(json_value).collect::<Vec<_>>())
        }
        serde_json::Value::Object(map) => Value::from_object(
            map.iter()
                .map(|(k, v)| (Value::from(k.as_str()), json_value(v)))
                .collect::<indexmap::IndexMap<Value, Value>>(),
        ),
    }
}

/// Python `str(value)`（未定义值为空串）。
#[must_use]
pub fn py_str(value: &Value) -> String {
    match value.kind() {
        ValueKind::Undefined => String::new(),
        ValueKind::String => value.as_str().unwrap_or_default().to_owned(),
        _ => py_repr(value),
    }
}

/// Python `repr(value)`。
fn py_repr(value: &Value) -> String {
    match value.kind() {
        ValueKind::Undefined => String::new(),
        ValueKind::None => "None".into(),
        ValueKind::Bool => if value.is_true() { "True" } else { "False" }.into(),
        ValueKind::Number => number_str(value),
        ValueKind::String => mp_media::text::py_repr(&serde_json::Value::String(
            value.as_str().unwrap_or_default().to_owned(),
        )),
        ValueKind::Seq | ValueKind::Iterable => {
            let items: Vec<String> = value
                .try_iter()
                .map(|iter| iter.map(|item| py_repr(&item)).collect())
                .unwrap_or_default();
            format!("[{}]", items.join(", "))
        }
        ValueKind::Map => {
            let mut out = String::from("{");
            if let Ok(keys) = value.try_iter() {
                for (index, key) in keys.enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    let item = value.get_item(&key).unwrap_or_default();
                    let _ = write!(out, "{}: {}", py_repr(&key), py_repr(&item));
                }
            }
            out.push('}');
            out
        }
        _ => value.to_string(),
    }
}

/// 数字按 Python 输出：整数原样，浮点数用最短往返表示并保留 `.0`。
fn number_str(value: &Value) -> String {
    if value.is_integer() {
        value.to_string()
    } else {
        mp_core::pyjson::float_repr(f64::try_from(value.clone()).unwrap_or(f64::NAN))
    }
}

fn undefined_error(what: &str) -> Error {
    Error::new(
        ErrorKind::UndefinedError,
        format!("{what} of undefined value"),
    )
}

fn type_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidOperation, message.into())
}

/// `default(value, default_value='', boolean=False)`。
fn default_filter(value: &Value, default: Option<Value>, boolean: Option<bool>) -> Value {
    let replace = value.is_undefined() || (boolean.unwrap_or(false) && !value.is_true());
    if replace {
        default.unwrap_or_else(|| Value::from(""))
    } else {
        value.clone()
    }
}

/// Python `int(text, 10)`：允许首尾空白、正负号与数字间单个下划线。
fn parse_py_int(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let value: i64 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -value } else { value })
}

/// Python `float(text)` 的常用子集（不接受 `inf`/`nan` 之外的特殊写法）。
fn parse_py_float(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() || text.contains("__") {
        return None;
    }
    text.replace('_', "").parse::<f64>().ok()
}

#[allow(clippy::cast_possible_truncation)]
fn float_to_int(value: f64) -> Option<i64> {
    value.is_finite().then(|| value.trunc() as i64)
}

/// `int(value, default=0, base=10)`。
fn int_filter(value: &Value, default: Option<Value>) -> Result<Value, Error> {
    let default = default.unwrap_or_else(|| Value::from(0));
    Ok(match value.kind() {
        ValueKind::Undefined => return Err(undefined_error("int")),
        ValueKind::Bool => Value::from(i64::from(value.is_true())),
        ValueKind::Number => {
            if value.is_integer() {
                value.clone()
            } else {
                f64::try_from(value.clone())
                    .ok()
                    .and_then(float_to_int)
                    .map_or(default, Value::from)
            }
        }
        ValueKind::String => {
            let text = value.as_str().unwrap_or_default();
            parse_py_int(text)
                .or_else(|| parse_py_float(text).and_then(float_to_int))
                .map_or(default, Value::from)
        }
        _ => default,
    })
}

/// `string(value)`：jinja2 `soft_str`。
fn string_filter(state: &State, value: &Value) -> Result<Value, Error> {
    charge(state, value)?;
    Ok(Value::from(py_str(value)))
}

/// `round(value, precision=0, method='common')`。
fn round_filter(
    value: &Value,
    precision: Option<i32>,
    method: Option<&str>,
) -> Result<Value, Error> {
    if value.is_undefined() {
        return Err(type_error("type Undefined doesn't define __round__ method"));
    }
    if !value.is_number() {
        return Err(type_error("value doesn't define __round__ method"));
    }
    let precision = precision.unwrap_or(0);
    let method = method.unwrap_or("common");
    if value.is_integer() && method == "common" {
        return Ok(value.clone());
    }
    let number = f64::try_from(value.clone()).unwrap_or(f64::NAN);
    let factor = 10f64.powi(precision);
    let scaled = number * factor;
    let rounded = match method {
        "ceil" => scaled.ceil(),
        "floor" => scaled.floor(),
        "common" => scaled.round_ties_even(),
        _ => return Err(type_error("method must be common, ceil or floor")),
    };
    Ok(Value::from(rounded / factor))
}

/// `abs(value)`。
fn abs_filter(value: &Value) -> Result<Value, Error> {
    if !value.is_number() {
        return Err(type_error(format!(
            "bad operand type for abs(): '{}'",
            py_type_name(value)
        )));
    }
    if value.is_integer() {
        let n = value
            .as_i64()
            .ok_or_else(|| type_error("integer overflow"))?;
        return Ok(Value::from(
            n.checked_abs()
                .ok_or_else(|| type_error("integer overflow"))?,
        ));
    }
    Ok(Value::from(
        f64::try_from(value.clone()).unwrap_or(f64::NAN).abs(),
    ))
}

fn py_type_name(value: &Value) -> &'static str {
    match value.kind() {
        ValueKind::Undefined => "Undefined",
        ValueKind::None => "NoneType",
        ValueKind::Bool => "bool",
        ValueKind::Number if value.is_integer() => "int",
        ValueKind::Number => "float",
        ValueKind::String => "str",
        ValueKind::Seq | ValueKind::Iterable => "list",
        ValueKind::Map => "dict",
        _ => "object",
    }
}

/// `length(value)`：未定义值为 0，字符串按字符计数。
fn length_filter(value: &Value) -> Result<Value, Error> {
    match value.kind() {
        ValueKind::Undefined => Ok(Value::from(0)),
        ValueKind::String => Ok(Value::from(
            value.as_str().unwrap_or_default().chars().count(),
        )),
        _ => value.len().map(Value::from).ok_or_else(|| {
            type_error(format!(
                "object of type '{}' has no len()",
                py_type_name(value)
            ))
        }),
    }
}

/// `truncate(s, length=255, killwords=False, end='...', leeway=5)`。
// minijinja 过滤器签名要求按值接收 `Rest`。
#[allow(clippy::needless_pass_by_value)]
fn truncate_filter(
    state: &State,
    value: &Value,
    length: Option<usize>,
    killwords: Option<bool>,
    rest: Rest<Value>,
) -> Result<Value, Error> {
    // 过滤器最多五个参数，`end` 与 `leeway` 从剩余参数里取。
    let (end, leeway) = from_args::<(Option<&str>, Option<usize>)>(&rest)?;
    charge(state, value)?;
    let text = py_str(value);
    let length = length.unwrap_or(255);
    let end = end.unwrap_or("...");
    let leeway = leeway.unwrap_or(5);
    let end_len = end.chars().count();
    if length < end_len {
        return Err(type_error(format!(
            "expected length >= {end_len}, got {length}"
        )));
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= length.saturating_add(leeway) {
        return Ok(Value::from(text));
    }
    let head: String = chars[..length - end_len].iter().collect();
    if killwords.unwrap_or(false) {
        return Ok(Value::from(head + end));
    }
    let kept = head
        .rsplit_once(' ')
        .map_or(head.as_str(), |(left, _)| left);
    Ok(Value::from(format!("{kept}{end}")))
}

fn text_filter(state: &State, value: &Value, op: impl Fn(&str) -> String) -> Result<Value, Error> {
    charge(state, value)?;
    Ok(Value::from(op(&py_str(value))))
}

/// jinja2 `title`：在 `-`、空白与左括号后的单词首字母大写，其余小写。
fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for c in text.chars() {
        if c == '-' || c.is_whitespace() || matches!(c, '(' | '{' | '[' | '<') {
            out.push(c);
            start = true;
        } else if start {
            out.extend(c.to_uppercase());
            start = false;
        } else {
            out.extend(c.to_lowercase());
        }
    }
    out
}

/// Python `str.capitalize()`。
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// `trim(value, chars=None)`。
fn trim_filter(state: &State, value: &Value, chars: Option<&str>) -> Result<Value, Error> {
    charge(state, value)?;
    let text = py_str(value);
    Ok(Value::from(match chars {
        Some(chars) => text.trim_matches(|c| chars.contains(c)).to_owned(),
        None => text.trim().to_owned(),
    }))
}

/// `replace(s, old, new, count=None)`。
fn replace_filter(
    state: &State,
    value: &Value,
    old: &str,
    new: &str,
    count: Option<i64>,
) -> Result<Value, Error> {
    charge(state, value)?;
    let text = py_str(value);
    check_replace(&text, old, new)?;
    Ok(Value::from(py_replace(&text, old, new, count)))
}

/// 替换结果的长度上限按全部替换估算。
fn check_replace(text: &str, old: &str, new: &str) -> Result<(), Error> {
    let added = text.matches(old).count().checked_mul(new.len());
    check_text_size(added.and_then(|added| added.checked_add(text.len())))
}

/// Python `str.replace(old, new, count)`（`count` 为负或缺省表示全部替换）。
fn py_replace(text: &str, old: &str, new: &str, count: Option<i64>) -> String {
    match count.and_then(|c| usize::try_from(c).ok()) {
        Some(n) => text.replacen(old, new, n),
        None => text.replace(old, new),
    }
}

/// `first`/`last`：空序列与未定义值得到未定义值。
fn edge_filter(state: &State, value: &Value, first: bool) -> Result<Value, Error> {
    match value.kind() {
        ValueKind::Undefined | ValueKind::None => Ok(Value::UNDEFINED),
        ValueKind::String => {
            let text = value.as_str().unwrap_or_default();
            let c = if first {
                text.chars().next()
            } else {
                text.chars().next_back()
            };
            Ok(c.map_or(Value::UNDEFINED, |c| Value::from(c.to_string())))
        }
        _ => {
            state.consume_fuel(value.len().unwrap_or(1) as u64)?;
            let mut items = value.try_iter()?;
            let item = if first { items.next() } else { items.last() };
            Ok(item.unwrap_or(Value::UNDEFINED))
        }
    }
}

/// `join(value, d='')`：元素按 Python `str()` 拼接。
fn join_filter(state: &State, value: &Value, separator: Option<&str>) -> Result<Value, Error> {
    if value.is_undefined() {
        return Ok(Value::from(""));
    }
    charge(state, value)?;
    let separator = separator.unwrap_or("");
    if let Some(text) = value.as_str() {
        let parts: Vec<String> = text.chars().map(String::from).collect();
        check_text_size(joined_size(&parts, separator))?;
        return Ok(Value::from(parts.join(separator)));
    }
    let parts: Vec<String> = value.try_iter()?.map(|item| py_str(&item)).collect();
    check_text_size(joined_size(&parts, separator))?;
    Ok(Value::from(parts.join(separator)))
}

fn joined_size(parts: &[String], separator: &str) -> Option<usize> {
    let texts: usize = parts.iter().map(String::len).sum();
    separator.len().checked_mul(parts.len())?.checked_add(texts)
}

/// `format(value, *args)`：Python `str % args`。
// minijinja 过滤器签名要求按值接收 `Rest`。
#[allow(clippy::needless_pass_by_value)]
fn format_filter(state: &State, value: &Value, args: Rest<Value>) -> Result<Value, Error> {
    charge(state, value)?;
    args.iter().try_for_each(|arg| charge(state, arg))?;
    percent_format(&py_str(value), &args).map(Value::from)
}

/// 字符串方法：`zfill`、`format`，其余交给 Python 兼容方法。
fn unknown_method(
    state: &mut State,
    value: &Value,
    method: &str,
    args: &[Value],
) -> Result<Value, Error> {
    if let Some(text) = value.as_str() {
        args.iter().try_for_each(|arg| charge(state, arg))?;
        match (method, args) {
            ("replace", [old, new, ..]) => {
                if let (Some(old), Some(new)) = (old.as_str(), new.as_str()) {
                    check_replace(text, old, new)?;
                }
            }
            ("join", [items]) => {
                let count = items.len().unwrap_or(0);
                check_text_size(text.len().checked_mul(count))?;
            }
            _ => {}
        }
        match method {
            "zfill" => {
                let [width] = args else {
                    return Err(type_error("zfill() takes exactly one argument"));
                };
                let width = width
                    .as_usize()
                    .or_else(|| width.as_i64().map(|_| 0))
                    .ok_or_else(|| type_error("zfill() argument must be int"))?;
                check_field_width(width)?;
                return Ok(Value::from(zfill(text, width)));
            }
            "format" => return brace_format(text, args).map(Value::from),
            _ => {}
        }
    }
    minijinja_contrib::pycompat::unknown_method_callback(state, value, method, args)
}

/// Python `str.zfill(width)`。
fn zfill(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if len >= width {
        return text.to_owned();
    }
    let pad = "0".repeat(width - len);
    match text.chars().next() {
        Some(sign @ ('+' | '-')) => format!("{sign}{pad}{}", &text[1..]),
        _ => format!("{pad}{text}"),
    }
}

/// 格式规格（`%` 与 `str.format` 共用）。
#[derive(Default)]
struct Spec {
    fill: Option<char>,
    align: Option<char>,
    sign: Option<char>,
    alternate: bool,
    zero: bool,
    width: usize,
    grouping: bool,
    precision: Option<usize>,
    kind: char,
}

fn as_number(value: &Value, kind: char) -> Result<Value, Error> {
    match value.kind() {
        ValueKind::Undefined => Err(undefined_error("format")),
        ValueKind::Number => Ok(value.clone()),
        ValueKind::Bool => Ok(Value::from(i64::from(value.is_true()))),
        _ => Err(type_error(format!(
            "%{kind} format: a real number is required, not {}",
            py_type_name(value)
        ))),
    }
}

fn as_int(value: &Value, kind: char) -> Result<i64, Error> {
    let number = as_number(value, kind)?;
    if number.is_integer() {
        number
            .as_i64()
            .ok_or_else(|| type_error("integer overflow"))
    } else {
        float_to_int(f64::try_from(number).unwrap_or(f64::NAN))
            .ok_or_else(|| type_error("cannot convert float to integer"))
    }
}

fn as_float(value: &Value, kind: char) -> Result<f64, Error> {
    let number = as_number(value, kind)?;
    f64::try_from(number).map_err(|_| type_error("must be real number"))
}

/// 按规格格式化单个值（`%` 格式化与 `str.format` 共用）。
#[allow(clippy::too_many_lines)]
fn format_value(value: &Value, spec: &Spec) -> Result<String, Error> {
    check_field_width(spec.width)?;
    check_field_width(spec.precision.unwrap_or(0))?;
    let (body, numeric, negative) = match spec.kind {
        's' => (py_str(value), false, false),
        'r' | 'a' => (py_repr(value), false, false),
        'd' | 'i' | 'u' => {
            let n = as_int(value, spec.kind)?;
            let mut digits = n.unsigned_abs().to_string();
            if spec.grouping {
                digits = group_thousands(&digits);
            }
            (digits, true, n < 0)
        }
        'x' | 'X' | 'o' | 'b' => {
            let n = as_int(value, spec.kind)?;
            let abs = n.unsigned_abs();
            let mut digits = match spec.kind {
                'x' => format!("{abs:x}"),
                'X' => format!("{abs:X}"),
                'o' => format!("{abs:o}"),
                _ => format!("{abs:b}"),
            };
            if spec.alternate {
                let prefix = match spec.kind {
                    'x' => "0x",
                    'X' => "0X",
                    'o' => "0o",
                    _ => "0b",
                };
                digits.insert_str(0, prefix);
            }
            (digits, true, n < 0)
        }
        'f' | 'F' | 'e' | 'E' | '%' => {
            let x = as_float(value, spec.kind)?;
            let precision = spec.precision.unwrap_or(6);
            let mut body = match spec.kind {
                'e' | 'E' => {
                    let raw = format!("{:.precision$e}", x.abs());
                    let (mantissa, exponent) = raw.split_once('e').unwrap_or((&raw, "0"));
                    let exponent: i32 = exponent.parse().unwrap_or(0);
                    let sign = if exponent < 0 { '-' } else { '+' };
                    let text = format!("{mantissa}e{sign}{:02}", exponent.abs());
                    if spec.kind == 'E' {
                        text.to_uppercase()
                    } else {
                        text
                    }
                }
                '%' => format!("{:.precision$}%", x.abs() * 100.0),
                _ => format!("{:.precision$}", x.abs()),
            };
            if spec.grouping {
                let (int_part, rest) = body.split_at(body.find(['.', '%']).unwrap_or(body.len()));
                body = format!("{}{rest}", group_thousands(int_part));
            }
            (body, true, x.is_sign_negative() && x != 0.0)
        }
        'g' | 'G' => {
            let x = as_float(value, spec.kind)?;
            let mut body = mp_core::pyjson::float_repr(x.abs());
            if body.ends_with(".0") {
                body.truncate(body.len() - 2);
            }
            (body, true, x.is_sign_negative() && x != 0.0)
        }
        'c' => {
            let c = if let Some(text) = value.as_str() {
                text.to_owned()
            } else {
                let code = u32::try_from(as_int(value, 'c')?)
                    .map_err(|_| type_error("%c arg not in range"))?;
                char::from_u32(code)
                    .ok_or_else(|| type_error("%c arg not in range"))?
                    .to_string()
            };
            (c, false, false)
        }
        other => {
            return Err(Error::new(
                ErrorKind::InvalidOperation,
                format!("unsupported format character '{other}'"),
            ));
        }
    };
    let body = match spec.precision {
        Some(p) if !numeric => body.chars().take(p).collect(),
        _ => body,
    };
    let sign = if negative {
        "-"
    } else if numeric {
        match spec.sign {
            Some('+') => "+",
            Some(' ') => " ",
            _ => "",
        }
    } else {
        ""
    };
    let len = sign.chars().count() + body.chars().count();
    if len >= spec.width {
        return Ok(format!("{sign}{body}"));
    }
    let pad = spec.width - len;
    let (fill, align) = match spec.align {
        Some(align) => (spec.fill.unwrap_or(' '), align),
        None if spec.zero && numeric => ('0', '='),
        None if numeric => (' ', '>'),
        None => (' ', '<'),
    };
    let fill_str = |n: usize| fill.to_string().repeat(n);
    Ok(match align {
        '<' => format!("{sign}{body}{}", fill_str(pad)),
        '^' => format!(
            "{}{sign}{body}{}",
            fill_str(pad / 2),
            fill_str(pad - pad / 2)
        ),
        '=' => format!("{sign}{}{body}", fill_str(pad)),
        _ => format!("{}{sign}{body}", fill_str(pad)),
    })
}

fn group_thousands(digits: &str) -> String {
    let mut out = String::new();
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Python `str % args`（只支持位置参数）。
fn percent_format(template: &str, args: &[Value]) -> Result<String, Error> {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    let mut next_arg = 0usize;
    let take = |next_arg: &mut usize| -> Result<Value, Error> {
        let value = args
            .get(*next_arg)
            .cloned()
            .ok_or_else(|| type_error("not enough arguments for format string"))?;
        *next_arg += 1;
        Ok(value)
    };
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut spec = Spec::default();
        let mut left = false;
        while let Some(&flag) = chars.peek() {
            match flag {
                '-' => left = true,
                '+' => spec.sign = Some('+'),
                ' ' => {
                    if spec.sign.is_none() {
                        spec.sign = Some(' ');
                    }
                }
                '#' => spec.alternate = true,
                '0' => spec.zero = true,
                _ => break,
            }
            chars.next();
        }
        if chars.peek() == Some(&'*') {
            chars.next();
            spec.width = take(&mut next_arg)?.as_usize().unwrap_or(0);
        } else {
            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                spec.width = spec.width.saturating_mul(10).saturating_add(d as usize);
                chars.next();
            }
        }
        if chars.peek() == Some(&'.') {
            chars.next();
            let mut precision = 0usize;
            if chars.peek() == Some(&'*') {
                chars.next();
                precision = take(&mut next_arg)?.as_usize().unwrap_or(0);
            } else {
                while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                    precision = precision.saturating_mul(10).saturating_add(d as usize);
                    chars.next();
                }
            }
            spec.precision = Some(precision);
        }
        while matches!(chars.peek(), Some('h' | 'l' | 'L')) {
            chars.next();
        }
        let Some(kind) = chars.next() else {
            return Err(type_error("incomplete format"));
        };
        if kind == '%' {
            out.push('%');
            continue;
        }
        spec.kind = kind;
        if left {
            spec.align = Some('<');
            spec.zero = false;
        } else if !spec.zero {
            spec.align = Some('>');
        }
        if spec.zero
            && !matches!(
                kind,
                'd' | 'i' | 'u' | 'x' | 'X' | 'o' | 'f' | 'F' | 'e' | 'E' | 'g' | 'G'
            )
        {
            spec.zero = false;
            spec.align = Some('>');
        }
        let value = take(&mut next_arg)?;
        out.push_str(&format_value(&value, &spec)?);
    }
    if next_arg < args.len() {
        return Err(type_error(
            "not all arguments converted during string formatting",
        ));
    }
    Ok(out)
}

/// Python `str.format(*args)`：`{}`、`{0}`、`{:spec}`、`{!r}`/`{!s}` 与 `{{`/`}}`。
fn brace_format(template: &str, args: &[Value]) -> Result<String, Error> {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    let mut auto = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '}' => return Err(type_error("Single '}' encountered in format string")),
            '{' => {
                let mut field = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => field.push(c),
                        None => return Err(type_error("Single '{' encountered in format string")),
                    }
                }
                let (head, spec_text) = field.split_once(':').unwrap_or((field.as_str(), ""));
                let (name, conversion) = head
                    .split_once('!')
                    .map_or((head, None), |(n, c)| (n, Some(c)));
                let index = if name.is_empty() {
                    auto += 1;
                    auto - 1
                } else {
                    name.parse::<usize>()
                        .map_err(|_| type_error(format!("unsupported format field {name}")))?
                };
                let value = args
                    .get(index)
                    .ok_or_else(|| type_error(format!("Replacement index {index} out of range")))?;
                let value = match conversion {
                    Some("r" | "a") => Value::from(py_repr(value)),
                    Some("s") => Value::from(py_str(value)),
                    Some(other) => {
                        return Err(type_error(format!("Unknown conversion specifier {other}")));
                    }
                    None => value.clone(),
                };
                out.push_str(&format_spec(&value, spec_text)?);
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// `format(value, spec)`：`[[fill]align][sign][#][0][width][,][.precision][type]`。
fn format_spec(value: &Value, text: &str) -> Result<String, Error> {
    let chars: Vec<char> = text.chars().collect();
    let mut spec = Spec::default();
    let mut i = 0;
    let is_align = |c: char| matches!(c, '<' | '>' | '^' | '=');
    if chars.len() >= 2 && is_align(chars[1]) {
        spec.fill = Some(chars[0]);
        spec.align = Some(chars[1]);
        i = 2;
    } else if !chars.is_empty() && is_align(chars[0]) {
        spec.align = Some(chars[0]);
        i = 1;
    }
    if i < chars.len() && matches!(chars[i], '+' | '-' | ' ') {
        spec.sign = Some(chars[i]);
        i += 1;
    }
    if i < chars.len() && chars[i] == '#' {
        spec.alternate = true;
        i += 1;
    }
    if i < chars.len() && chars[i] == '0' {
        spec.zero = true;
        i += 1;
    }
    while i < chars.len() && chars[i].is_ascii_digit() {
        spec.width = spec
            .width
            .saturating_mul(10)
            .saturating_add(chars[i].to_digit(10).unwrap_or(0) as usize);
        i += 1;
    }
    if i < chars.len() && chars[i] == ',' {
        spec.grouping = true;
        i += 1;
    }
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        let mut precision = 0usize;
        while i < chars.len() && chars[i].is_ascii_digit() {
            precision = precision
                .saturating_mul(10)
                .saturating_add(chars[i].to_digit(10).unwrap_or(0) as usize);
            i += 1;
        }
        spec.precision = Some(precision);
    }
    let kind = chars.get(i).copied();
    if i + usize::from(kind.is_some()) != chars.len() {
        return Err(type_error("Invalid format specifier"));
    }
    spec.kind = match kind {
        Some(k) => k,
        None if value.is_number() && value.is_integer() => 'd',
        None if value.is_number() => {
            if spec.precision.is_none() {
                let body = number_str(value);
                spec.kind = 's';
                return format_value(
                    &Value::from(body),
                    &Spec {
                        align: spec.align.or(Some('>')),
                        ..spec
                    },
                );
            }
            'g'
        }
        None => 's',
    };
    if spec.kind == 's' && !matches!(value.kind(), ValueKind::String) && kind == Some('s') {
        return Err(type_error("Unknown format code 's' for object"));
    }
    if spec.kind == 'd' && value.is_number() && !value.is_integer() {
        return Err(type_error(
            "Unknown format code 'd' for object of type 'float'",
        ));
    }
    if spec.kind == 'd' && value.as_str().is_some() {
        return Err(type_error(
            "Unknown format code 'd' for object of type 'str'",
        ));
    }
    format_value(value, &spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(json: &serde_json::Value) -> Value {
        json_value(json)
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(zfill("-7", 4), "-007");
        assert_eq!(zfill("abc", 2), "abc");
        let args = [Value::from(3)];
        assert_eq!(
            percent_format(
                "%02d|%-3d|%+d",
                &[Value::from(3), Value::from(4), Value::from(5)]
            )
            .unwrap(),
            "03|4  |+5"
        );
        assert_eq!(percent_format("%.1f", &[Value::from(8.46)]).unwrap(), "8.5");
        assert_eq!(
            percent_format("%5s|%%", &[Value::from("ab")]).unwrap(),
            "   ab|%"
        );
        assert!(percent_format("%d %d", &args).is_err());
        assert!(percent_format("%d", &[Value::from(1), Value::from(2)]).is_err());
        assert_eq!(
            brace_format("{:02d}-{}-{{x}}", &[Value::from(3), Value::from("a")]).unwrap(),
            "03-a-{x}"
        );
        assert_eq!(
            brace_format("{0:>4}|{0:<4}|{0:^5}", &[Value::from("ab")]).unwrap(),
            "  ab|ab  | ab  "
        );
        assert_eq!(
            brace_format("{:.2f}|{:,}", &[Value::from(1.005), Value::from(1_234_567)]).unwrap(),
            "1.00|1,234,567"
        );
        assert_eq!(title_case("the legend-of [1900]"), "The Legend-Of [1900]");
        assert_eq!(capitalize("hELLO"), "Hello");
        assert_eq!(parse_py_int(" 1_0 "), Some(10));
        assert_eq!(parse_py_int("1__0"), None);
    }

    #[test]
    fn render_matches_python_str() {
        let context = ctx(
            &serde_json::json!({"n": null, "f": 8.0, "b": true, "l": ["a", 1], "m": {"k": "v"}}),
        );
        assert_eq!(
            render("{{ n }}|{{ f }}|{{ b }}|{{ l }}|{{ m }}|{{ x }}", context).unwrap(),
            "None|8.0|True|['a', 1]|{'k': 'v'}|"
        );
        let err = render("{{ 1 | nosuch }}", Value::UNDEFINED).unwrap_err();
        assert_eq!(
            (err.kind, err.message.as_str()),
            ("TemplateAssertionError", "No filter named 'nosuch'.")
        );
    }

    #[test]
    fn sandbox_matches_render() {
        let context = || {
            ctx(
                &serde_json::json!({"title": "片名", "size": 3, "labels": ["a", "b"], "none": null}),
            )
        };
        for template in [
            "{{ title }}{% if size > 2 %} {{ '%02d'|format(size) }}{% endif %}",
            "{{ labels|join('、') }} {{ missing }} {{ none }} {{ labels }}",
            "{% for label in labels %}{{ loop.index }}{{ label|upper }}{% endfor %}",
            "{{ '{:0>4}'.format(size) }} {{ title.replace('片', 'x') }}",
        ] {
            assert_eq!(
                render_sandboxed(template, context()),
                render(template, context())
            );
        }
    }

    #[test]
    fn sandbox_stops_runaway_templates() {
        let started = std::time::Instant::now();
        let long = "x".repeat(SANDBOX_TEMPLATE_BYTES + 1);
        for template in [
            "{% for a in range(100000) %}{% for b in range(100000) %}{% endfor %}{% endfor %}",
            "{% macro f() %}{{ f() }}{% endmacro %}{{ f() }}",
            "{% macro f() %}{{ f() }}{{ f() }}{% endmacro %}{{ f() }}",
            "{{ 'a' * 99999999 }}",
            "{{ 'a'.zfill(999999999999) }}",
            "{{ '%0999999999999d'|format(1) }}",
            "{{ '%.*f'|format(99999999, 1.5) }}",
            "{{ '{:99999999999999999999999}'.format(1) }}",
            "{{ ('a' * 100000)|replace('a', 'b' * 100000) }}",
            "{{ ('a' * 100000).replace('a', 'b' * 100000) }}",
            "{{ range(100000)|join('b' * 100000) }}",
            "{{ ('b' * 100000).join(range(100000)|map('string')|list) }}",
            "{% set a = [1] * 1000 %}{% set b = [a] * 1000 %}{% set c = [b] * 1000 %}{{ c }}",
            "{% set a = [1] * 1000 %}{% set b = [a] * 1000 %}{% for i in range(100000) %}{{ b|truncate(5) }}{% endfor %}",
            "{% for i in range(100000) %}{{ range(100000)|last }}{% endfor %}",
            "{{ 'a'|indent(999999999) }}",
            "{{ 'aaaaaaaaaa' * 100000 }}",
            "{% include '/etc/passwd' %}",
            "{% import '/etc/passwd' as x %}",
            "{% extends '/etc/passwd' %}",
            "{{ ''.__class__.__mro__ }}",
            "{{ open('/etc/passwd') }}",
            long.as_str(),
        ] {
            let result = render_sandboxed(template, ctx(&serde_json::json!({})));
            assert!(result.is_err(), "{}", &template[..template.len().min(80)]);
        }
        assert!(started.elapsed().as_secs() < 60);
    }
}
