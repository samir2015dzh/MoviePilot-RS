//! 接口型站点共用的取值规则与响应检查。

use serde_json::{Map, Value};

use super::session::{Headers, ParseError, Session, Step, UnreadMessage};
use crate::spider::fields::py_float;
use crate::value::{int_or_zero, py_str, text_or_empty, truthy};

/// 可跳过的接口响应正文。
pub(super) type Object = Map<String, Value>;

/// 认证与正文类型请求头。
pub(super) fn headers(items: &[(&str, &str)]) -> Headers {
    items
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// `json.loads(text)`；不是 JSON 时报错。
pub(super) fn json(text: &str) -> Step<Value> {
    serde_json::from_str(text).map_err(|_| ParseError("接口响应不是有效 JSON".to_owned()))
}

/// 必须是对象的值。
pub(super) fn object(value: &Value) -> Step<&Object> {
    value.as_object().ok_or_else(ParseError::structure)
}

/// `item.get(name, {})`：缺失时为空对象，其他非对象值为结构错误。
pub(super) fn child(item: &Object, name: &str) -> Step<Object> {
    item.get(name)
        .map_or_else(|| Ok(Object::new()), |value| object(value).cloned())
}

/// `item.get(name, [])`：缺失时为空列表，其他非列表值为结构错误。
pub(super) fn children<'a>(item: &'a Object, name: &str) -> Step<&'a [Value]> {
    item.get(name).map_or(Ok(&[]), |value| {
        value
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(ParseError::structure)
    })
}

/// 字段原值；缺失为 `null`。
pub(super) fn raw(item: &Object, name: &str) -> Value {
    item.get(name).cloned().unwrap_or_default()
}

/// 直接参与算术的整数字段：文本与空值为结构错误。
pub(super) fn number(value: Option<&Value>) -> Step<i64> {
    match value {
        Some(Value::Number(_)) => Ok(int_or_zero(value)?),
        _ => Err(ParseError::structure()),
    }
}

/// `int(item.get(name) or 0)`。
pub(super) fn int(item: &Object, name: &str) -> Step<i64> {
    Ok(int_or_zero(item.get(name))?)
}

/// `float(item.get(name) or 0)`。
pub(super) fn float(item: &Object, name: &str) -> Step<f64> {
    match item.get(name).filter(|value| truthy(Some(value))) {
        Some(value) => Ok(py_float(value)?),
        None => Ok(0.0),
    }
}

/// 未经换算直接保存的数值字段；`null` 照旧为空。
pub(super) fn optional_float(value: Option<&Value>) -> Step<Option<f64>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(py_float(value)?)),
    }
}

/// 名称映射：`names.get(item.get(name) or default)`，键只认文本。
pub(super) fn level(
    item: &Object,
    name: &str,
    default: &str,
    names: &[&str],
    first: usize,
) -> Value {
    let key = match item.get(name).filter(|value| truthy(Some(value))) {
        Some(Value::String(key)) => key.as_str(),
        Some(_) => return Value::Null,
        None => default,
    };
    key.parse::<usize>()
        .ok()
        .filter(|number| number.to_string() == key)
        .and_then(|number| number.checked_sub(first))
        .and_then(|index| names.get(index))
        .map_or(Value::Null, |name| (*name).into())
}

/// 未读消息；标题、时间或正文为空时不保留。
pub(super) fn message(head: Value, date: Value, content: Value) -> Option<UnreadMessage> {
    [&head, &date, &content]
        .iter()
        .all(|value| truthy(Some(value)))
        .then(|| UnreadMessage {
            head: text(head),
            date: text(date),
            content: text(content),
            source: None,
        })
}

/// 消息字段的文本。
pub(super) fn text(value: Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text),
        other => Some(py_str(&other)),
    }
}

/// 解析带业务码的响应，成功时返回其中的 `data` 对象；失败原因写入 `err_msg`。`noun` 为说明里对接口的称呼（句中、句首）。
pub(super) fn envelope(
    s: &mut Session<'_>,
    html: &str,
    operation: &str,
    noun: (&str, &str),
    success: fn(&Value) -> bool,
    message: &str,
) -> Option<Object> {
    let error = if html.is_empty() {
        format!("{operation}失败，未收到{}响应", noun.0)
    } else {
        match serde_json::from_str::<Value>(html) {
            Err(_) => format!("{operation}失败，{}响应不是有效 JSON", noun.1),
            Ok(payload) if !payload.is_object() => {
                format!("{operation}失败，{}响应结构无效", noun.1)
            }
            Ok(payload) if success(&payload) => {
                return payload.get("data").and_then(Value::as_object).cloned();
            }
            Ok(payload) => {
                let detail = text_or_empty(payload.get(message));
                if detail.is_empty() {
                    format!("{operation}失败")
                } else {
                    detail
                }
            }
        }
    };
    tracing::warn!("{} {operation}失败：{error}", s.name);
    s.user.err_msg = Some(error);
    None
}
