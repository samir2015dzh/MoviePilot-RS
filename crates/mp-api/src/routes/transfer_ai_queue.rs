//! `/transfer/ai-queue`：整理失败 AI 队列（Python `app/api/endpoints/transfer.py` 的
//! `list_transfer_ai_queue`、`claim_transfer_ai_queue`、`resolve_transfer_ai_queue`，工单 #48）。
//!
//! 用例经 `mp-transfer-followup` 的 [`TransferAiQueueService`]：已通过 [`AppState::set_transfer_ai_queue`]
//! 注入时用注入的服务，否则按认证服务的连接池、运行配置与 [`AppState::history`] 的时钟和失败计数缓存
//! 现场装配（执行端口为 [`PgExecutionPort`]）。队列错误中“不存在”映射为 404，其余冲突为 409。
//!
//! 请求体按 pydantic 模型逐字段校验（`extra="forbid"`，错误顺序为字段声明顺序再到多余字段），
//! 响应数据按 `TransferAiQueueItemData` / `TransferAiQueueResolveData` 的字段顺序输出。

use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use mp_history::aiqueue::STATUS_PENDING;
use mp_transfer_followup::aiqueue::{
    ACTION_REPLAN, AiQueueReplan, AiQueueSettings, RESOLVE_ACTIONS, SettingsSource,
    TRANSFER_AI_QUEUE_STATUSES,
};
use mp_transfer_followup::{AiQueueError, PgExecutionPort, TransferAiQueueService};
use serde_json::{Map, Value};

use crate::AppState;
use crate::query::{Param, expected_values};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue, int_message};
use crate::routes::transfer::MEDIA_SOURCES;

/// `TransferAiQueueItemData` 的字段顺序。
const ITEM_FIELDS: [&str; 17] = [
    "id",
    "history_id",
    "task_id",
    "settlement_revision",
    "status",
    "origin",
    "attempts",
    "max_attempts",
    "remaining_retry_budget",
    "claim_owner",
    "claim_expires_at",
    "claim_token",
    "last_action",
    "last_message",
    "created_at",
    "updated_at",
    "history",
];
/// `TransferAiQueueClaimRequest` 的字段。
const CLAIM_FIELDS: [&str; 2] = ["owner", "lease_seconds"];
/// `TransferAiQueueResolveRequest` 的字段。
const RESOLVE_FIELDS: [&str; 10] = [
    "claim_token",
    "idempotency_key",
    "action",
    "note",
    "settlement_revision",
    "media_source",
    "media_id",
    "media_type",
    "season",
    "episode",
];
/// 幂等键格式。
const IDEMPOTENCY_KEY_PATTERN: &str = "^[A-Za-z0-9._:-]+$";
/// 修正后的媒体类型。
const MEDIA_TYPES: [&str; 2] = ["movie", "tv"];
/// `TransferAiQueueClaimRequest.lease_seconds` 的默认值与范围。
const LEASE_DEFAULT: i64 = 900;
const LEASE_MIN: i64 = 60;
const LEASE_MAX: i64 = 3600;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const LIST: &[Param] = &[
        Param::bounded_str("status", 128),
        Param::int_range("since", Some(0), None),
        Param::int_range("limit", Some(1), Some(100)),
    ];
    vec![
        route(
            Method::GET,
            "/transfer/ai-queue",
            Guard::ManageUser,
            LIST,
            get(list_queue),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: None,
        }),
        route(
            Method::POST,
            "/transfer/ai-queue/{history_id}/claim",
            Guard::ManageUser,
            &[],
            post(claim_item),
        ),
        route(
            Method::POST,
            "/transfer/ai-queue/{history_id}/resolve",
            Guard::ManageUser,
            &[],
            post(resolve_item),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 服务与错误
// ---------------------------------------------------------------------------

/// AI 队列服务：已注入的实例，或按认证服务的连接池、配置与整理历史运行环境现场装配（执行端口为
/// [`PgExecutionPort`]）；整理结算后续处理的失败自动入队与本组接口共用。
///
/// # Errors
///
/// 认证服务尚未注入。
pub fn ai_queue_service(state: &AppState) -> Result<Arc<TransferAiQueueService>, ApiError> {
    if let Some(service) = state.transfer_ai_queue() {
        return Ok(service);
    }
    let auth = state.auth()?;
    let pool = auth.pool().clone();
    let runtime = state.history();
    let handle = Arc::clone(auth.settings_handle());
    let settings: SettingsSource = Arc::new(move || {
        AiQueueSettings::from_settings(&handle.read().unwrap_or_else(PoisonError::into_inner))
    });
    let port = Arc::new(PgExecutionPort::new(pool.clone(), runtime.clock.clone()));
    Ok(Arc::new(
        TransferAiQueueService::new(pool, port, runtime.clock, settings)
            .with_retry_cache(runtime.retry_cache),
    ))
}

impl From<AiQueueError> for ApiError {
    fn from(error: AiQueueError) -> Self {
        match error {
            AiQueueError::NotFound(message) => Self::not_found(message),
            AiQueueError::Conflict(message) => Self::new(StatusCode::CONFLICT, message),
            AiQueueError::Storage(message) => Self::internal(&message),
        }
    }
}

// ---------------------------------------------------------------------------
// 请求校验
// ---------------------------------------------------------------------------

/// 路径中的 `history_id`（pydantic 宽松整数）。
fn path_id(raw: &str) -> Result<i64, ValidationIssue> {
    match mp_auth::lax::optional_int(Some(&Value::String(raw.to_owned()))) {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err(ValidationIssue::new(
            &["path", "history_id"],
            int_message("int_parsing"),
            "int_parsing",
        )),
        Err(e) => Err(ValidationIssue::new(
            &["path", "history_id"],
            int_message(e.0),
            e.0,
        )),
    }
}

/// 解析请求体：`Ok(None)` 为空体或 `null`（`FastAPI` 视为未提供），整体错误按 `FastAPI` 规则返回。
fn json_body(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Option<Map<String, Value>>, ValidationIssue> {
    if body.is_empty() || serde_json::from_slice::<Value>(body).is_ok_and(|v| v.is_null()) {
        return Ok(None);
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let fields = Fields::parse_json_body(body, content_type);
    if let Some(issue) = fields.issues.into_iter().next() {
        return Err(issue);
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(object)) => Ok(Some(object)),
        _ => Err(ValidationIssue::new(
            &["body"],
            "Input should be a valid dictionary or object to extract fields from",
            "model_attributes_type",
        )),
    }
}

/// 逐字段校验 JSON 对象（pydantic 宽松模式），累积问题。
struct Body<'a> {
    object: &'a Map<String, Value>,
    issues: Vec<ValidationIssue>,
}

/// 字符串约束。
#[derive(Clone, Copy, Default)]
struct StrRule {
    required: bool,
    min: usize,
    max: Option<usize>,
    pattern: Option<&'static str>,
}

impl<'a> Body<'a> {
    fn new(object: &'a Map<String, Value>, issues: Vec<ValidationIssue>) -> Self {
        Self { object, issues }
    }

    fn issue(&mut self, field: &str, message: impl Into<String>, kind: &'static str) {
        self.issues
            .push(ValidationIssue::new(&["body", field], message, kind));
    }

    /// 字段原值：缺失为 `None`；可选字段的 `null` 也按未提供处理。
    fn value(&mut self, field: &str, required: bool) -> Option<&'a Value> {
        match self.object.get(field) {
            None => {
                if required {
                    self.issue(field, "Field required", "missing");
                }
                None
            }
            Some(Value::Null) if !required => None,
            Some(value) => Some(value),
        }
    }

    fn string(&mut self, field: &str, rule: StrRule) -> Option<String> {
        let Value::String(value) = self.value(field, rule.required)? else {
            self.issue(field, "Input should be a valid string", "string_type");
            return None;
        };
        let value = value.clone();
        let length = value.chars().count();
        if length < rule.min {
            let plural = if rule.min == 1 { "" } else { "s" };
            self.issue(
                field,
                format!("String should have at least {} character{plural}", rule.min),
                "string_too_short",
            );
            return None;
        }
        if let Some(max) = rule.max.filter(|max| length > *max) {
            let plural = if max == 1 { "" } else { "s" };
            self.issue(
                field,
                format!("String should have at most {max} character{plural}"),
                "string_too_long",
            );
            return None;
        }
        if let Some(pattern) = rule.pattern
            && !regex::Regex::new(pattern).is_ok_and(|re| re.is_match(&value))
        {
            self.issue(
                field,
                format!("String should match pattern '{pattern}'"),
                "string_pattern_mismatch",
            );
            return None;
        }
        Some(value)
    }

    /// 整数：缺失（或 `nullable` 时的 `null`）与校验失败都为 `None`，失败另记问题；`nullable` 为假时
    /// `null` 报 `int_type`。
    fn int(
        &mut self,
        field: &str,
        nullable: bool,
        ge: Option<i64>,
        le: Option<i64>,
    ) -> Option<i64> {
        let value = match self.object.get(field) {
            None => return None,
            Some(Value::Null) if nullable => return None,
            Some(value) => value,
        };
        let parsed = match mp_auth::lax::optional_int(Some(value)) {
            Ok(Some(n)) => n,
            Ok(None) => {
                self.issue(field, int_message("int_type"), "int_type");
                return None;
            }
            Err(e) => {
                self.issue(field, int_message(e.0), e.0);
                return None;
            }
        };
        if let Some(ge) = ge.filter(|ge| parsed < *ge) {
            self.issue(
                field,
                format!("Input should be greater than or equal to {ge}"),
                "greater_than_equal",
            );
            return None;
        }
        if let Some(le) = le.filter(|le| parsed > *le) {
            self.issue(
                field,
                format!("Input should be less than or equal to {le}"),
                "less_than_equal",
            );
            return None;
        }
        Some(parsed)
    }

    fn literal(&mut self, field: &str, required: bool, allowed: &[&str]) -> Option<String> {
        match self.value(field, required)? {
            Value::String(s) if allowed.contains(&s.as_str()) => Some(s.clone()),
            _ => {
                self.issue(
                    field,
                    format!("Input should be {}", expected_values(allowed)),
                    "literal_error",
                );
                None
            }
        }
    }

    /// `Optional[MediaSource]`：内置来源、别名或合法插件来源标识，输出规范值。
    fn media_source(&mut self, field: &str) -> Option<String> {
        let value = self.value(field, false)?;
        let normalized = value
            .as_str()
            .and_then(mp_recognize::identity::normalize_source);
        if normalized.is_none() {
            self.issue(
                field,
                format!("Input should be {}", expected_values(MEDIA_SOURCES)),
                "enum",
            );
        }
        normalized
    }

    fn extra(&mut self, allowed: &[&str]) {
        let extras: Vec<String> = self
            .object
            .keys()
            .filter(|key| !allowed.contains(&key.as_str()))
            .cloned()
            .collect();
        for key in extras {
            self.issue(&key, "Extra inputs are not permitted", "extra_forbidden");
        }
    }

    fn finish(self) -> Result<(), ApiError> {
        if self.issues.is_empty() {
            Ok(())
        } else {
            Err(ApiError::validation(self.issues))
        }
    }
}

/// 认领请求（`TransferAiQueueClaimRequest`）。
struct ClaimRequest {
    owner: Option<String>,
    lease_seconds: i64,
}

fn claim_request(
    object: Option<&Map<String, Value>>,
    issues: Vec<ValidationIssue>,
) -> Result<ClaimRequest, ApiError> {
    let Some(object) = object else {
        if !issues.is_empty() {
            return Err(ApiError::validation(issues));
        }
        return Ok(ClaimRequest {
            owner: None,
            lease_seconds: LEASE_DEFAULT,
        });
    };
    let mut body = Body::new(object, issues);
    let owner = body.string(
        "owner",
        StrRule {
            max: Some(64),
            ..StrRule::default()
        },
    );
    let lease = body.int("lease_seconds", false, Some(LEASE_MIN), Some(LEASE_MAX));
    body.extra(&CLAIM_FIELDS);
    body.finish()?;
    Ok(ClaimRequest {
        owner,
        lease_seconds: lease.unwrap_or(LEASE_DEFAULT),
    })
}

/// 回写请求（`TransferAiQueueResolveRequest`）。
struct ResolveRequest {
    claim_token: String,
    idempotency_key: String,
    action: String,
    note: Option<String>,
    replan: Option<AiQueueReplan>,
}

fn resolve_request(
    object: &Map<String, Value>,
    issues: Vec<ValidationIssue>,
) -> Result<ResolveRequest, ApiError> {
    let earlier = issues.len();
    let mut body = Body::new(object, issues);
    let claim_token = body.string(
        "claim_token",
        StrRule {
            required: true,
            min: 1,
            max: Some(64),
            pattern: None,
        },
    );
    let idempotency_key = body.string(
        "idempotency_key",
        StrRule {
            required: true,
            min: 8,
            max: Some(128),
            pattern: Some(IDEMPOTENCY_KEY_PATTERN),
        },
    );
    let action = body.literal("action", true, &RESOLVE_ACTIONS);
    let note = body.string(
        "note",
        StrRule {
            max: Some(1000),
            ..StrRule::default()
        },
    );
    let settlement_revision = body.int("settlement_revision", true, Some(1), None);
    let media_source = body.media_source("media_source");
    let media_id = body.string(
        "media_id",
        StrRule {
            min: 1,
            max: Some(128),
            ..StrRule::default()
        },
    );
    let media_type = body.literal("media_type", false, &MEDIA_TYPES);
    let season = body.int("season", true, Some(0), None);
    let episode = body.int("episode", true, Some(1), None);
    body.extra(&RESOLVE_FIELDS);
    // `@model_validator(mode="after")`：replan 必须携带完整的媒体身份与结算版本；字段都合法时才检查，路径参数的问题不影响。
    let complete = settlement_revision.is_some()
        && media_source.is_some()
        && media_id.as_deref().is_some_and(|id| !id.is_empty())
        && media_type.is_some();
    if body.issues.len() == earlier && action.as_deref() == Some(ACTION_REPLAN) && !complete {
        body.issues.push(ValidationIssue::new(
            &["body"],
            "Value error, replan 需要 settlement_revision、media_source、media_id 与 media_type",
            "value_error",
        ));
    }
    body.finish()?;
    let (Some(claim_token), Some(idempotency_key), Some(action)) =
        (claim_token, idempotency_key, action)
    else {
        return Err(ApiError::internal(&"回写请求校验结果不完整"));
    };
    let replan = if action == ACTION_REPLAN {
        Some(AiQueueReplan {
            settlement_revision: settlement_revision.unwrap_or_default(),
            media_source: media_source.unwrap_or_default(),
            media_id: media_id.unwrap_or_default(),
            media_type: media_type.unwrap_or_default(),
            season,
            episode,
        })
    } else {
        None
    };
    Ok(ResolveRequest {
        claim_token,
        idempotency_key,
        action,
        note,
        replan,
    })
}

// ---------------------------------------------------------------------------
// 响应模型
// ---------------------------------------------------------------------------

/// `TransferAiQueueItemData`：按模型字段顺序输出，缺失的可选字段为 `null`。
fn item_data(mut item: Map<String, Value>) -> Value {
    let mut out = Map::new();
    for field in ITEM_FIELDS {
        out.insert(field.to_owned(), item.remove(field).unwrap_or(Value::Null));
    }
    Value::Object(out)
}

/// `TransferAiQueueResolveData`：`item` 原样透传，`replayed` 默认 `false`。
fn resolve_data(mut data: Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert(
        "item".into(),
        data.remove("item")
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    out.insert(
        "action".into(),
        data.remove("action").unwrap_or(Value::Null),
    );
    out.insert(
        "accepted".into(),
        data.remove("accepted").unwrap_or(Value::Bool(false)),
    );
    out.insert(
        "message".into(),
        data.remove("message").unwrap_or(Value::Null),
    );
    out.insert(
        "replayed".into(),
        data.remove("replayed").unwrap_or(Value::Bool(false)),
    );
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// 处理函数
// ---------------------------------------------------------------------------

/// `GET /transfer/ai-queue`：状态逗号分隔，默认 `pending`，含 `all` 时不过滤；未知状态返回失败。
async fn list_queue(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let raw = ctx
        .query
        .str("status")
        .filter(|s| !s.is_empty())
        .unwrap_or(STATUS_PENDING);
    let requested: Vec<String> = raw
        .split(',')
        .map(|part| mp_history::py::strip(part).to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    let statuses = if requested.iter().any(|s| s == "all") {
        Vec::new()
    } else {
        let unknown: BTreeSet<&str> = requested
            .iter()
            .map(String::as_str)
            .filter(|s| !TRANSFER_AI_QUEUE_STATUSES.contains(s))
            .collect();
        if !unknown.is_empty() {
            let names: Vec<&str> = unknown.into_iter().collect();
            return Ok(response::reply(
                false,
                &format!("未知状态：{}", names.join(", ")),
                Value::Null,
            ));
        }
        requested
    };
    let items = ai_queue_service(&state)?
        .list_items(
            &statuses,
            ctx.query.int("since"),
            ctx.query.int("limit").unwrap_or(20),
        )
        .await?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Plain {
            page: None,
            count: None,
        },
        items.into_iter().map(item_data).collect(),
        None,
    ))
}

/// `POST /transfer/ai-queue/{history_id}/claim`：以租约认领，可不带请求体。
async fn claim_item(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let id = path_id(&raw_id);
    let mut issues: Vec<ValidationIssue> = id.as_ref().err().cloned().into_iter().collect();
    let object = match json_body(&headers, &body) {
        Ok(object) => object,
        Err(issue) => {
            issues.push(issue);
            return Err(ApiError::validation(issues));
        }
    };
    let request = claim_request(object.as_ref(), issues)?;
    let Ok(id) = id else {
        return Err(ApiError::internal(&"路径参数校验结果不完整"));
    };
    let data = ai_queue_service(&state)?
        .claim(id, request.owner.as_deref(), request.lease_seconds)
        .await?;
    Ok(response::ok(item_data(data)))
}

/// `POST /transfer/ai-queue/{history_id}/resolve`：回写处理结果；`success` 为动作是否生效。
async fn resolve_item(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let id = path_id(&raw_id);
    let mut issues: Vec<ValidationIssue> = id.as_ref().err().cloned().into_iter().collect();
    let object = match json_body(&headers, &body) {
        Ok(Some(object)) => object,
        Ok(None) => {
            issues.push(ValidationIssue::new(&["body"], "Field required", "missing"));
            return Err(ApiError::validation(issues));
        }
        Err(issue) => {
            issues.push(issue);
            return Err(ApiError::validation(issues));
        }
    };
    let request = resolve_request(&object, issues)?;
    let Ok(id) = id else {
        return Err(ApiError::internal(&"路径参数校验结果不完整"));
    };
    let data = ai_queue_service(&state)?
        .resolve(
            id,
            &request.claim_token,
            &request.idempotency_key,
            &request.action,
            request.note.as_deref(),
            request.replan.as_ref(),
        )
        .await?;
    let accepted = data
        .get("accepted")
        .is_some_and(|v| v.as_bool() == Some(true));
    let message = data
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok(response::reply(accepted, &message, resolve_data(data)))
}
