//! `/mcp` 与 `/mcp/tools`：外部智能体使用的 MCP 端点与工具目录（Python `app/api/endpoints/mcp.py`，工单 #95）。
//!
//! 接受全局 `API_TOKEN` 或个人 MCP 密钥，网页登录令牌不能访问，见 [`crate::extract::McpAccess`]。协议、目录、确认、权限与
//! 脱敏在 `mp-mcp`；这里只解析请求，宿主能力见 [`crate::mcp`]。

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use mp_mcp::{SCHEMA_MODE_HEADER, Tool};
use mp_notify::http::json_loads;
use serde_json::{Value, json};

use super::history::content_type;
use crate::AppState;
use crate::config_schema::request;
use crate::config_write::detached;
use crate::extract::McpPrincipal;
use crate::mcp::{ApiHost, InProcessRouter, principal};
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, ErrorMessage, json_response};

const NAME: &[Param] = &[Param::required_str("tool_name")];

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(Method::POST, "/mcp", Guard::Mcp, &[], post(rpc)),
        route(Method::DELETE, "/mcp", Guard::Mcp, &[], delete(close)),
        route(Method::GET, "/mcp/tools", Guard::Mcp, PAGINATION, get(list))
            .collection(CollectionMode::Optional),
        route(Method::POST, "/mcp/tools/call", Guard::Mcp, &[], post(call)),
        route(
            Method::GET,
            "/mcp/tools/{tool_name}",
            Guard::Mcp,
            &[],
            get(info),
        )
        .path_params(NAME)
        .also_at(&["/mcp/tools/call"]),
        route(
            Method::GET,
            "/mcp/tools/{tool_name}/schema",
            Guard::Mcp,
            &[],
            get(schema),
        )
        .path_params(NAME),
    ]
}

/// 请求体解析成 JSON；失败时给出 Python 风格的说明。
fn parse(body: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(body).map_err(|error| error.to_string())?;
    json_loads(text).map_err(|error| error.to_string())
}

/// `POST /mcp`：JSON-RPC 2.0 端点，不支持批量请求。
async fn rpc(
    State(state): State<AppState>,
    Extension(access): Extension<McpPrincipal>,
    Extension(router): Extension<InProcessRouter>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let host = Arc::new(ApiHost::new(&state, router)?);
    let schema_mode = headers
        .get(SCHEMA_MODE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    detached(async move {
        let principal = principal(access);
        let reply = state
            .mcp()
            .rpc(host, &principal, schema_mode.as_deref(), parse(&body))
            .await;
        let status =
            StatusCode::from_u16(reply.status).map_err(|error| ApiError::internal(&error))?;
        Ok(match reply.body {
            Some(body) => json_response(status, &body),
            None => status.into_response(),
        })
    })
    .await
}

/// `/mcp` 的鉴权失败等错误按 JSON-RPC 格式返回（Python `_is_mcp_jsonrpc_request`），状态码与响应头不变。
pub(crate) async fn error_layer(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().trim_end_matches('/');
    let applies = path.strip_prefix(state.api_prefix()) == Some("/mcp");
    let response = next.run(request).await;
    let Some(ErrorMessage(message)) = response.extensions().get().filter(|_| applies) else {
        return response;
    };
    let (code, message) = match response.status().as_u16() {
        400 => (-32600, message.as_ref()),
        401 | 403 => (-32001, message.as_ref()),
        404 => (-32601, message.as_ref()),
        409 => (-32009, message.as_ref()),
        500 => (-32603, "Internal error"),
        _ => (-32000, message.as_ref()),
    };
    let error = json!({"code": code, "message": message, "data": null});
    let body = json!({"jsonrpc": "2.0", "id": null, "error": error});
    let mut wrapped = json_response(response.status(), &body);
    for (name, value) in response.headers() {
        if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
            wrapped.headers_mut().append(name, value.clone());
        }
    }
    wrapped
}

/// `DELETE /mcp`：服务端不保存会话，直接返回成功。
async fn close() -> StatusCode {
    StatusCode::NO_CONTENT
}

fn tools(
    state: &AppState,
    access: McpPrincipal,
    router: InProcessRouter,
) -> Result<Vec<Tool>, ApiError> {
    let host = ApiHost::new(state, router)?;
    Ok(state.mcp().tools(&host, &principal(access)))
}

/// `GET /mcp/tools`：当前主体可用的工具。
async fn list(
    State(state): State<AppState>,
    Extension(access): Extension<McpPrincipal>,
    Extension(router): Extension<InProcessRouter>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let tools = tools(&state, access, router)?;
    let items = tools.into_iter().map(Tool::into_value).collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

fn find(tools: Vec<Tool>, ctx: &Ctx) -> Result<Tool, ApiError> {
    let name = ctx.path.str("tool_name").unwrap_or_default();
    tools
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| ApiError::not_found(format!("工具 '{name}' 未找到")))
}

/// `GET /mcp/tools/{tool_name}`：工具的说明、注解与输入合同。
async fn info(
    State(state): State<AppState>,
    Extension(access): Extension<McpPrincipal>,
    Extension(router): Extension<InProcessRouter>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let tool = find(tools(&state, access, router)?, &ctx)?;
    Ok(response::ok(tool.into_value()))
}

/// `GET /mcp/tools/{tool_name}/schema`：工具的输入合同。
async fn schema(
    State(state): State<AppState>,
    Extension(access): Extension<McpPrincipal>,
    Extension(router): Extension<InProcessRouter>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let tool = find(tools(&state, access, router)?, &ctx)?;
    Ok(response::ok(tool.input_schema))
}

/// `POST /mcp/tools/call`：调用工具；确认、权限与脱敏和 `tools/call` 相同。
async fn call(
    State(state): State<AppState>,
    Extension(access): Extension<McpPrincipal>,
    Extension(router): Extension<InProcessRouter>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let fields = request("ToolCallRequest", &body, content_type(&headers))?;
    let host = Arc::new(ApiHost::new(&state, router)?);
    detached(async move {
        let name = fields.get("tool_name").and_then(Value::as_str);
        let name = name.unwrap_or_default();
        let arguments = fields.get("arguments").cloned().unwrap_or_default();
        let principal = principal(access);
        let result = state.mcp().call(host, &principal, name, &arguments).await;
        Ok(match result {
            Ok(text) => response::ok(json!({"result": text})),
            Err(error) => {
                tracing::error!("调用工具失败: {error}");
                response::fail("调用工具失败")
            }
        })
    })
    .await
}
