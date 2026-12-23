//! 三个业务网关工具（Python `app/agent/tools/impl/api.py`、`app/agent/api/executor.py`）。
//!
//! 调用方只能给出白名单里的操作标识与结构化参数，方法和路径来自目录；不能提供地址、请求头或令牌。

use std::time::Duration;

use mp_auth::lax;
use mp_authorization::authorize_web_operation;
use serde_json::{Map, Value};

use crate::arguments;
use crate::catalog::{self, Operation, Tier};
use crate::host::{ApiRequest, Caller, Host};
use crate::principal::{KeyPrincipal, Principal};
use crate::result::{Outcome, inspect};
use crate::{py, receipt, sanitize};

/// 搜索资源等待整个响应的秒数。
const SEARCH_SECONDS: u64 = 290;
const REQUEST_SECONDS: u64 = 30;
const COLLECTION_HEADERS: [(&str, &str); 4] = [
    ("x-result-count", "result_count"),
    ("x-total-count", "total_count"),
    ("x-page", "page"),
    ("x-page-size", "count"),
];

/// 没有执行或无法确认结果；`uncertain` 表示写操作可能已经生效。
struct Unavailable {
    message: String,
    uncertain: bool,
}

impl Unavailable {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            uncertain: false,
        }
    }

    fn receipt(self) -> String {
        if self.uncertain {
            return receipt!({
                "success": false,
                "error": "operation_unavailable",
                "message": format!(
                    "{}；操作可能已生效，请先只读核验实际状态，避免重复执行。",
                    self.message
                ),
                "execution_outcome": "unknown",
            });
        }
        receipt!({"success": false, "error": "operation_unavailable", "message": self.message})
    }
}

fn denied(message: &str) -> String {
    receipt!({"success": false, "error": "permission_denied", "message": message})
}

/// 参数是否要求返回未脱敏的系统配置。
///
/// 与 Python 版的有意差异：按接口实际接受的形式判断。Python 只认布尔值 `true`，写成 `"true"`、`1` 或把请求体编码成
/// 字符串就能绕过确认。
fn reveals_settings(operation_id: &str, arguments: &Map<String, Value>) -> bool {
    matches!(operation_id, "config.system.get" | "config.system.describe")
        && ["body", "query"].iter().any(|location| {
            let value = arguments.get(*location).cloned().unwrap_or_default();
            arguments::restore_body(value)
                .get("show_secrets")
                .is_some_and(|flag| lax::lax_bool(flag).unwrap_or(true))
        })
}

/// 需要确认时的原因（Python `confirmation_reason`）；未知或不属于本级别的操作在执行时拒绝。
#[must_use]
pub fn confirmation_reason(tier: Tier, arguments: &Map<String, Value>) -> Option<String> {
    let id = arguments.get("operation_id")?.as_str()?;
    let operation = catalog::find(id).filter(|operation| operation.tier == tier)?;
    if reveals_settings(id, arguments) {
        return Some(format!("{id} 将返回未脱敏的系统配置密钥"));
    }
    operation.confirm.then(|| {
        format!(
            "{id} 会修改 MoviePilot 状态（影响：{}，恢复方式：{}）",
            operation.effect, operation.recovery
        )
    })
}

/// 参数或结果是否含有明文密钥，不能写进日志。
///
/// 插件的配置与数据由插件自己定义，站点账号密码可能整行写在一个文本框里，按字段名脱敏认不出来；Python 会把脱敏后的
/// 摘要写进日志，这里整个不写。
#[must_use]
pub fn is_secret(arguments: &Map<String, Value>) -> bool {
    let id = arguments.get("operation_id").and_then(Value::as_str);
    id.is_some_and(|id| {
        matches!(
            id,
            "plugin.config.get" | "plugin.config.update" | "plugin.data"
        ) || reveals_settings(id, arguments)
    })
}

fn invalid(operation_id: &str, error: &arguments::ArgumentError) -> String {
    receipt!({
        "success": false,
        "error": "invalid_input",
        "operation_id": operation_id,
        "message": format!(
            "{operation_id} 的输入不符合已声明合同（{error}）。\
             请按 input_contract 只提交允许字段并补齐 required 字段后重试。"
        ),
        "input_contract": arguments::input_contract(operation_id),
    })
}

/// 订阅请求里的媒体类型，用来细分权限。
fn media_type(query: Option<&Value>, body: Option<&Value>) -> Option<String> {
    let field = |value: Option<&Value>, key: &str| {
        let text = mp_config::py_strip(value?.get(key)?.as_str()?).to_owned();
        (!text.is_empty()).then_some(text)
    };
    field(body, "type")
        .or_else(|| field(body, "mtype"))
        .or_else(|| field(query, "type_name"))
        .or_else(|| field(query, "mtype"))
        .or_else(|| field(query, "type"))
}

/// 按密钥固定的账号实时复核，并与密钥约束取交集。
async fn key_caller(host: &dyn Host, key: &KeyPrincipal) -> Result<Caller, Unavailable> {
    let user = host
        .user(key.user.id)
        .await
        .map_err(|_| Unavailable::new("暂时无法校验个人 MCP 密钥用户，请稍后重试"))?
        .ok_or_else(|| Unavailable::new("个人 MCP 密钥对应的用户已删除"))?;
    if user.notification_identity != key.user.notification_identity {
        return Err(Unavailable::new("个人 MCP 密钥对应的用户已被替换"));
    }
    if !user.is_active {
        return Err(Unavailable::new(
            "当前 MoviePilot 用户已停用，请联系管理员启用该用户后重试。",
        ));
    }
    let narrowed = Some(key.narrow(&user));
    Ok(Caller { user, narrowed })
}

/// 只读、操作白名单与实时网页权限；拒绝时返回说明。
fn authorize(
    key: &KeyPrincipal,
    caller: &Caller,
    operation: &Operation,
    media_type: Option<&str>,
) -> Result<(), String> {
    let id = &operation.id;
    if key.read_only && operation.tier != Tier::Read {
        return Err(format!(
            "权限不足：当前个人 MCP API 密钥为只读模式，禁止执行操作 {id}"
        ));
    }
    if !key.allows(id) {
        return Err(format!(
            "权限不足：当前个人 MCP API 密钥的操作白名单不包含 {id}"
        ));
    }
    let (is_superuser, permissions) = caller
        .narrowed
        .as_ref()
        .map(|narrowed| (narrowed.is_superuser, narrowed.permissions.clone()))
        .unwrap_or_default();
    authorize_web_operation(
        is_superuser,
        Some(&Value::Object(permissions)),
        id,
        media_type,
    )
}

/// `urllib.parse.quote(value, safe="")`。
fn quote(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn render_path(template: &str, values: Option<&Value>) -> Result<String, Unavailable> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        let (name, tail) = after
            .split_once('}')
            .ok_or_else(|| Unavailable::new("API 路由占位符格式无效"))?;
        let value = match values.and_then(|values| values.get(name)) {
            Some(value) if !value.is_null() && value != "" => py::text(value),
            _ => return Err(Unavailable::new(format!("缺少 API 路径参数: {name}"))),
        };
        let allowed: &[&str] = match name {
            "source" => &["tmdb", "douban"],
            "action" => &["start", "stop"],
            _ => &[],
        };
        if !allowed.is_empty() && !allowed.contains(&value.to_lowercase().as_str()) {
            return Err(Unavailable::new(if name == "source" {
                "媒体来源不在 API 白名单内"
            } else {
                "下载动作不在 API 白名单内"
            }));
        }
        out.push_str(before);
        out.push_str(&quote(&value));
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

/// httpx 的查询参数写法：布尔小写、空值为空串、列表重复键。
fn query_pairs(query: &Map<String, Value>) -> Vec<(String, String)> {
    let text = |value: &Value| match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        other => py::text(other),
    };
    query
        .iter()
        .flat_map(|(key, value)| {
            let values = match value {
                Value::Array(items) => items.iter().map(text).collect(),
                other => vec![text(other)],
            };
            values.into_iter().map(|value| (key.clone(), value))
        })
        .collect()
}

/// 把数量响应头放到结果最前面，截断后的预览仍保留准确总数。
fn attach_collection(payload: Value, headers: &[(String, String)]) -> Value {
    let Value::Object(payload) = payload else {
        return payload;
    };
    let collection: Map<String, Value> = COLLECTION_HEADERS
        .iter()
        .filter_map(|(header, field)| {
            let (_, value) = headers.iter().rfind(|(name, _)| name == header)?;
            let value = i64::try_from(mp_config::parse_py_int(value)?).ok()?;
            Some(((*field).to_owned(), value.into()))
        })
        .collect();
    if collection.is_empty() {
        return Value::Object(payload);
    }
    let mut out = Map::new();
    out.insert("collection".to_owned(), Value::Object(collection));
    out.extend(payload.into_iter().filter(|(key, _)| key != "collection"));
    Value::Object(out)
}

async fn execute(
    host: &dyn Host,
    operation: &Operation,
    caller: Caller,
    arguments: &Map<String, Value>,
) -> Result<String, Unavailable> {
    let path = render_path(&operation.path, arguments.get("path_params"))?;
    let mut query = match arguments.get("query") {
        Some(Value::Object(query)) => query.clone(),
        _ => Map::new(),
    };
    let mut body = arguments.get("body").cloned();
    if operation.method == "GET" {
        match body.take() {
            Some(Value::Object(extra)) => query.extend(extra),
            Some(_) => return Err(Unavailable::new("GET operation 的 body 必须是 JSON 对象")),
            None => {}
        }
    }
    let seconds = if operation.id == "search.torrents" {
        SEARCH_SECONDS
    } else {
        REQUEST_SECONDS
    };
    let failed = |uncertain: bool| Unavailable {
        message: format!("MoviePilot API 请求失败: {}", operation.id),
        uncertain: uncertain && !operation.is_read(),
    };
    let response = host
        .call_api(ApiRequest {
            method: operation.method.clone(),
            path,
            query: query_pairs(&query),
            body,
            caller,
            timeout: Duration::from_secs(seconds),
        })
        .await
        .map_err(|kind| {
            tracing::warn!(
                "MCP API 请求失败: operation={} error_type={kind}",
                operation.id
            );
            failed(true)
        })?;
    let payload: Value = serde_json::from_slice(&response.body).map_err(|_| {
        tracing::warn!(
            "MCP API 请求失败: operation={} error_type=JSONDecodeError",
            operation.id
        );
        failed(response.status < 400)
    })?;
    if response.status >= 400 {
        return Ok(receipt!({
            "success": false,
            "error": "api_error",
            "status_code": response.status,
            "data": payload,
        }));
    }
    Ok(py::dumps(&attach_collection(payload, &response.headers)))
}

/// 参数被接口拒绝时补上输入合同；立即执行调度任务的回执标记为未完成。
fn decorate(operation_id: &str, result: String) -> String {
    let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&result) else {
        return result;
    };
    if payload
        .get("error")
        .is_some_and(|error| error == "api_error")
        && payload
            .get("status_code")
            .is_some_and(|status| status == 400 || status == 422)
    {
        payload.insert("operation_id".to_owned(), operation_id.into());
        payload.insert(
            "message".to_owned(),
            format!("{operation_id} 被 API 拒绝，请根据 input_contract 修正输入后重试。").into(),
        );
        payload.insert(
            "input_contract".to_owned(),
            arguments::input_contract(operation_id),
        );
        return py::dumps(&Value::Object(payload));
    }
    if operation_id == "scheduler.run"
        && payload.get("success") == Some(&Value::Bool(true))
        && inspect(&result) == Outcome::Succeeded
    {
        payload.insert("execution_outcome".to_owned(), "pending".into());
        return py::dumps(&Value::Object(payload));
    }
    result
}

/// 执行一次网关调用；`arguments` 已去掉确认令牌。
pub(crate) async fn run(
    host: &dyn Host,
    tier: Tier,
    principal: &Principal,
    arguments: &Map<String, Value>,
) -> String {
    let id = arguments.get("operation_id").cloned().unwrap_or_default();
    let Some(operation) = id.as_str().and_then(catalog::find) else {
        return receipt!({
            "success": false,
            "error": "unknown_operation",
            "message": format!("未允许的 MoviePilot API 操作：{}", py::text(&id)),
        });
    };
    let id = operation.id.as_str();
    if operation.tier != tier {
        let tool = operation.tier.tool();
        return receipt!({
            "success": false,
            "error": "wrong_tool_tier",
            "operation_id": id,
            "message": format!("{id} 属于 {} 级别，请改用 {tool} 工具调用。", operation.tier.as_str()),
            "tool": tool,
        });
    }
    let mut arguments = arguments.clone();
    if let Some(body) = arguments.get_mut("body") {
        *body = arguments::restore_body(body.take());
    }
    // 三个容器给出 null 等同没有提供。
    arguments.retain(|key, value| {
        !(value.is_null() && matches!(key.as_str(), "path_params" | "query" | "body"))
    });
    let checked = arguments::canonical(&arguments).and_then(|canonical| {
        if id == "plugin.config.update" && sanitize::contains_redacted(&canonical["body"]) {
            return Err(arguments::ArgumentError {
                path: String::new(),
                detail: "插件配置包含脱敏占位符，不能写回；请在插件配置界面修改".to_owned(),
            });
        }
        Ok(())
    });
    if let Err(error) = checked {
        return invalid(id, &error);
    }
    let result = async {
        let caller = match principal {
            Principal::Admin => Caller {
                user: host.superuser().await.map_err(Unavailable::new)?,
                narrowed: None,
            },
            Principal::Key(key) => {
                let caller = key_caller(host, key).await?;
                let media_type = media_type(arguments.get("query"), arguments.get("body"));
                if let Err(message) = authorize(key, &caller, operation, media_type.as_deref()) {
                    return Ok(denied(&message));
                }
                caller
            }
        };
        let result = execute(host, operation, caller, &arguments).await?;
        Ok(decorate(id, result))
    }
    .await;
    result.unwrap_or_else(Unavailable::receipt)
}
