//! 媒体分类策略、字段目录、预览、影响分析与版本管理（Python
//! `app/api/endpoints/classification.py`），以及 `/media/category`、`/media/category/config`
//! （`media.py`）。
//!
//! 策略状态经 [`AppState::classification`] 的运行时读写：发布与回滚在事务内锁定
//! `MediaClassificationPolicy` 与 `Directories` 两行（见 `mp_classify::store`）。

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post, put};
use mp_classify::analysis::{self, ImpactRequest, PreviewInput};
use mp_classify::model::{Policy, ValidationResult, from_normalized, to_value};
use mp_classify::runtime::RuntimeError;
use mp_classify::schema::{self, ErrorItem, Validated};
use mp_classify::vocabulary;
use serde_json::{Value, json};

use crate::AppState;
use crate::classification::{Classification, RecognizerLookup};
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, Fields};

const CONFLICT_MESSAGE: &str = "分类策略已被其他会话更新，请重新加载或合并后再发布";
const REVISION_HEADER: &str = "x-classification-current-revision";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const TEMPLATE: &[Param] = &[Param::str("template")];
    vec![
        route(
            Method::GET,
            "/media/category/config",
            Guard::ActiveUser,
            &[],
            get(category_config),
        ),
        route(
            Method::GET,
            "/media/category",
            Guard::Token,
            &[],
            get(category),
        ),
        route(
            Method::GET,
            "/media/classification/policy",
            Guard::ActiveUser,
            TEMPLATE,
            get(get_policy),
        ),
        route(
            Method::PUT,
            "/media/classification/policy",
            Guard::Superuser,
            &[],
            put(publish_policy),
        ),
        route(
            Method::GET,
            "/media/classification/fields",
            Guard::ActiveUser,
            &[],
            get(fields),
        ),
        route(
            Method::POST,
            "/media/classification/validate",
            Guard::Superuser,
            &[],
            post(validate_policy),
        ),
        route(
            Method::POST,
            "/media/classification/preview",
            Guard::ActiveUser,
            &[],
            post(preview_policy),
        ),
        route(
            Method::POST,
            "/media/classification/impact",
            Guard::Superuser,
            &[],
            post(analyze_impact),
        ),
        route(
            Method::GET,
            "/media/classification/history",
            Guard::Superuser,
            &[],
            get(history),
        ),
        route(
            Method::POST,
            "/media/classification/rollback/{revision}",
            Guard::Superuser,
            &[],
            post(rollback_policy),
        ),
    ]
}

async fn classification(state: &AppState) -> Result<Arc<Classification>, ApiError> {
    let service = state.auth()?;
    state.classification(&service).await
}

// ---------------------------------------------------------------------------
// 请求体与错误响应
// ---------------------------------------------------------------------------

fn unprocessable(items: Vec<Value>) -> ApiError {
    ApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: "请求参数不正确".to_owned(),
        data: Box::new(Value::Array(items)),
        headers: Vec::new(),
    }
}

fn error_items(prefix: &str, errors: Vec<ErrorItem>) -> Vec<Value> {
    errors
        .into_iter()
        .map(|error| {
            let mut location = vec![json!(prefix)];
            location.extend(error.loc);
            // FastAPI 以 `from_attributes=True` 校验请求体：嵌套模型收到非对象时报属性提取错误。
            let (message, kind) = if error.kind == "model_type" {
                (
                    "Input should be a valid dictionary or object to extract fields from"
                        .to_owned(),
                    "model_attributes_type".to_owned(),
                )
            } else {
                (error.msg, error.kind)
            };
            json!({"location": location, "message": message, "error_type": kind})
        })
        .collect()
}

/// 解析并校验 JSON 请求体（`FastAPI` 单个模型参数）。JSON 语法错误单独报告；其余问题排在路径参数
/// 问题之后一起返回 422。
fn parse_body(
    headers: &HeaderMap,
    body: &Bytes,
    mut issues: Vec<Value>,
    validate: fn(&Value) -> Validated,
) -> Result<Value, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let fields = Fields::parse_json_body(body, content_type);
    if !fields.body_ok() {
        let body_issues: Vec<Value> = fields
            .issues
            .iter()
            .map(|issue| {
                json!({
                    "location": issue.location,
                    "message": issue.message,
                    "error_type": issue.error_type,
                })
            })
            .collect();
        if fields
            .issues
            .iter()
            .any(|issue| issue.error_type == "json_invalid")
        {
            return Err(unprocessable(body_issues));
        }
        issues.extend(body_issues);
        return Err(unprocessable(issues));
    }
    let value: Value = serde_json::from_slice(body).map_err(|error| ApiError::internal(&error))?;
    match validate(&value) {
        Ok(normalized) if issues.is_empty() => Ok(normalized),
        Ok(_) => Err(unprocessable(issues)),
        Err(errors) => {
            issues.extend(error_items("body", errors));
            Err(unprocessable(issues))
        }
    }
}

/// 409：前端可直接读取期望与当前 revision。
fn conflict(expected: i64, current: i64) -> ApiError {
    let mut error = ApiError::new(StatusCode::CONFLICT, CONFLICT_MESSAGE)
        .with_header(REVISION_HEADER, current.to_string());
    error.data = Box::new(json!({
        "code": "classification_revision_conflict",
        "expected_revision": expected,
        "current_revision": current,
    }));
    error
}

/// 422：保留完整字段路径与问题代码的策略校验结果。
fn invalid(result: &ValidationResult) -> ApiError {
    let mut error = ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "分类策略校验失败");
    error.data = Box::new(to_value(result));
    error
}

/// `_require_active_policy`：策略不可用时 503，提示为启动诊断（没有诊断时为“分类策略尚未初始化”）。
fn require_active(classification: &Classification) -> Result<Policy, ApiError> {
    classification.runtime.active().map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            classification.runtime.unavailable_message(),
        )
    })
}

fn policy_response(policy: &Policy) -> Response {
    response::ok(policy.to_value())
}

// ---------------------------------------------------------------------------
// 处理函数
// ---------------------------------------------------------------------------

/// `GET /media/category/config`：活动策略的旧格式投影；策略不可用时为启动时的旧配置快照。
async fn category_config(State(state): State<AppState>) -> Result<Response, ApiError> {
    let classification = classification(&state).await?;
    Ok(response::ok(classification.runtime.legacy_config()))
}

/// `GET /media/category`：按策略顺序列出启用的电影、电视剧分类名称。
async fn category(State(state): State<AppState>) -> Result<Response, ApiError> {
    let classification = classification(&state).await?;
    Ok(response::ok(classification.runtime.media_categories()))
}

/// `GET /media/classification/policy`：活动策略，或 `?template=default` 的内置默认策略。
async fn get_policy(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    match ctx.query.str("template") {
        Some("default") => Ok(policy_response(&vocabulary::default_policy())),
        Some(_) => Err(ApiError::bad_request("不支持的分类策略模板")),
        None => {
            let classification = classification(&state).await?;
            Ok(policy_response(&require_active(&classification)?))
        }
    }
}

/// `PUT /media/classification/policy`：以 CAS revision 发布完整策略。
async fn publish_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let request = parse_body(&headers, &body, Vec::new(), schema::publish_request)?;
    let classification = classification(&state).await?;
    let draft: Policy = from_normalized(request["policy"].clone());
    let expected = request["expected_revision"].as_i64().unwrap_or_default();
    match classification
        .runtime
        .publish_policy(&draft, expected)
        .await
    {
        Ok(policy) => Ok(policy_response(&policy)),
        Err(RuntimeError::Conflict { expected, current }) => Err(conflict(expected, current)),
        Err(RuntimeError::Validation(result)) => Err(invalid(&result)),
        Err(error @ RuntimeError::Corrupt) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error.to_string(),
        )),
        Err(error) => Err(ApiError::internal(&error)),
    }
}

/// `GET /media/classification/fields`：标准字段、动态扩展字段与结构限制。
async fn fields(State(state): State<AppState>) -> Result<Response, ApiError> {
    let classification = classification(&state).await?;
    Ok(response::ok(classification.runtime.field_catalog()))
}

/// `POST /media/classification/validate`：与发布相同的校验，不修改 revision 与历史。
async fn validate_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let request = parse_body(&headers, &body, Vec::new(), schema::validate_request)?;
    let classification = classification(&state).await?;
    let draft: Policy = from_normalized(request["policy"].clone());
    let result = classification.runtime.validate(&draft).await?;
    Ok(response::ok(to_value(&result)))
}

/// `POST /media/classification/preview`：对媒体详情或兼容事实执行策略，返回完整命中轨迹。
async fn preview_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let request = parse_body(&headers, &body, Vec::new(), schema::preview_request)?;
    let classification = classification(&state).await?;
    let draft: Option<Policy> =
        (!request["policy"].is_null()).then(|| from_normalized(request["policy"].clone()));
    if draft.is_none() {
        require_active(&classification)?;
    }
    let input = PreviewInput::from_normalized(&request["input"]);
    match analysis::preview(
        &classification.runtime,
        &classification.execution,
        &input,
        draft.as_ref(),
    )
    .await
    {
        Ok(Ok(evaluation)) => Ok(response::ok(to_value(&evaluation))),
        Ok(Err(error)) => Err(ApiError::internal(&error)),
        Err(RuntimeError::Validation(result)) => Err(invalid(&result)),
        Err(error) => Err(ApiError::internal(&error)),
    }
}

/// `POST /media/classification/impact`：重新读取近期历史对应的完整媒体详情后比较策略。
async fn analyze_impact(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let request = parse_body(&headers, &body, Vec::new(), schema::impact_request)?;
    let service = state.auth()?;
    let classification = state.classification(&service).await?;
    let lookup = RecognizerLookup(state.recognizer(&service));
    let request = ImpactRequest::from_normalized(&request);
    match analysis::impact(
        &classification.runtime,
        &classification.execution,
        &lookup,
        &request,
    )
    .await
    {
        Ok(analysis) => Ok(response::ok(analysis)),
        Err(RuntimeError::Conflict { expected, current }) => Err(conflict(expected, current)),
        Err(RuntimeError::Validation(result)) => Err(invalid(&result)),
        Err(error @ RuntimeError::NotInitialized) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            error.to_string(),
        )),
        Err(error) => Err(ApiError::internal(&error)),
    }
}

/// `GET /media/classification/history`：当前 revision 与从新到旧的有界历史。
async fn history(State(state): State<AppState>) -> Result<Response, ApiError> {
    let classification = classification(&state).await?;
    let active = require_active(&classification)?;
    let items: Vec<Value> = classification
        .runtime
        .history()
        .unwrap_or_default()
        .iter()
        .map(Policy::to_value)
        .collect();
    Ok(response::ok(
        json!({"active_revision": active.revision, "items": items}),
    ))
}

/// `POST /media/classification/rollback/{revision}`：把历史内容发布为新的 revision。
async fn rollback_policy(
    State(state): State<AppState>,
    Path(raw_revision): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let (revision, path_issues) = match schema::int(&Value::String(raw_revision)) {
        Ok(revision) => (revision, Vec::new()),
        Err(error) => (
            0,
            vec![json!({
                "location": ["path", "revision"],
                "message": error.msg,
                "error_type": error.kind,
            })],
        ),
    };
    let request = parse_body(&headers, &body, path_issues, schema::rollback_request)?;
    let classification = classification(&state).await?;
    require_active(&classification)?;
    let expected = request["expected_revision"].as_i64().unwrap_or_default();
    match classification.runtime.rollback(revision, expected).await {
        Ok(policy) => Ok(response::ok(json!({
            "restored_from_revision": revision,
            "policy": policy.to_value(),
        }))),
        Err(RuntimeError::Conflict { expected, current }) => Err(conflict(expected, current)),
        Err(RuntimeError::Validation(result)) => Err(invalid(&result)),
        Err(error @ RuntimeError::RevisionNotFound(_)) => {
            Err(ApiError::not_found(error.to_string()))
        }
        Err(error) => Err(ApiError::internal(&error)),
    }
}
