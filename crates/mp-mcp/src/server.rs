//! 工具目录、一次工具调用的完整流程与 JSON-RPC 分派（Python `app/api/endpoints/mcp.py`、
//! `app/agent/tools/manager.py`）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use mp_auth::lax;
use serde_json::{Map, Value, json};

use crate::catalog::{self, Tier, ToolSpec};
use crate::confirm::{self, ConfirmationGate};
use crate::database::DatabaseCall;
use crate::host::{Host, Notice, ServiceResult, ToolFailure};
use crate::input::{self, Field, Kind, TEXT};
use crate::knowledge::{self, Knowledge};
use crate::principal::{Principal, visibility};
use crate::{gateway, projection, py, receipt, resources, result, sanitize, schema};

/// 支持的协议版本，第一项为默认。
pub const PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];
/// 选择输入合同详略的请求头。
pub const SCHEMA_MODE_HEADER: &str = "x-mcp-schema-mode";

const TOOL_TIMEOUT_SECONDS: u64 = 300;
const SEND_MESSAGE: &str = "send_message";
const DOWNLOADER: &str = "downloader_operation";
const MEDIASERVER: &str = "mediaserver_operation";
const DATABASE: &str = "database_operation";
const INSTRUCTIONS: &str = "MoviePilot MCP 服务器。业务 API 按风险分为 moviepilot_api_read / moviepilot_api_write / \
     moviepilot_api_dangerous 三个工具；调用前先通过 resources/read 读取 \
     moviepilot://skills/moviepilot-api/SKILL.md 等领域 Skill。需要确认的调用会返回 \
     confirmation_required 与 confirmation_token，取得用户同意后携带令牌以相同参数重试。";

/// 对外的工具定义。
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    /// 工具名
    pub name: &'static str,
    /// 用途说明
    pub description: &'static str,
    /// 输入合同
    pub input_schema: Value,
}

impl Tool {
    /// 协议里的工具条目，带行为注解。
    #[must_use]
    pub fn into_value(self) -> Value {
        let (read_only, destructive) = match self.name {
            knowledge::SEARCH | knowledge::READ => (true, false),
            DOWNLOADER | MEDIASERVER | DATABASE => (false, true),
            name => match Tier::of_tool(name) {
                Some(Tier::Read) => (true, false),
                Some(Tier::Dangerous) => (false, true),
                _ => (false, false),
            },
        };
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": {
                "readOnlyHint": read_only,
                "destructiveHint": destructive,
                "idempotentHint": read_only,
                "openWorldHint": true,
            },
        })
    }
}

/// JSON-RPC 端点的响应。
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// HTTP 状态码
    pub status: u16,
    /// 响应对象；通知没有响应体
    pub body: Option<Value>,
}

fn success(id: &Value, result: &Value) -> Reply {
    Reply {
        status: 200,
        body: Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
    }
}

fn failure(status: u16, id: &Value, code: i64, message: &str, data: Option<&str>) -> Reply {
    let mut error = json!({"code": code, "message": message});
    if let Some(data) = data {
        error["data"] = data.into();
    }
    Reply {
        status,
        body: Some(json!({"jsonrpc": "2.0", "id": id, "error": error})),
    }
}

/// 分派中的错误，对应 Python 的 `ValueError` 与其他异常。
enum Fault {
    Params(&'static str),
    Internal(String),
}

/// `value.get(key)`；不是对象时是内部错误（Python 的 `AttributeError`）。
fn attribute<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>, Fault> {
    match value {
        Value::Object(map) => Ok(map.get(key)),
        other => Err(Fault::Internal(format!(
            "'{}' object has no attribute 'get'",
            py::type_name(other)
        ))),
    }
}

/// 进程内共享的状态：确认令牌与资料引用。
#[derive(Debug, Default)]
pub struct Server {
    gate: ConfirmationGate,
    knowledge: Knowledge,
}

fn fields(tool: &str) -> (&'static [Field], bool) {
    const DOWNLOADER_FIELDS: &[Field] = &[
        Field::optional("client", TEXT),
        Field::required("action", TEXT),
        Field::defaulted("arguments", Kind::Object),
    ];
    const MEDIASERVER_FIELDS: &[Field] = &[
        Field::optional("server", TEXT),
        Field::required("action", TEXT),
        Field::defaulted("arguments", Kind::Object),
    ];
    const DATABASE_FIELDS: &[Field] = &[
        Field::required("action", TEXT),
        Field::defaulted("arguments", Kind::Object),
    ];
    const MESSAGE_FIELDS: &[Field] = &[
        Field::optional("message", TEXT),
        Field::optional("title", TEXT),
        Field::optional("image_url", TEXT),
        Field::optional("rich_message", TEXT),
    ];
    match tool {
        DOWNLOADER => (DOWNLOADER_FIELDS, true),
        MEDIASERVER => (MEDIASERVER_FIELDS, true),
        DATABASE => (DATABASE_FIELDS, true),
        SEND_MESSAGE => (MESSAGE_FIELDS, false),
        knowledge::SEARCH => (knowledge::SEARCH_FIELDS, true),
        knowledge::READ => (knowledge::READ_FIELDS, true),
        _ => (&[], false),
    }
}

fn text<'a>(arguments: &'a Map<String, Value>, key: &str) -> &'a str {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// 工具参数的问题，用 `; ` 连接；没有问题时为 `None`。
fn input_error(tool: &str, arguments: &Map<String, Value>) -> Option<String> {
    let (fields, strict) = fields(tool);
    let mut found = input::problems(fields, strict, arguments);
    if found.is_empty() {
        let root = match tool {
            SEND_MESSAGE
                if fields
                    .iter()
                    .all(|field| text(arguments, field.name).is_empty()) =>
            {
                Some("Value error, message、title、image_url、rich_message 至少需要提供一个")
            }
            knowledge::SEARCH
                if knowledge::contains_secret(
                    text(arguments, "query"),
                    text(arguments, "site"),
                ) =>
            {
                Some("Value error, 检索条件包含疑似凭据，请移除后重试")
            }
            _ => None,
        };
        if let Some(root) = root {
            found.push(format!("<root>: {root}"));
        }
        if tool == knowledge::READ && !knowledge::is_reference(text(arguments, "reference")) {
            found.push("reference: String should match pattern '^ref_[a-f0-9]{32}$'".to_owned());
        }
    }
    (!found.is_empty()).then(|| found.join("; "))
}

/// 服务工具需要确认时的原因（Python `_ServiceOperationTool.confirmation_reason`）。
///
/// 与 Python 版的有意差异：`database_operation.query` 带 `write` 时同样要求确认；Python 把它当作只读直接执行。
fn service_reason(tool: &str, arguments: &Map<String, Value>) -> Option<String> {
    let action = match arguments.get("action") {
        Some(value) if lax::py_truthy(value) => py::text(value),
        _ => String::new(),
    };
    let flag = |name: &str| {
        arguments
            .get("arguments")
            .and_then(|inner| inner.get(name))
            .is_some_and(|value| value == true)
    };
    let mut effect = catalog::actions(tool)
        .iter()
        .find(|spec| spec["action"] == action.as_str())
        .and_then(|spec| spec["effect"].as_str());
    if tool == DATABASE && action == "query" {
        if flag("show_secrets") {
            return Some("database_operation.query 将返回未脱敏的凭据配置行".to_owned());
        }
        if flag("write") {
            effect = Some("destructive_write");
        }
    }
    if effect == Some("safe_read") {
        return None;
    }
    Some(format!(
        "{tool}.{action} 会修改外部服务或数据（影响：{}）",
        effect.unwrap_or("unknown")
    ))
}

fn confirmation_reason(tool: &str, arguments: &Map<String, Value>) -> Option<String> {
    if let Some(tier) = Tier::of_tool(tool) {
        return gateway::confirmation_reason(tier, arguments);
    }
    matches!(tool, DOWNLOADER | MEDIASERVER | DATABASE)
        .then(|| service_reason(tool, arguments))
        .flatten()
}

fn is_enabled(host: &dyn Host, tool: &str) -> bool {
    match tool {
        DATABASE => host.database_enabled(),
        knowledge::SEARCH | knowledge::READ => {
            knowledge::active(&host.knowledge_config()).is_some()
        }
        _ => true,
    }
}

fn find(host: &dyn Host, name: &str) -> Option<&'static ToolSpec> {
    catalog::tools()
        .iter()
        .find(|tool| tool.name == name && is_enabled(host, name))
}

fn input_summary(arguments: &Map<String, Value>) -> String {
    sanitize::summarize(&Value::Object(arguments.clone()), 500)
}

fn result_summary(text: &str) -> String {
    sanitize::summarize(&Value::from(text), 500)
}

/// 个人密钥的审计日志：不含密钥明文与业务参数内容。
fn audit(principal: &Principal, tool: &str, arguments: &Map<String, Value>, outcome: &str) {
    let Some(key) = principal.key() else {
        return;
    };
    // 只记录目录里的标识，避免把误填的内容写进日志。
    let operation = Tier::of_tool(tool)
        .and_then(|_| arguments.get("operation_id"))
        .filter(|id| lax::py_truthy(id))
        .map_or("-", |id| {
            id.as_str()
                .and_then(catalog::find)
                .map_or("(未知操作)", |operation| operation.id.as_str())
        });
    let scopes = match &key.scopes {
        Some(scopes) if !scopes.is_empty() => scopes.join(","),
        _ => "inherit".to_owned(),
    };
    let tool = catalog::tools()
        .iter()
        .find(|spec| spec.name == tool)
        .map_or("(未知工具)", |spec| spec.name.as_str());
    tracing::info!(
        "MCP 个人密钥审计：key_id={}, user_id={}, username={}, tool={tool}, operation_id={operation}, \
         read_only={}, scopes={scopes}, outcome={outcome}",
        key.key_id,
        key.user.id,
        key.user.name,
        if key.read_only { "True" } else { "False" },
    );
}

async fn send_message(host: &dyn Host, arguments: &Map<String, Value>) -> String {
    let optional = |key: &str| {
        let value = text(arguments, key);
        (!value.is_empty()).then(|| value.to_owned())
    };
    let (message, rich, image) = (
        text(arguments, "message"),
        optional("rich_message"),
        optional("image_url"),
    );
    let mut title = text(arguments, "title").to_owned();
    if title.is_empty() && image.is_some() && message.is_empty() && rich.is_none() {
        "图片".clone_into(&mut title);
    }
    let notice = Notice {
        title,
        text: if message.is_empty() {
            rich.clone().unwrap_or_default()
        } else {
            message.to_owned()
        },
        image,
        rich_message: rich,
    };
    match host.send_message(notice).await {
        Ok(()) => "消息已发送".to_owned(),
        Err(error) => {
            tracing::error!("发送消息失败: {error}");
            receipt!({
                "success": false,
                "execution_outcome": "failed",
                "tool": SEND_MESSAGE,
                "error": format!("发送消息失败: {error}"),
            })
        }
    }
}

impl Server {
    /// 指定确认闸门（测试用）。
    #[must_use]
    pub fn with_gate(gate: ConfirmationGate) -> Self {
        Self {
            gate,
            knowledge: Knowledge::default(),
        }
    }

    /// 主体可见的工具；受限密钥按实时权限与密钥约束裁剪操作。
    #[must_use]
    pub fn tools(&self, host: &dyn Host, principal: &Principal) -> Vec<Tool> {
        let restricted = principal.restricted();
        let allowed: Box<dyn Fn(&str) -> bool> = match restricted {
            Some(key) => Box::new(visibility(key)),
            None => Box::new(|_| true),
        };
        catalog::tools()
            .iter()
            .filter(|spec| is_enabled(host, &spec.name))
            .filter_map(|spec| {
                let input_schema = match Tier::of_tool(&spec.name) {
                    Some(tier) => schema::for_tier(tier, &allowed)?,
                    None if restricted.is_some() => return None,
                    None => spec.input_schema.clone(),
                };
                Some(Tool {
                    name: &spec.name,
                    description: &spec.description,
                    input_schema,
                })
            })
            .collect()
    }

    /// 需要确认时签发或核销令牌；未确认时返回挑战回执，并从 `arguments` 移除令牌。
    fn check_confirmation(
        &self,
        tool: &str,
        arguments: &mut Map<String, Value>,
        principal: &Principal,
    ) -> Option<String> {
        let token = arguments.shift_remove(confirm::TOKEN_FIELD);
        let reason = confirmation_reason(tool, arguments)?;
        let key = principal.confirmation_key();
        if let Some(Value::String(token)) = &token
            && self.gate.consume(token, &key, tool, arguments)
        {
            return None;
        }
        let mut payload = json!({
            "success": false,
            "error": if token.is_none_or(|token| token.is_null()) {
                "confirmation_required"
            } else {
                "confirmation_invalid"
            },
            "message": format!(
                "该调用需要确认：{reason}。请向用户说明影响并取得同意后，在参数中加入 {} 并以完全相同的其余参数重试。",
                confirm::TOKEN_FIELD
            ),
            "tool": tool,
            confirm::TOKEN_FIELD: self.gate.issue(&key, tool, arguments),
            "expires_in_seconds": confirm::TTL_SECONDS,
            "execution_outcome": "not_executed",
        });
        if Tier::of_tool(tool).is_some() {
            payload["operation_id"] = arguments.get("operation_id").cloned().unwrap_or_default();
        }
        Some(py::dumps(&payload))
    }

    /// 执行一次工具调用；工具对主体不可见时返回错误说明。
    pub async fn call(
        &self,
        host: Arc<dyn Host>,
        principal: &Principal,
        tool: &str,
        arguments: &Value,
    ) -> Result<String, String> {
        let mut arguments = arguments.as_object().cloned().unwrap_or_default();
        let tier = Tier::of_tool(tool);
        if let Some(key) = principal.restricted()
            && !(if key.read_only {
                tier == Some(Tier::Read)
            } else {
                tier.is_some()
            })
        {
            audit(principal, tool, &arguments, "denied_scope");
            return Err(format!("工具 '{tool}' 未找到"));
        }
        // 只读模式或操作白名单必然拒绝时不签发令牌，直接由执行阶段拒绝。
        let denied = tier.is_some()
            && principal.key().is_some_and(|key| {
                arguments
                    .get("operation_id")
                    .and_then(Value::as_str)
                    .and_then(catalog::find)
                    .is_some_and(|operation| key.denies(operation))
            });
        if denied {
            arguments.shift_remove(confirm::TOKEN_FIELD);
        } else if find(host.as_ref(), tool).is_none() {
            return Ok(receipt!({
                "error": format!("工具 '{tool}' 未找到"),
                "execution_outcome": "failed",
                "recovery": "先读取当前工具目录并选择已公开的工具名称，不要重复调用不存在的工具。",
            }));
        } else if let Some(challenge) = self.check_confirmation(tool, &mut arguments, principal) {
            audit(principal, tool, &arguments, "confirmation_required");
            return Ok(challenge);
        }
        let result = self.run(host.as_ref(), principal, tool, &arguments).await;
        let outcome = if tier.is_some() && result.contains("\"permission_denied\"") {
            "denied_permission"
        } else {
            "executed"
        };
        audit(principal, tool, &arguments, outcome);
        Ok(result)
    }

    /// 校验参数，在时限内执行，记录脱敏的策略日志并限制结果长度。
    async fn run(
        &self,
        host: &dyn Host,
        principal: &Principal,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> String {
        if let Some(details) = input_error(tool, arguments) {
            return receipt!({
                "success": false,
                "error": "invalid_input",
                "message": format!("参数不符合 {tool} 的输入合同：{details}"),
                "execution_outcome": "failed",
                "recovery": "按工具 inputSchema 修正参数后重试。",
            });
        }
        let secret = tool == DATABASE || gateway::is_secret(arguments);
        tracing::debug!(
            "MCP工具策略: tool={tool}, input={}",
            // SQL 语句里可能写着凭据，脱敏规则认不出来。
            if tool == DATABASE {
                "{\"protected_input\": \"***\"}".to_owned()
            } else {
                input_summary(arguments)
            }
        );
        let started = Instant::now();
        let limit = Duration::from_secs(TOOL_TIMEOUT_SECONDS);
        let result = tokio::time::timeout(limit, self.execute(host, principal, tool, arguments));
        let elapsed = || started.elapsed().as_millis();
        match result.await {
            Ok(Ok(text)) => {
                tracing::info!(
                    "MCP工具执行结果: tool={tool}, duration_ms={}, outcome={}, result={}",
                    elapsed(),
                    result::inspect(&text).as_str(),
                    if secret {
                        "{\"protected_result\": \"***\"}".to_owned()
                    } else {
                        result_summary(&text)
                    }
                );
                result::limit(text, tool, result::MAX_CHARS)
            }
            Ok(Err(error)) => {
                let summary = sanitize::summarize_error(error.kind, &error.message);
                tracing::error!(
                    "调用工具 {tool} 时发生错误: duration_ms={}, error={}",
                    elapsed(),
                    if secret { error.kind } else { &summary }
                );
                receipt!({
                    "error": format!("调用工具 '{tool}' 时发生错误: {summary}"),
                    "execution_outcome": "failed",
                    "recovery": "根据错误信息修正输入或改用正确工具后重试；不要重复提交未确认的写入。",
                })
            }
            Err(_) => {
                let summary = sanitize::summarize_error(
                    "ToolExecutionTimeoutError",
                    &format!(
                        "工具 {tool} 执行超时（超过 {TOOL_TIMEOUT_SECONDS} 秒），已停止等待结果。\
                         若工具包含外部写操作，操作可能仍在继续，请先确认实际状态再重试。"
                    ),
                );
                tracing::warn!("{summary}");
                let read_only = matches!(tool, knowledge::SEARCH | knowledge::READ);
                receipt!({
                    "error": summary,
                    "execution_outcome": if read_only { "failed" } else { "unknown" },
                    "recovery": "工具结果未知时先核验实际状态，不要直接重复可能产生副作用的调用。",
                })
            }
        }
    }

    async fn execute(
        &self,
        host: &dyn Host,
        principal: &Principal,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> Result<String, ToolFailure> {
        if let Some(tier) = Tier::of_tool(tool) {
            return Ok(gateway::run(host, tier, principal, arguments).await);
        }
        let empty = Map::new();
        let inner = arguments
            .get("arguments")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let action = text(arguments, "action");
        let selected = |key: &str| Some(text(arguments, key)).filter(|name| !name.is_empty());
        let service: ServiceResult = match tool {
            SEND_MESSAGE => return Ok(send_message(host, arguments).await),
            knowledge::SEARCH => return Ok(self.knowledge.search(host, arguments).await),
            knowledge::READ => {
                let reference = text(arguments, "reference");
                return Ok(self.knowledge.read(host, reference).await);
            }
            DOWNLOADER => host.downloader(selected("client"), action, inner).await,
            MEDIASERVER => host.mediaserver(selected("server"), action, inner).await,
            DATABASE => host.database(DatabaseCall::parse(action, inner)?).await,
            _ => Err(ToolFailure::value(format!("工具 '{tool}' 未找到"))),
        };
        Ok(py::dumps_indent(&service?))
    }

    /// 处理一条 JSON-RPC 消息；`body` 是解析后的请求体或解析错误。
    pub async fn rpc(
        &self,
        host: Arc<dyn Host>,
        principal: &Principal,
        schema_mode: Option<&str>,
        body: Result<Value, String>,
    ) -> Reply {
        let body = match body {
            Ok(body) => body,
            Err(error) => {
                tracing::error!("解析请求体失败: {error}");
                return failure(400, &Value::Null, -32700, "Parse error", Some(&error));
            }
        };
        let id = body.get("id").cloned().unwrap_or_default();
        // 不支持批量请求：数组与其他非对象一律拒绝。
        if body.get("jsonrpc").is_none_or(|version| version != "2.0") {
            return failure(400, &id, -32600, "Invalid Request", None);
        }
        match self
            .dispatch(host, principal, schema_mode, &body, &id)
            .await
        {
            Ok(reply) => reply,
            Err(Fault::Params(message)) => {
                tracing::warn!("MCP 请求参数错误: {message}");
                failure(400, &id, -32602, "Invalid params", Some(message))
            }
            Err(Fault::Internal(message)) => {
                tracing::error!("处理 MCP 请求失败: {message}");
                failure(500, &id, -32603, "Internal error", Some(&message))
            }
        }
    }

    async fn dispatch(
        &self,
        host: Arc<dyn Host>,
        principal: &Principal,
        schema_mode: Option<&str>,
        body: &Value,
        id: &Value,
    ) -> Result<Reply, Fault> {
        let method = body.get("method").cloned().unwrap_or_default();
        let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = match method.as_str().unwrap_or_default() {
            "initialize" => initialize(host.as_ref(), &params)?,
            "notifications/initialized" if id.is_null() => {
                return Ok(Reply {
                    status: 204,
                    body: None,
                });
            }
            "notifications/initialized" => {
                let message = "initialized must be a notification";
                return Ok(failure(400, id, -32600, message, None));
            }
            "tools/list" => {
                let compact = schema_mode
                    .is_some_and(|mode| mp_config::py_strip(mode).eq_ignore_ascii_case("compact"));
                let tools: Vec<Value> = self
                    .tools(host.as_ref(), principal)
                    .into_iter()
                    .map(|mut tool| {
                        if compact && let Some(schema) = projection::project(&tool.input_schema) {
                            tool.input_schema = schema;
                        }
                        tool.into_value()
                    })
                    .collect();
                json!({"tools": tools})
            }
            "tools/call" => self.tools_call(host, principal, &params).await?,
            "resources/list" => json!({"resources": resources::list()}),
            "resources/templates/list" => json!({"resourceTemplates": []}),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str);
                let uri = uri
                    .filter(|uri| !uri.is_empty())
                    .ok_or(Fault::Params("Missing resource uri"))?;
                let Some(content) = resources::read(uri) else {
                    let message = "Resource not found";
                    return Ok(failure(200, id, -32002, message, Some("资源不存在")));
                };
                json!({"contents": [content]})
            }
            "ping" => json!({}),
            _ => {
                let message = format!("Method not found: {}", py::text(&method));
                return Ok(failure(200, id, -32601, &message, None));
            }
        };
        Ok(success(id, &result))
    }

    async fn tools_call(
        &self,
        host: Arc<dyn Host>,
        principal: &Principal,
        params: &Value,
    ) -> Result<Value, Fault> {
        let name = attribute(params, "name")?
            .filter(|name| lax::py_truthy(name))
            .map(py::text)
            .ok_or(Fault::Params("Missing tool name"))?;
        let arguments = params.get("arguments").cloned().unwrap_or_default();
        Ok(match self.call(host, principal, &name, &arguments).await {
            Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
            Err(error) => {
                tracing::error!("工具调用失败: {error}");
                json!({
                    "content": [{"type": "text", "text": format!("错误: {error}")}],
                    "isError": true,
                })
            }
        })
    }
}

fn initialize(host: &dyn Host, params: &Value) -> Result<Value, Fault> {
    let requested = attribute(params, "protocolVersion")?.cloned();
    let requested = requested.unwrap_or_default();
    let empty = json!({});
    let client = params.get("clientInfo").unwrap_or(&empty);
    let name = attribute(client, "name")?.cloned().unwrap_or_default();
    let version = requested
        .as_str()
        .filter(|version| PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    tracing::info!(
        "MCP 初始化请求: 客户端={}, 协议版本={}, 使用版本={version}",
        sanitize::summarize(&name, 100),
        sanitize::summarize(&requested, 100),
    );
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": {"listChanged": false},
            "resources": {"subscribe": false, "listChanged": false},
            "logging": {},
        },
        "serverInfo": {
            "name": "MoviePilot",
            "version": host.version(),
            "description": "MoviePilot MCP Server - 电影自动化管理工具",
        },
        "instructions": INSTRUCTIONS,
    }))
}
