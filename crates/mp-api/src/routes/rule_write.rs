//! 内置规则查询与过滤规则、规则组的写入接口（Python `app/api/endpoints/rule.py`）。
//!
//! 内置规则给登录用户，写入只给超级管理员。校验与级联见 [`crate::rules_write`]。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use serde_json::{Value, json};

use crate::AppState;
use crate::catalog;
use crate::config_schema::{builtin_rules, request};
use crate::config_write::{WriteError, detached};
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::history::content_type;
use crate::rules_write;

/// 登记的路由。固定的 `reorder` 路径排在带名称的路径之前。
pub fn routes() -> Vec<Route> {
    const BUILTIN: &[Param] = &[Param::str_list("rule_ids")];
    vec![
        route(
            Method::GET,
            "/rule/builtin",
            Guard::ActiveUser,
            BUILTIN,
            get(builtin),
        ),
        route(
            Method::POST,
            "/rule/custom",
            Guard::Superuser,
            &[],
            post(add_custom),
        ),
        route(
            Method::PUT,
            "/rule/custom/reorder",
            Guard::Superuser,
            &[],
            put(reorder_custom),
        ),
        route(
            Method::PUT,
            "/rule/custom/{rule_id}",
            Guard::Superuser,
            &[],
            put(update_custom),
        ),
        route(
            Method::DELETE,
            "/rule/custom/{rule_id}",
            Guard::Superuser,
            &[],
            delete(delete_custom),
        )
        .also_at(&["/rule/custom/reorder"]),
        route(
            Method::POST,
            "/rule/groups",
            Guard::Superuser,
            &[],
            post(add_group),
        ),
        route(
            Method::PUT,
            "/rule/groups/reorder",
            Guard::Superuser,
            &[],
            put(reorder_groups),
        ),
        route(
            Method::PUT,
            "/rule/groups/{name:path}",
            Guard::Superuser,
            &[],
            put(update_group),
        )
        .also_at(&["/rule/groups/"]),
        route(
            Method::DELETE,
            "/rule/groups/{name:path}",
            Guard::Superuser,
            &[],
            delete(delete_group),
        )
        .also_at(&["/rule/groups/reorder", "/rule/groups/"]),
    ]
}

/// `GET /rule/builtin`：内置规则与规则串语法。
async fn builtin(ctx: Ctx) -> Result<Response, ApiError> {
    let ids = ctx.query.list("rule_ids").filter(|ids| !ids.is_empty());
    let rules: Vec<&Value> = builtin_rules()
        .iter()
        .filter(|rule| ids.is_none_or(|ids| ids.iter().any(|id| rule["id"] == id.as_str())))
        .collect();
    Ok(response::ok(json!({
        "count": rules.len(),
        "rule_string_syntax": catalog::rule_string_syntax(),
        "rules": rules,
    })))
}

/// 执行一条写命令；校验失败与并发冲突都以失败提示返回。
fn run<F>(work: F) -> crate::recognize::BoxFuture<'static, Result<Response, ApiError>>
where
    F: Future<Output = Result<Value, WriteError>> + Send + 'static,
{
    Box::pin(async move { finish(detached(async move { Ok(work.await) }).await?) })
}

fn finish(result: Result<Value, WriteError>) -> Result<Response, ApiError> {
    match result {
        Ok(data) => {
            let message = data["message"].as_str().unwrap_or_default().to_owned();
            Ok(response::reply(true, &message, data))
        }
        Err(
            WriteError::Invalid(message)
            | WriteError::Conflict(message)
            | WriteError::Corrupt(message),
        ) => Ok(response::fail(&message)),
        Err(WriteError::Internal(error)) => Err(error),
    }
}

/// `POST /rule/custom`。
async fn add_custom(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = request(
        "CustomFilterRuleCreateRequest",
        &body,
        content_type(&headers),
    )?;
    run(rules_write::add_custom(state, input)).await
}

/// `PUT /rule/custom/reorder`。
async fn reorder_custom(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = request(
        "CustomFilterRuleReorderRequest",
        &body,
        content_type(&headers),
    )?;
    run(rules_write::reorder_custom(state, input)).await
}

/// `PUT /rule/custom/{rule_id}`。
async fn update_custom(
    State(state): State<AppState>,
    Path(rule_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = request(
        "CustomFilterRuleUpdateRequest",
        &body,
        content_type(&headers),
    )?;
    run(rules_write::update_custom(state, rule_id, input)).await
}

/// 路径参数；挂在固定路径上时（见 [`Route::also_at`]）取最后一段。
fn name_or_last_segment(name: Option<Path<String>>, uri: &Uri) -> String {
    name.map_or_else(
        || {
            let last = uri.path().rsplit('/').next().unwrap_or_default();
            last.to_owned()
        },
        |Path(name)| name,
    )
}

/// `DELETE /rule/custom/{rule_id}`。
async fn delete_custom(
    State(state): State<AppState>,
    rule_id: Option<Path<String>>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let rule_id = name_or_last_segment(rule_id, &uri);
    run(rules_write::delete_custom(state, rule_id)).await
}

/// `POST /rule/groups`。
async fn add_group(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = request(
        "FilterRuleGroupCreateRequest",
        &body,
        content_type(&headers),
    )?;
    run(rules_write::add_group(state, input)).await
}

/// `PUT /rule/groups/reorder`。
async fn reorder_groups(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = request(
        "FilterRuleGroupReorderRequest",
        &body,
        content_type(&headers),
    )?;
    run(rules_write::reorder_groups(state, input)).await
}

/// `PUT /rule/groups/{name}`：名称可以带 `/`。
async fn update_group(
    State(state): State<AppState>,
    name: Option<Path<String>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = request(
        "FilterRuleGroupUpdateRequest",
        &body,
        content_type(&headers),
    )?;
    let name = name_or_last_segment(name, &uri);
    run(rules_write::update_group(state, name, input)).await
}

/// `DELETE /rule/groups/{name}`：名称可以带 `/`。
async fn delete_group(
    State(state): State<AppState>,
    name: Option<Path<String>>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let name = name_or_last_segment(name, &uri);
    run(rules_write::delete_group(state, name)).await
}
