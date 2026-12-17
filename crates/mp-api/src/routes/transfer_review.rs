//! durable 整理的人工复核与手动整理历史检测（Python `app/api/endpoints/transfer.py`，工单 #47）。
//!
//! - `GET /transfer/tasks/manual-reviews`、`GET /transfer/tasks/{task_id}/manual-review`：分页与单个
//!   查询待复核（或已判定等待恢复）的任务，步骤错误按 `_public_transfer_message` 折叠空白；
//! - `POST /transfer/tasks/{task_id}/manual-review`：人工判定步骤外部结果（`not_applied`/`applied`），
//!   状态冲突为 409；
//! - `POST /transfer/tasks/{task_id}/manual-review/discard`：放弃人工复核任务，不触碰任何文件；
//! - `POST /transfer/manual/history`：查询手动整理所选文件命中的成功整理记录。
//!
//! 与 Python 版的差异：`POST /transfer/manual/history` 的 `logid`/`logids` 超出数据库整数范围时按
//! “整理记录不存在”回复（Python 由数据库驱动报错为 500）。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::store::UserRecord;
use mp_history::transfer_history;
use mp_storage::FileItem;
use mp_storage::instances::{StorageRecord, StorageSnapshot};
use mp_transfer_exec::ExecError;
use mp_transfer_exec::feedback::public_transfer_message;
use mp_transfer_exec::model::{
    ExecutionState, ManualReviewDecision, ManualReviewTaskView, StepResult,
};
use mp_transfer_exec::repository::ExecutionRepository;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, ValidationIssue, int_message};
use crate::routes::history::{Body, json_object, optional_identity, value_error};
use crate::routes::storage_files::item_from_object;
use crate::routes::system::system_config;

/// 人工复核状态冲突的公开文案。
const REVIEW_CONFLICT: &str = "整理任务状态已变化，请刷新后重试";
/// 复核理由的最大长度（字符）。
const REASON_MAX_LENGTH: usize = 2000;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const LIST: &[Param] = &[
        Param::literal("state", &["manual_review", "retry_wait"]),
        Param::int_range("page", Some(1), None),
        Param::int_range("page_size", Some(1), Some(100)),
    ];
    vec![
        route(
            Method::GET,
            "/transfer/tasks/manual-reviews",
            Guard::ManageUser,
            LIST,
            get(list_manual_reviews),
        ),
        route(
            Method::GET,
            "/transfer/tasks/{task_id}/manual-review",
            Guard::ManageUser,
            &[],
            get(get_manual_review),
        ),
        route(
            Method::POST,
            "/transfer/tasks/{task_id}/manual-review",
            Guard::ManageUser,
            &[],
            post(resolve_manual_review),
        ),
        route(
            Method::POST,
            "/transfer/tasks/{task_id}/manual-review/discard",
            Guard::ManageUser,
            &[],
            post(discard_manual_review),
        ),
        route(
            Method::POST,
            "/transfer/manual/history",
            Guard::ManageUser,
            &[],
            post(manual_transfer_history),
        ),
    ]
}

fn repository(state: &AppState) -> Result<ExecutionRepository, ApiError> {
    let service = state.auth()?;
    Ok(ExecutionRepository::new(
        service.pool().clone(),
        state.history().clock,
    ))
}

impl From<ExecError> for ApiError {
    fn from(error: ExecError) -> Self {
        Self::internal(&error)
    }
}

// ---------------------------------------------------------------------------
// 人工复核
// ---------------------------------------------------------------------------

/// `_manual_review_task_data`：严格公开的人工复核任务。
fn task_data(task: &ManualReviewTaskView) -> Value {
    json!({
        "task_id": task.task_id,
        "source": {"storage": task.source_storage, "path": task.source_path},
        "state": task.state.as_str(),
        "step": {
            "operation_id": task.step.operation_id,
            "kind": task.step.kind,
            "intent": task.step.intent,
            "evidence": task.step.evidence,
            "error": public_transfer_message(task.step.error.as_deref()),
        },
        "review_revision": task.review_revision,
    })
}

/// `_manual_review_actor`：按名称与用户 ID 的稳定顺序提取操作者。
fn actor(user: &UserRecord) -> String {
    let name = mp_history::py::strip(&user.name);
    if name.is_empty() {
        user.id.to_string()
    } else {
        name.to_owned()
    }
}

/// `GET /transfer/tasks/manual-reviews`：分页查询人工复核任务。
async fn list_manual_reviews(
    State(state): State<AppState>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let filter = match ctx.query.str("state") {
        Some("retry_wait") => ExecutionState::RetryWait,
        _ => ExecutionState::ManualReview,
    };
    let page = ctx.query.int("page").unwrap_or(1);
    let page_size = ctx.query.int("page_size").unwrap_or(30);
    let result = repository(&state)?
        .list_manual_reviews(filter, page, page_size)
        .await?;
    Ok(response::ok(json!({
        "items": result.items.iter().map(task_data).collect::<Vec<_>>(),
        "total": result.total,
        "page": result.page,
        "page_size": result.page_size,
    })))
}

/// `GET /transfer/tasks/{task_id}/manual-review`：单个人工复核任务。
async fn get_manual_review(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> Result<Response, ApiError> {
    match repository(&state)?.get_manual_review(&task_id).await? {
        Some(task) => Ok(response::ok(task_data(&task))),
        None => Err(ApiError::not_found("人工复核任务不存在")),
    }
}

/// `str_strip_whitespace` 的字符串字段：去首尾空白后校验长度。
fn stripped_str(
    body: &mut Body<'_>,
    field: &str,
    default: Option<&str>,
    min_length: usize,
) -> Option<String> {
    let text = match body.get(field) {
        None => {
            if default.is_none() {
                body.missing(field);
            }
            return default.map(str::to_owned);
        }
        // pydantic-core 的 `str_strip_whitespace` 按 Unicode 空白去除首尾。
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(_) => {
            body.issue(field, "Input should be a valid string", "string_type");
            return None;
        }
    };
    let length = text.chars().count();
    if length < min_length {
        body.issue(
            field,
            format!(
                "String should have at least {min_length} character{}",
                if min_length == 1 { "" } else { "s" }
            ),
            "string_too_short",
        );
        return None;
    }
    if length > REASON_MAX_LENGTH && field == "reason" {
        body.issue(
            field,
            format!("String should have at most {REASON_MAX_LENGTH} characters"),
            "string_too_long",
        );
        return None;
    }
    Some(text)
}

/// `TransferManualReviewRequest`。
struct ReviewRequest {
    operation_id: String,
    decision: ManualReviewDecision,
    reason: String,
    result_payload: Option<Map<String, Value>>,
}

fn review_request(object: &Map<String, Value>) -> Result<ReviewRequest, ApiError> {
    let mut body = Body::new(object);
    let operation_id = stripped_str(&mut body, "operation_id", None, 1);
    let decision = body
        .literal("decision", &["not_applied", "applied"])
        .and_then(|text| ManualReviewDecision::parse(&text));
    let reason = stripped_str(&mut body, "reason", Some(""), 0);
    let result_payload = match body.get("result_payload") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map.clone()),
        Some(_) => {
            body.issue(
                "result_payload",
                "Input should be a valid dictionary",
                "dict_type",
            );
            None
        }
    };
    body.extra(&["operation_id", "decision", "reason", "result_payload"]);
    body.finish()?;
    let (Some(operation_id), Some(decision), Some(reason)) = (operation_id, decision, reason)
    else {
        return Err(ApiError::internal(&"请求体无效"));
    };
    if decision == ManualReviewDecision::Applied && result_payload.is_none() {
        return Err(value_error("判定为 applied 时必须提供 result_payload"));
    }
    Ok(ReviewRequest {
        operation_id,
        decision,
        reason,
        result_payload,
    })
}

/// `POST /transfer/tasks/{task_id}/manual-review`：人工判定步骤外部结果。
async fn resolve_manual_review(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let request = review_request(&object)?;
    let result = request.result_payload.map(StepResult::new);
    let resolved = repository(&state)?
        .resolve_manual_review(
            &task_id,
            &request.operation_id,
            request.decision,
            &actor(ctx.user()?),
            &request.reason,
            result.as_ref(),
        )
        .await;
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(ExecError::Conflict(message) | ExecError::LeaseLost(message)) => {
            tracing::warn!("整理人工复核请求冲突：{message}");
            return Err(ApiError::new(StatusCode::CONFLICT, REVIEW_CONFLICT));
        }
        Err(error) => return Err(error.into()),
    };
    Ok(response::ok(json!({
        "task_id": resolved.task_id,
        "operation_id": resolved.operation_id,
        "decision": resolved.decision.as_str(),
        "state": resolved.state.as_str(),
        "review_revision": resolved.review_revision,
    })))
}

/// `POST /transfer/tasks/{task_id}/manual-review/discard`：放弃人工复核任务，保留文件。
async fn discard_manual_review(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let mut fields = Body::new(&object);
    let operation_id = stripped_str(&mut fields, "operation_id", None, 1);
    stripped_str(&mut fields, "reason", Some(""), 0);
    fields.extra(&["operation_id", "reason"]);
    fields.finish()?;
    let Some(operation_id) = operation_id else {
        return Err(ApiError::internal(&"请求体无效"));
    };
    let discarded = match repository(&state)?
        .discard_manual_review(&task_id, &operation_id)
        .await
    {
        Ok(discarded) => discarded,
        Err(ExecError::Conflict(message) | ExecError::LeaseLost(message)) => {
            tracing::warn!("整理人工复核放弃请求冲突：{message}");
            return Err(ApiError::new(StatusCode::CONFLICT, REVIEW_CONFLICT));
        }
        Err(error) => return Err(error.into()),
    };
    Ok(response::ok(json!({
        "task_id": discarded.task_id,
        "operation_id": discarded.operation_id,
        "discarded": discarded.discarded,
        "message": discarded.message,
    })))
}

// ---------------------------------------------------------------------------
// 手动整理历史检测
// ---------------------------------------------------------------------------

const MANUAL_STR_FIELDS: [&str; 10] = [
    "target_storage",
    "target_path",
    "media_id",
    "type_name",
    "transfer_type",
    "episode_format",
    "episode_detail",
    "episode_part",
    "episode_offset",
    "episode_group",
];

/// `ManualTransferItem` 中本接口用到的来源。
#[derive(Default)]
struct ManualSources {
    fileitem: Option<FileItem>,
    fileitems: Option<Vec<FileItem>>,
    logid: Option<i64>,
    logids: Option<Vec<i64>>,
}

fn model_attributes_issue(location: &[Value]) -> ValidationIssue {
    ValidationIssue {
        location: location.to_vec(),
        message: "Input should be a valid dictionary or object to extract fields from".to_owned(),
        error_type: "model_attributes_type",
    }
}

/// `Optional[FileItem]` 字段。
fn optional_fileitem(
    value: Option<&Value>,
    location: &[Value],
    issues: &mut Vec<ValidationIssue>,
) -> Option<FileItem> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Object(object)) => Some(item_from_object(object, location, issues)),
        Some(_) => {
            issues.push(model_attributes_issue(location));
            None
        }
    }
}

/// `Optional[List[T]]` 字段：逐项以 `item` 校验，位置带下标。
fn optional_list<T>(
    value: Option<&Value>,
    field: &str,
    issues: &mut Vec<ValidationIssue>,
    mut item: impl FnMut(&Value, &[Value], &mut Vec<ValidationIssue>) -> Option<T>,
) -> Option<Vec<T>> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Array(values)) => {
            let mut out = Vec::with_capacity(values.len());
            for (index, value) in values.iter().enumerate() {
                let location = [json!("body"), json!(field), json!(index)];
                if let Some(parsed) = item(value, &location, issues) {
                    out.push(parsed);
                }
            }
            Some(out)
        }
        Some(_) => {
            issues.push(ValidationIssue::new(
                &["body", field],
                "Input should be a valid list",
                "list_type",
            ));
            None
        }
    }
}

/// `OptionalMediaIdentityMixin._normalize_legacy_media_source`：旧 `source` 键迁移为 `media_source`。
fn normalize_legacy_source(object: &Map<String, Value>) -> Map<String, Value> {
    let legacy = object
        .get("source")
        .and_then(Value::as_str)
        .filter(|source| !source.is_empty())
        .filter(|source| mp_recognize::identity::normalize_source(source).is_some());
    match legacy {
        Some(source) if !object.contains_key("media_source") && object.contains_key("media_id") => {
            let mut normalized = object.clone();
            normalized.insert("media_source".to_owned(), Value::String(source.to_owned()));
            normalized
        }
        _ => object.clone(),
    }
}

/// 按 `ManualTransferItem` 校验请求体，返回本接口用到的来源字段。
fn manual_transfer_item(object: &Map<String, Value>) -> Result<ManualSources, ApiError> {
    let object = normalize_legacy_source(object);
    let mut body = Body::new(&object);
    let mut sources = ManualSources::default();
    let mut source = None;
    for field in [
        "fileitem",
        "fileitems",
        "logid",
        "logids",
        "target_storage",
        "target_path",
        "media_source",
        "media_id",
        "type_name",
        "season",
        "transfer_type",
        "episode_format",
        "episode_detail",
        "episode_part",
        "episode_offset",
        "min_filesize",
        "scrape",
        "library_type_folder",
        "library_category_folder",
        "from_history",
        "episode_group",
        "preview",
        "reorganize",
        "skip_success",
    ] {
        match field {
            "fileitem" => {
                let location = [json!("body"), json!(field)];
                sources.fileitem = optional_fileitem(body.get(field), &location, &mut body.issues);
            }
            "fileitems" => {
                let value = body.get(field);
                sources.fileitems =
                    optional_list(value, field, &mut body.issues, |value, location, issues| {
                        if value.is_null() {
                            issues.push(model_attributes_issue(location));
                            return None;
                        }
                        optional_fileitem(Some(value), location, issues)
                    });
            }
            "logid" => sources.logid = body.int(field, false, None),
            "logids" => {
                let value = body.get(field);
                sources.logids =
                    optional_list(value, field, &mut body.issues, |value, location, issues| {
                        let (kind, parsed) = match mp_auth::lax::optional_int(Some(value)) {
                            Ok(Some(n)) if !value.is_null() => return Some(n),
                            Ok(_) => ("int_type", None::<i64>),
                            Err(e) => (e.0, None),
                        };
                        issues.push(ValidationIssue {
                            location: location.to_vec(),
                            message: int_message(kind).to_owned(),
                            error_type: kind,
                        });
                        parsed
                    });
            }
            "media_source" => source = body.media_source(field, false),
            "season" | "min_filesize" => {
                body.int(field, false, None);
            }
            "skip_success" => {
                body.optional_bool(field, false);
            }
            "scrape"
            | "library_type_folder"
            | "library_category_folder"
            | "from_history"
            | "preview"
            | "reorganize" => {
                body.optional_bool(field, true);
            }
            _ => {
                debug_assert!(MANUAL_STR_FIELDS.contains(&field));
                body.optional_str(field);
            }
        }
    }
    if body.issues.is_empty() {
        optional_identity(&body, source.as_deref())?;
    }
    body.finish()?;
    Ok(sources)
}

/// `_restore_history_fileitem`：历史中的文件项快照（非对象为 `None`，不合法时 500）。
fn restore_history_fileitem(payload: Option<&Value>) -> Result<Option<FileItem>, ApiError> {
    let Some(Value::Object(object)) = payload else {
        return Ok(None);
    };
    let mut issues = Vec::new();
    let item = item_from_object(object, &[], &mut issues);
    if issues.is_empty() {
        Ok(Some(item))
    } else {
        Err(ApiError::internal(&"整理记录文件项无效"))
    }
}

/// 按主键取历史并选出手动整理的源文件项；失败时返回公开文案。
async fn history_fileitem(
    conn: &mut sqlx::PgConnection,
    logid: i64,
) -> Result<Result<FileItem, String>, ApiError> {
    let history = match i32::try_from(logid) {
        Ok(id) => transfer_history::get(conn, id).await?,
        Err(_) => None,
    };
    let Some(history) = history else {
        return Ok(Err(format!("整理记录不存在，ID：{logid}")));
    };
    let moved = history.status.unwrap_or(false)
        && history.mode.as_deref().unwrap_or_default().contains("move");
    let payload = if moved {
        history.dest_fileitem.as_ref()
    } else {
        history.src_fileitem.as_ref()
    };
    Ok(
        restore_history_fileitem(payload)?
            .ok_or_else(|| format!("整理记录缺少文件项，ID：{logid}")),
    )
}

/// `_resolve_manual_transfer_source_fileitems`：从手动整理请求中解析源文件项。
async fn source_fileitems(
    conn: &mut sqlx::PgConnection,
    sources: ManualSources,
) -> Result<Result<Vec<FileItem>, String>, ApiError> {
    let logids = match (sources.logids, sources.logid) {
        (Some(ids), _) if !ids.is_empty() => ids,
        (_, Some(id)) if id != 0 => vec![id],
        _ => {
            return Ok(Ok(match sources.fileitems {
                Some(items) if !items.is_empty() => items,
                _ => sources.fileitem.into_iter().collect(),
            }));
        }
    };
    let mut items = Vec::with_capacity(logids.len());
    for logid in logids {
        match history_fileitem(conn, logid).await? {
            Ok(item) => items.push(item),
            Err(message) => return Ok(Err(message)),
        }
    }
    Ok(Ok(items))
}

fn item_path(item: &FileItem) -> Option<&str> {
    item.path
        .as_deref()
        .and_then(|path| path.to_str())
        .filter(|path| !path.is_empty())
}

fn item_storage(item: &FileItem) -> &str {
    item.storage
        .as_deref()
        .filter(|storage| !storage.is_empty())
        .unwrap_or("local")
}

/// `POST /transfer/manual/history`：查询文件或目录命中的成功整理记录。
async fn manual_transfer_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let sources = manual_transfer_item(&object)?;
    let service = state.auth()?;
    let mut conn = service.pool().acquire().await?;
    let items = match source_fileitems(&mut conn, sources).await? {
        Ok(items) => items,
        Err(message) => return Ok(response::fail(&message)),
    };
    // `_deduplicate_fileitems`：按（存储，路径）去重并跳过空路径。
    let mut seen = std::collections::HashSet::new();
    let items: Vec<FileItem> = items
        .into_iter()
        .filter(|item| {
            item_path(item)
                .is_some_and(|path| seen.insert((item_storage(item).to_owned(), path.to_owned())))
        })
        .collect();
    // `get_manual_transfer_histories`：各存储引用（含首实例的类型别名）下的成功记录，按主键去重。
    let records: Vec<StorageRecord> = system_config(&service, "Storages")
        .await?
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let snapshot = StorageSnapshot::new(&records);
    let mut histories = std::collections::HashSet::new();
    for item in &items {
        let Some(path) = item_path(item) else {
            continue;
        };
        let storage = item_storage(item);
        let recursive = item.kind.as_deref() == Some("dir");
        let mut references = vec![storage.to_owned()];
        for alias in snapshot.get_aliases(storage) {
            if !references.contains(&alias) {
                references.push(alias);
            }
        }
        for reference in &references {
            let by_src =
                transfer_history::list_success_by_src(&mut conn, path, Some(reference), recursive)
                    .await?;
            let by_dest = transfer_history::list_success_move_by_dest(
                &mut conn,
                path,
                Some(reference),
                recursive,
            )
            .await?;
            histories.extend(by_src.iter().chain(&by_dest).map(|history| history.id));
        }
    }
    Ok(response::ok(json!({
        "reorganize": !histories.is_empty(),
        "history_count": histories.len(),
    })))
}
