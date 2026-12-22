//! 下载器与媒体服务器的固定动作（Python `skills/downloader-operation/scripts/mp-downloader.py` 与
//! `skills/mediaserver-operation/scripts/mp-mediaserver.py`）。
//!
//! 动作与参数合同在 `contracts/mcp/catalog.json`；调用前一次性校验全部参数，结果去掉凭据字段后返回。Python 起子进程、
//! 用新客户端执行；这里在进程内使用宿主已经连接的客户端。

pub mod downloader;
pub mod mediaserver;

use std::fmt::Display;

use mp_auth::lax::py_truthy;
use serde_json::{Map, Value, json};

use crate::{catalog, py};

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;
/// 结果的最大嵌套层数，更深的内容转成文本。
const MAX_DEPTH: usize = 6;

/// 动作失败；类型名对应 Python 的异常类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    kind: String,
    /// 可以返回给调用方的说明；`None` 使用工具的统一说明
    message: Option<String>,
}

impl Failure {
    /// 参数错误。
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            kind: "ValueError".to_owned(),
            message: Some(message.into()),
        }
    }

    /// 服务拒绝或不可用。
    pub fn operation(message: impl Into<String>) -> Self {
        Self {
            kind: "OperationError".to_owned(),
            message: Some(message.into()),
        }
    }

    /// 只给出类型名，不返回底层说明（可能带有地址等内部信息）。
    pub fn hidden(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: None,
        }
    }

    /// 按 Python 异常类决定是否返回说明。
    pub fn exception(kind: &str, message: impl Display) -> Self {
        let shown = matches!(
            kind,
            "ValueError" | "JSONDecodeError" | "ValidationError" | "RuntimeError"
        );
        Self {
            kind: kind.to_owned(),
            message: shown.then(|| message.to_string()),
        }
    }

    fn envelope(self, fallback: &str) -> Value {
        json!({
            "success": false,
            "error_type": self.kind,
            "message": self.message.unwrap_or_else(|| fallback.to_owned()),
        })
    }
}

type Arguments = Map<String, Value>;

/// 一个服务工具的固定信息。
struct Service {
    /// 工具名
    tool: &'static str,
    /// 错误说明里的动作种类
    label: &'static str,
    /// 错误说明里的服务名称
    title: &'static str,
    /// 支持的服务类型
    provider: &'static str,
    /// 结果里实例名称的字段，也是选择参数
    selector: &'static str,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

fn matches_type(value: &Value, declared: &str) -> bool {
    declared.split('|').any(|candidate| {
        if let Some(item) = candidate.strip_suffix("[]") {
            return value
                .as_array()
                .is_some_and(|items| items.iter().all(|value| matches_type(value, item)));
        }
        match candidate {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "object" => value.is_object(),
            _ => false,
        }
    })
}

fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    }
}

/// 参数里的非空值；`null` 等同没有给出。
fn given<'a>(arguments: &'a Arguments, name: &str) -> Option<&'a Value> {
    arguments.get(name).filter(|value| !value.is_null())
}

fn is_true(arguments: &Arguments, name: &str) -> bool {
    arguments.get(name).is_some_and(py_truthy)
}

fn text_of<'a>(arguments: &'a Arguments, name: &str) -> Option<&'a str> {
    arguments.get(name).and_then(Value::as_str)
}

/// 合同里声明的未知、缺失、类型与枚举问题。
fn contract_errors(contract: &Value, arguments: &Arguments) -> Vec<String> {
    let mut errors = Vec::new();
    let declared = list(contract, "arguments");
    let mut unknown: Vec<&str> = arguments
        .keys()
        .map(String::as_str)
        .filter(|name| !declared.iter().any(|argument| argument["name"] == *name))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        errors.push(format!("未知参数: {}", unknown.join(", ")));
    }
    for argument in declared {
        let (name, kind) = (text(argument, "name"), text(argument, "type"));
        if argument["required"] == true && is_blank(arguments.get(name)) {
            errors.push(format!("缺少必填参数: {name}"));
            continue;
        }
        let Some(value) = given(arguments, name) else {
            continue;
        };
        if !matches_type(value, kind) {
            errors.push(format!("参数 {name} 必须是 {kind}"));
        }
        let allowed = list(argument, "enum");
        if !allowed.is_empty() && !allowed.contains(value) {
            let allowed: Vec<String> = allowed.iter().map(py::text).collect();
            errors.push(format!("参数 {name} 仅支持: {}", allowed.join(", ")));
        }
    }
    errors
}

/// `int(arguments.get(name, default))`；显式的 `null` 是类型错误。
fn integer(arguments: &Arguments, name: &str, default: i64) -> Result<i64, Failure> {
    match arguments.get(name) {
        None => Ok(default),
        Some(value) => value
            .as_i64()
            .or_else(|| value.as_u64().map(|_| i64::MAX))
            .ok_or_else(|| Failure::hidden("TypeError")),
    }
}

/// 分页的起点与条数。
fn window(arguments: &Arguments) -> Result<(i64, i64), Failure> {
    let offset = integer(arguments, "offset", 0)?.max(0);
    let limit = integer(arguments, "limit", DEFAULT_LIMIT)?.clamp(1, MAX_LIMIT);
    Ok((offset, limit))
}

/// 名称含有凭据、会话或认证字样的字段。
fn is_sensitive(key: &str) -> bool {
    const MARKERS: [&str; 8] = [
        "password",
        "passwd",
        "secret",
        "token",
        "apikey",
        "cookie",
        "authorization",
        "sessionid",
    ];
    let normalized: String = key
        .to_lowercase()
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect();
    MARKERS.iter().any(|marker| normalized.contains(marker))
}

/// 去掉私有与凭据字段，过深的内容转成文本。
///
/// 与 Python 版的有意差异：过深的内容先去掉凭据字段再转文本；Python 直接 `str()`，会带出其中的凭据。
fn project(value: Value, depth: usize) -> Value {
    fn clean(value: Value) -> Value {
        match value {
            Value::Object(map) => map
                .into_iter()
                .filter(|(key, _)| !key.starts_with('_') && !is_sensitive(key))
                .map(|(key, value)| (key, clean(value)))
                .collect(),
            Value::Array(items) => items.into_iter().map(clean).collect(),
            other => other,
        }
    }
    if depth > MAX_DEPTH {
        return py::text(&clean(value)).into();
    }
    match value {
        Value::Object(map) => map
            .into_iter()
            .filter(|(key, _)| !key.starts_with('_') && !is_sensitive(key))
            .map(|(key, value)| (key, project(value, depth + 1)))
            .collect(),
        Value::Array(items) => items
            .into_iter()
            .map(|value| project(value, depth + 1))
            .collect(),
        other => other,
    }
}

impl Service {
    fn contracts(&self) -> &'static [Value] {
        catalog::actions(self.tool)
    }

    fn contract(&self, action: &str) -> Result<&'static Value, Failure> {
        self.contracts()
            .iter()
            .find(|contract| contract["action"] == action)
            .ok_or_else(|| Failure::value(format!("未知 {} action: {action}", self.label)))
    }

    /// `capabilities.list` 的结果；`provider` 为选中实例的服务类型。
    fn capabilities(&self, provider: Option<&str>, action: Option<&str>) -> Result<Value, Failure> {
        let action = action.filter(|action| !action.is_empty());
        if let Some(action) = action {
            self.contract(action)?;
        }
        let supported = |contract: &&Value| {
            action.is_none_or(|action| contract["action"] == action)
                && provider.is_none_or(|provider| self.provider == provider)
        };
        let actions: Vec<Value> = self.contracts().iter().filter(supported).cloned().collect();
        match action {
            Some(action) if actions.is_empty() => Err(Self::unsupported(provider, action)),
            _ => Ok(actions.into()),
        }
    }

    fn unsupported(provider: Option<&str>, action: &str) -> Failure {
        Failure::value(format!(
            "{} 不支持 action: {action}",
            provider.unwrap_or("None")
        ))
    }

    fn check_provider(&self, kind: Option<&str>, action: &str) -> Result<String, Failure> {
        let provider = kind.unwrap_or_default().to_lowercase();
        if provider == self.provider {
            Ok(provider)
        } else {
            Err(Self::unsupported(Some(&provider), action))
        }
    }

    fn envelope(
        &self,
        instance: &Value,
        provider: &Value,
        contract: &Value,
        data: &Value,
    ) -> Value {
        json!({
            "success": true,
            self.selector: instance,
            "provider": provider,
            "action": contract["action"],
            "effect": contract["effect"],
            "data": data,
        })
    }

    fn missing(&self, name: &str) -> Failure {
        Failure::value(format!("未找到已启用{}实例: {name}", self.title))
    }

    fn none_enabled(&self) -> Failure {
        Failure::value(format!("没有已启用的{}实例", self.title))
    }

    fn ambiguous<'a>(&self, names: impl Iterator<Item = Option<&'a str>>) -> Failure {
        let names: Vec<&str> = names.map(|name| name.unwrap_or("None")).collect();
        Failure::value(format!(
            "存在多个{}实例，请用 --{} 指定以下之一：{}",
            self.title,
            self.selector,
            names.join("、")
        ))
    }

    fn inactive(&self) -> Failure {
        Failure::operation(format!("{}连接不可用", self.title))
    }

    /// 改动类动作返回 `false` 时算失败。
    fn finish(&self, contract: &Value, result: Value, depth: usize) -> Result<Value, Failure> {
        if contract["effect"] != "safe_read" && result == false {
            return Err(Failure::operation(format!(
                "{} action 返回失败",
                self.title
            )));
        }
        Ok(project(result, depth))
    }

    fn reply(&self, result: Result<Value, Failure>) -> Value {
        result.unwrap_or_else(|failure| failure.envelope(&format!("{}调用失败", self.title)))
    }
}

fn reject(errors: &[String]) -> Result<(), Failure> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Failure::value(format!(
            "参数校验失败：{}",
            errors.join("；")
        )))
    }
}
