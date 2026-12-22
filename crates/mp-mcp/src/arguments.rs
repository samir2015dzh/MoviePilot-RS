//! 业务网关参数按操作合同校验（Python `app/agent/api/arguments.py`）。
//!
//! 错误只带字段位置与合同说明，不回显提交的值。

use std::fmt::Write;

use mp_auth::lax;
use serde_json::{Map, Value, json};

use crate::{catalog, py, schema};

const DESCRIPTION_CHARS: usize = 180;
const CONTAINERS: [&str; 3] = ["path_params", "query", "body"];

/// 参数不符合合同。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentError {
    /// 字段位置，用 `.` 连接；为空表示整体
    pub path: String,
    /// 说明
    pub detail: String,
}

impl ArgumentError {
    fn new(detail: impl Into<String>) -> Self {
        Self {
            path: String::new(),
            detail: detail.into(),
        }
    }

    fn within(mut self, field: &str) -> Self {
        self.path = if self.path.is_empty() {
            field.to_owned()
        } else {
            format!("{field}.{}", self.path)
        };
        self
    }
}

impl std::fmt::Display for ArgumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.is_empty() {
            f.write_str(&self.detail)
        } else {
            write!(f, "{}: {}", self.path, self.detail)
        }
    }
}

type Checked<T> = Result<T, ArgumentError>;

/// 还原被客户端编码成 JSON 字符串的请求体；解析不成对象、数组或 `null` 时保持原值。
#[must_use]
pub fn restore_body(value: Value) -> Value {
    if let Value::String(text) = &value
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
        && matches!(parsed, Value::Object(_) | Value::Array(_) | Value::Null)
    {
        return parsed;
    }
    value
}

/// 只列出像标识符的字段名，避免把误作字段名的网址或凭据带回去。
fn unknown_fields<'a>(fields: impl Iterator<Item = &'a String>) -> String {
    let fields: Vec<&String> = fields.collect();
    let mut names: Vec<&str> = fields
        .iter()
        .map(|name| name.as_str())
        .filter(|name| {
            name.len() <= 64
                && !name.starts_with(|char: char| char.is_ascii_digit())
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
        .collect();
    names.sort_unstable();
    let omitted = if names.len() != fields.len() || names.len() > 8 {
        "；其余字段名已省略"
    } else {
        ""
    };
    names.truncate(8);
    format!(
        "API 参数包含合同未声明的字段：{}{omitted}",
        names.join(", ")
    )
}

fn resolve(node: &Value) -> Checked<Map<String, Value>> {
    let mut current = node.as_object().cloned().unwrap_or_default();
    let mut seen: Vec<String> = Vec::new();
    while let Some(reference) = current.get("$ref") {
        let name = reference
            .as_str()
            .and_then(|text| text.strip_prefix("#/$defs/"))
            .filter(|name| !seen.iter().any(|old| old == name))
            .ok_or_else(|| ArgumentError::new("API 参数合同引用无效"))?
            .to_owned();
        let target = schema::definitions()
            .get(name.replace("~1", "/").replace("~0", "~"))
            .and_then(Value::as_object)
            .ok_or_else(|| ArgumentError::new("API 参数合同引用缺失"))?;
        seen.push(name);
        let mut merged = target.clone();
        merged.extend(current.into_iter().filter(|(key, _)| key != "$ref"));
        current = merged;
    }
    Ok(current)
}

fn alternatives(node: &Map<String, Value>) -> Option<&Vec<Value>> {
    node.get("oneOf")
        .or_else(|| node.get("anyOf"))
        .and_then(Value::as_array)
}

// ---------------------------------------------------------------------------
// 纠错用的输入合同
// ---------------------------------------------------------------------------

fn short_description(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let text = text
        .split(mp_config::is_py_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= DESCRIPTION_CHARS {
        return Some(text);
    }
    let cut = py::head(&text, DESCRIPTION_CHARS - 1);
    Some(format!("{}…", cut.trim_end_matches(mp_config::is_py_space)))
}

fn contract_node(node: &Value, depth: usize) -> Value {
    let Ok(node) = resolve(node) else {
        return json!({"type": "unknown"});
    };
    let mut out = Map::new();
    if let Some(text) = short_description(node.get("description")) {
        out.insert("description".to_owned(), text.into());
    }
    let mut copy = |key: &str, keep: bool| {
        if keep && let Some(value) = node.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    };
    copy("const", true);
    copy("enum", node.get("enum").is_some_and(Value::is_array));
    copy("default", true);
    copy("type", node.get("type").is_some_and(Value::is_string));
    for key in [
        "minimum",
        "maximum",
        "minItems",
        "maxItems",
        "minLength",
        "maxLength",
        "minProperties",
    ] {
        copy(key, true);
    }
    if let Some(options) = alternatives(&node) {
        let options: Vec<Value> = options
            .iter()
            .filter(|item| item.is_object())
            .map(|item| contract_node(item, depth + 1))
            .collect();
        out.insert("one_of".to_owned(), options.into());
    }
    if let Some(properties) = node.get("properties").and_then(Value::as_object) {
        if let Some(Value::Array(required)) = node.get("required")
            && !required.is_empty()
        {
            let names: Vec<Value> = required
                .iter()
                .filter(|item| item.is_string())
                .cloned()
                .collect();
            out.insert("required".to_owned(), names.into());
        }
        let fields = if depth < 4 {
            properties
                .iter()
                .filter(|(_, value)| value.is_object())
                .map(|(name, value)| (name.clone(), contract_node(value, depth + 1)))
                .collect::<Map<_, _>>()
                .into()
        } else {
            let mut names: Vec<&String> = properties.keys().collect();
            names.sort();
            json!(names)
        };
        out.insert("fields".to_owned(), fields);
        if node.get("additionalProperties") == Some(&Value::Bool(false)) {
            out.insert("additional_properties".to_owned(), false.into());
        }
    } else if depth < 4 && node.get("items").is_some_and(Value::is_object) {
        out.insert("items".to_owned(), contract_node(&node["items"], depth + 1));
    }
    Value::Object(out)
}

/// 一个操作的有界输入合同，调用失败时用来指导修正参数（Python `api_input_contract`）。
#[must_use]
pub fn input_contract(operation_id: &str) -> Value {
    let Some(branch) = schema::branch(operation_id) else {
        return json!({"operation_id": operation_id, "available": false});
    };
    let names = |values: Vec<&str>| -> Value {
        values
            .into_iter()
            .filter(|name| *name != "operation_id")
            .collect()
    };
    let properties = branch["properties"].as_object();
    let allowed = properties.map(|map| map.keys().map(String::as_str).collect());
    let mut out = json!({
        "operation_id": operation_id,
        "allowed_arguments": names(allowed.unwrap_or_default()),
    });
    if let Some(required) = branch["required"].as_array() {
        out["required_arguments"] = names(required.iter().filter_map(Value::as_str).collect());
    }
    for name in CONTAINERS {
        if let Some(node) = branch["properties"]
            .get(name)
            .filter(|node| node.is_object())
        {
            out[name] = contract_node(node, 0);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 校验
// ---------------------------------------------------------------------------

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_f64() => "number",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
    }
}

fn union(value: &Value, options: &[Value], depth: usize) -> Checked<Value> {
    let options: Vec<Map<String, Value>> = options.iter().map(resolve).collect::<Checked<_>>()?;
    let of_type = |option: &Map<String, Value>, kind: &str| {
        option.get("type").and_then(Value::as_str) == Some(kind)
    };
    let exact: Vec<Map<String, Value>> = options
        .iter()
        .filter(|option| of_type(option, json_type(value)))
        .cloned()
        .collect();
    if let [only] = exact.as_slice() {
        return check(value, &Value::Object(only.clone()), depth + 1);
    }
    // 空字符串表示没有提供；没有字符串分支而允许 null 时按 null 处理。
    if exact.is_empty()
        && value
            .as_str()
            .is_some_and(|text| mp_config::py_strip(text).is_empty())
        && options.iter().any(|option| of_type(option, "null"))
    {
        return Ok(Value::Null);
    }
    let candidates: Vec<Value> = if exact.is_empty() { options } else { exact }
        .into_iter()
        .filter_map(|option| check(value, &Value::Object(option), depth + 1).ok())
        .collect();
    let Some(first) = candidates.first() else {
        return Err(ArgumentError::new("API 参数不符合联合类型合同"));
    };
    // 能落入几个不同的对象分支时保留原值，不合并不同的业务意图。
    Ok(if candidates.iter().all(|other| py::equal(other, first)) {
        first.clone()
    } else {
        value.clone()
    })
}

fn object(
    value: &Map<String, Value>,
    node: &Map<String, Value>,
    depth: usize,
) -> Checked<Map<String, Value>> {
    let Some(properties) = node.get("properties").and_then(Value::as_object) else {
        return Ok(value.clone());
    };
    let extra = node.get("additionalProperties");
    let unknown: Vec<(&String, &Value)> = value
        .iter()
        .filter(|(key, _)| !properties.contains_key(*key))
        .collect();
    if !unknown.is_empty() && extra == Some(&Value::Bool(false)) {
        return Err(ArgumentError::new(unknown_fields(
            unknown.iter().map(|(key, _)| *key),
        )));
    }
    let mut out = Map::new();
    if matches!(extra, Some(Value::Bool(true) | Value::Object(_))) {
        out.extend(
            unknown
                .into_iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    let required = node.get("required").and_then(Value::as_array);
    for (key, declared) in properties {
        let declared = resolve(declared)?;
        let Some(current) = value.get(key).or_else(|| declared.get("default")) else {
            if required.is_some_and(|required| required.contains(&Value::from(key.as_str()))) {
                return Err(ArgumentError::new("API 参数缺少必需字段").within(key));
            }
            continue;
        };
        let checked = check(current, &Value::Object(declared.clone()), depth + 1)
            .map_err(|error| error.within(key))?;
        out.insert(key.clone(), checked);
    }
    Ok(out)
}

fn scalar(value: &Value, kind: &str) -> Checked<Value> {
    let mismatch = || ArgumentError::new("API 参数类型不符合输入合同");
    match kind {
        "boolean" => lax::lax_bool(value)
            .map(Value::from)
            .map_err(|_| mismatch()),
        "integer" => match lax::optional_int(Some(value)) {
            Ok(Some(number)) => Ok(number.into()),
            _ => Err(mismatch()),
        },
        "number" => match value {
            Value::Number(number) => Ok(number.as_f64().map_or(Value::Null, Value::from)),
            // 非有限值不能表示成 JSON，按无法转换处理。
            Value::String(text) => mp_config::parse_py_float(text)
                .filter(|number| number.is_finite())
                .map(Value::from)
                .ok_or_else(mismatch),
            _ => Err(mismatch()),
        },
        "string" if !value.is_string() => Err(mismatch()),
        _ => Ok(value.clone()),
    }
}

fn check(value: &Value, declared: &Value, depth: usize) -> Checked<Value> {
    if depth > 32 {
        return Err(ArgumentError::new("API 参数嵌套过深"));
    }
    let node = resolve(declared)?;
    if let Some(options) = alternatives(&node) {
        return union(value, options, depth);
    }
    let kind = node.get("type").and_then(Value::as_str).unwrap_or_default();
    // JSON 布尔值不是数字，不能把路径里的 true 当成编号 1。
    if matches!(kind, "integer" | "number") && value.is_boolean() {
        return Err(ArgumentError::new("API 数值参数不能使用布尔值"));
    }
    let value = match (kind, value) {
        ("object", Value::Object(map)) => {
            let map = object(map, &node, depth)?;
            if let Some(minimum) = node.get("minProperties").and_then(Value::as_u64)
                && (map.len() as u64) < minimum
            {
                return Err(ArgumentError::new(format!(
                    "API 对象至少需要 {minimum} 个字段"
                )));
            }
            return Ok(Value::Object(map));
        }
        ("object", _) => return Err(ArgumentError::new("API 参数必须是对象")),
        ("array", Value::Array(items)) => {
            let any = json!({});
            let declared = node.get("items").unwrap_or(&any);
            return items
                .iter()
                .map(|item| check(item, declared, depth + 1))
                .collect();
        }
        ("array", _) => return Err(ArgumentError::new("API 参数必须是数组")),
        ("null", Value::Null) => Value::Null,
        ("null", _) => return Err(ArgumentError::new("API 参数必须为空值")),
        (kind, value) => scalar(value, kind)?,
    };
    if node
        .get("const")
        .is_some_and(|expected| !py::equal(&value, expected))
    {
        return Err(ArgumentError::new("API 参数常量不匹配"));
    }
    if let Some(Value::Array(allowed)) = node.get("enum")
        && !allowed.iter().any(|item| py::equal(&value, item))
    {
        return Err(ArgumentError::new("API 参数枚举值无效"));
    }
    Ok(value)
}

/// 平铺在顶层的业务参数在这里拒绝，并提示应放的位置。
fn check_locations(operation_id: &str, arguments: &Map<String, Value>) -> Checked<()> {
    let unknown: Vec<&String> = arguments
        .keys()
        .filter(|key| *key != "operation_id" && !CONTAINERS.contains(&key.as_str()))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let contract = input_contract(operation_id);
    let mut message = unknown_fields(unknown.iter().copied());
    for container in CONTAINERS {
        let Some(fields) = contract[container]["fields"].as_object() else {
            continue;
        };
        let mut names: Vec<&&String> = unknown
            .iter()
            .filter(|key| fields.contains_key(**key))
            .collect();
        names.sort();
        for name in names.into_iter().take(8) {
            let _ = write!(message, "；{name} 应移入 {container}.{name}");
        }
    }
    Err(ArgumentError::new(message))
}

/// 按操作合同规范参数（Python `canonical_api_arguments`）。
pub fn canonical(arguments: &Map<String, Value>) -> Checked<Map<String, Value>> {
    let missing = || ArgumentError::new("API 操作没有规范参数合同");
    let id = arguments
        .get("operation_id")
        .and_then(Value::as_str)
        .ok_or_else(missing)?;
    let operation = catalog::find(id).ok_or_else(missing)?;
    let branch = schema::branch(id)
        .and_then(Value::as_object)
        .ok_or_else(missing)?;
    check_locations(id, arguments)?;
    let mut values = arguments.clone();
    if let Some(body) = values.get_mut("body") {
        *body = restore_body(body.take());
    }
    if operation.method == "GET"
        && let Some(Value::Object(body)) = values.get("body")
    {
        let mut query = match values.get("query") {
            Some(Value::Object(query)) => query.clone(),
            Some(other) if lax::py_truthy(other) => {
                let kind = py::type_name(other);
                return Err(ArgumentError::new(format!(
                    "'{kind}' object is not a mapping"
                )));
            }
            _ => Map::new(),
        };
        query.extend(body.clone());
        values.shift_remove("body");
        values.insert("query".to_owned(), Value::Object(query));
    }
    for field in CONTAINERS {
        let declared = branch["properties"].get(field).is_some();
        if !declared {
            let empty = values.get(field).is_some_and(|value| {
                value.is_null() || value.as_object().is_some_and(Map::is_empty)
            });
            if empty {
                values.shift_remove(field);
            }
        } else if field != "body" && !values.contains_key(field) {
            values.insert(field.to_owned(), json!({}));
        }
    }
    let mut out = object(&values, branch, 0)?;
    for (field, default) in [
        ("path_params", json!({})),
        ("query", json!({})),
        ("body", Value::Null),
    ] {
        if !out.contains_key(field) {
            out.insert(field.to_owned(), default);
        }
    }
    Ok(out)
}
