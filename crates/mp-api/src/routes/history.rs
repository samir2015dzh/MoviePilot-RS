//! `/history`：下载与整理历史（Python `app/api/endpoints/history.py`，工单 #45）。
//!
//! 查询、删除、清空、清理确认、放弃损坏任务与外部登记经 `mp-history`，识别修正后的重新规划经
//! `mp-transfer`（#46）；数据库会话为 UTC，时间列按 Python 的字符串格式读写，时钟与失败计数缓存取
//! [`AppState::history`]。
//!
//! 与 Python 版的差异（随后续工单补齐）：
//! - 删除源文件后经 [`AppState::event_bus`] 投递 `DownloadFileDeleted`（未注入事件总线时不投递；#59 由下载器运行时
//!   删除对应下载任务）；
//! - 只接入本地存储（其他存储的文件查询为空、删除不执行，外部登记按“无法确认存储文件状态”拒绝）。

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post};
use mp_auth::permissions::has_web_permission;
use mp_auth::service::AuthService;
use mp_history::media_delete::MediaFileDeleter;
use mp_history::query::{self, TransferListQuery};
use mp_history::recovery::ReplanRequest;
use mp_history::{
    HistoryError, RegistrationActor, RegistrationDeclaration, RegistrationError, RetryPolicy,
    TransferHistoryMutation, TransferRecovery, TransferRegistration,
};
use mp_naming::CategoryResolver;
use mp_storage::instances::StorageRecord;
use mp_transfer::error::TransferError;
use mp_transfer::replan::TransferReplan;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::config_schema;
use crate::extract::{NarrowedIdentity, TokenAuth};
use crate::query::{Param, expected_values};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue, int_message};
use crate::routes::system::system_config;
use crate::routes::transfer::{MEDIA_SOURCES, directory_helper};
use crate::{AppState, HistoryRuntime};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const DOWNLOAD: &[Param] = &[
        Param::int_range("page", Some(1), None),
        Param::int_range("count", Some(1), None),
    ];
    const TRANSFER: &[Param] = &[
        Param::str("title"),
        Param::int_range("page", Some(1), None),
        Param::int_range("count", Some(1), None),
        Param::bool("status"),
        Param::literal("origin", &["external"]),
    ];
    const DELETE: &[Param] = &[Param::bool("deletesrc"), Param::bool("deletedest")];
    vec![
        route(
            Method::GET,
            "/history/download",
            Guard::Token,
            DOWNLOAD,
            get(download_history),
        )
        .collection(CollectionMode::Plain {
            page: Some(1),
            count: Some(30),
        }),
        route(
            Method::DELETE,
            "/history/download",
            Guard::ManageUser,
            &[],
            delete(delete_download_history),
        ),
        route(
            Method::GET,
            "/history/transfer",
            Guard::Token,
            TRANSFER,
            get(transfer_history),
        ),
        route(
            Method::POST,
            "/history/transfer",
            Guard::Superuser,
            &[],
            post(register_transfer_history),
        ),
        route(
            Method::DELETE,
            "/history/transfer/all",
            Guard::Superuser,
            &[],
            delete(clear_transfer_history),
        ),
        route(
            Method::DELETE,
            "/history/transfer",
            Guard::ManageUser,
            DELETE,
            delete(delete_transfer_history),
        ),
        route(
            Method::POST,
            "/history/transfer/{history_id}/cleanup-resolved",
            Guard::ManageUser,
            &[],
            post(resolve_transfer_cleanup),
        ),
        route(
            Method::POST,
            "/history/transfer/{history_id}/discard-corrupt",
            Guard::ManageUser,
            &[],
            post(discard_corrupt_transfer_history),
        ),
        route(
            Method::POST,
            "/history/transfer/{history_id}/replan",
            Guard::ManageUser,
            &[],
            post(replan_transfer_history),
        ),
        route(
            Method::GET,
            "/history/empty/transfer",
            Guard::Superuser,
            &[],
            get(clear_transfer_history),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 运行环境
// ---------------------------------------------------------------------------

struct Env {
    service: Arc<AuthService>,
    pool: PgPool,
    history: HistoryRuntime,
    max_failed_retries: i64,
}

impl Env {
    fn load(state: &AppState) -> Result<Self, ApiError> {
        let service = state.auth()?;
        let pool = service.pool().clone();
        let max_failed_retries = service.settings().transfer_max_failed_retries;
        Ok(Self {
            service,
            pool,
            history: state.history(),
            max_failed_retries,
        })
    }

    fn policy(&self) -> RetryPolicy<'static> {
        RetryPolicy::new(self.history.retry_cache, self.max_failed_retries)
    }

    fn recovery(&self) -> TransferRecovery {
        TransferRecovery::new(self.pool.clone(), self.history.clock.clone())
    }
}

impl From<HistoryError> for ApiError {
    fn from(error: HistoryError) -> Self {
        Self::internal(&error)
    }
}

pub(crate) async fn storage_records(service: &AuthService) -> Result<Vec<StorageRecord>, ApiError> {
    Ok(system_config(service, "Storages")
        .await?
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default())
}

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

pub(crate) fn content_type(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
}

// ---------------------------------------------------------------------------
// 请求体校验（pydantic 模型）
// ---------------------------------------------------------------------------

/// 逐字段校验 JSON 对象，累积问题。
pub(crate) struct Body<'a> {
    object: &'a Map<String, Value>,
    /// 已发现的问题。
    pub(crate) issues: Vec<ValidationIssue>,
}

impl<'a> Body<'a> {
    pub(crate) fn new(object: &'a Map<String, Value>) -> Self {
        Self {
            object,
            issues: Vec::new(),
        }
    }

    pub(crate) fn issue(&mut self, field: &str, message: impl Into<String>, kind: &'static str) {
        self.issues
            .push(ValidationIssue::new(&["body", field], message, kind));
    }

    pub(crate) fn missing(&mut self, field: &str) {
        self.issue(field, "Field required", "missing");
    }

    /// 字段值：缺失为 `None`，`null` 为 `Some(Null)`。
    pub(crate) fn get(&self, field: &str) -> Option<&'a Value> {
        self.object.get(field)
    }

    pub(crate) fn int(&mut self, field: &str, required: bool, ge: Option<i64>) -> Option<i64> {
        let value = match self.get(field) {
            None => {
                if required {
                    self.missing(field);
                }
                return None;
            }
            Some(Value::Null) if !required => return None,
            Some(value) => value,
        };
        match mp_auth::lax::optional_int(Some(value)) {
            Ok(Some(n)) => {
                if let Some(ge) = ge.filter(|ge| n < *ge) {
                    self.issue(
                        field,
                        format!("Input should be greater than or equal to {ge}"),
                        "greater_than_equal",
                    );
                    return None;
                }
                Some(n)
            }
            Ok(None) => {
                self.issue(field, int_message("int_type"), "int_type");
                None
            }
            Err(e) => {
                self.issue(field, int_message(e.0), e.0);
                None
            }
        }
    }

    pub(crate) fn optional_str(&mut self, field: &str) -> Option<String> {
        match self.get(field) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                self.issue(field, "Input should be a valid string", "string_type");
                None
            }
        }
    }

    pub(crate) fn optional_bool(&mut self, field: &str, nullable: bool) -> Option<bool> {
        match self.get(field) {
            None => None,
            Some(Value::Null) if nullable => None,
            Some(value) => match mp_auth::lax::lax_bool(value) {
                Ok(b) => Some(b),
                Err(e) if e.0 == "bool_parsing" => {
                    self.issue(
                        field,
                        "Input should be a valid boolean, unable to interpret input",
                        "bool_parsing",
                    );
                    None
                }
                Err(_) => {
                    self.issue(field, "Input should be a valid boolean", "bool_type");
                    None
                }
            },
        }
    }

    pub(crate) fn media_source(&mut self, field: &str, required: bool) -> Option<String> {
        match self.get(field) {
            None => {
                if required {
                    self.missing(field);
                }
                None
            }
            Some(Value::Null) if !required => None,
            Some(value) => {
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
        }
    }

    pub(crate) fn literal(&mut self, field: &str, allowed: &[&str]) -> Option<String> {
        match self.get(field) {
            None => {
                self.missing(field);
                None
            }
            Some(Value::String(s)) if allowed.contains(&s.as_str()) => Some(s.clone()),
            Some(_) => {
                self.issue(
                    field,
                    format!("Input should be {}", expected_values(allowed)),
                    "literal_error",
                );
                None
            }
        }
    }

    pub(crate) fn extra(&mut self, allowed: &[&str]) {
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

    pub(crate) fn finish(self) -> Result<(), ApiError> {
        if self.issues.is_empty() {
            Ok(())
        } else {
            Err(ApiError::validation(self.issues))
        }
    }
}

pub(crate) fn value_error(message: &str) -> ApiError {
    ApiError::validation(vec![ValidationIssue::new(
        &["body"],
        format!("Value error, {message}"),
        "value_error",
    )])
}

/// 解析 JSON 对象请求体；空体、非法 JSON 与非对象按 `FastAPI` 规则报 422。
pub(crate) fn json_object(
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Map<String, Value>, ApiError> {
    let fields = Fields::parse_json_body(body, content_type(headers));
    if !fields.body_ok() {
        fields.finish()?;
        return Err(ApiError::internal(&"请求体无效"));
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(ApiError::internal(&"请求体无效")),
    }
}

/// `OptionalMediaIdentityMixin`：显式提供的来源与编号必须成对、非空且不为 0。
pub(crate) fn optional_identity(body: &Body<'_>, source: Option<&str>) -> Result<(), ApiError> {
    let source_provided = body.get("media_source").is_some();
    let id_provided = body.get("media_id").is_some();
    if source_provided != id_provided {
        return Err(value_error("media_source 和 media_id 必须同时提供"));
    }
    let id = body
        .get("media_id")
        .and_then(Value::as_str)
        .map(|s| mp_history::py::strip(s).to_owned());
    if source.is_some_and(|s| !s.is_empty()) != id.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err(value_error("media_source 和 media_id 必须同时提供"));
    }
    if id.as_deref() == Some("0") {
        return Err(value_error("media_id 不能为 0"));
    }
    Ok(())
}

const DOWNLOAD_STR_FIELDS: [&str; 22] = [
    "path",
    "type",
    "title",
    "year",
    "media_id",
    "seasons",
    "episodes",
    "image",
    "poster",
    "download_hash",
    "torrent_name",
    "torrent_description",
    "torrent_site",
    "userid",
    "username",
    "channel",
    "date",
    "media_category_id",
    "media_category",
    "classification_rule_id",
    "classification_source",
    "episode_group",
];

/// `schemas.DownloadHistory`：只取 `id`，其余字段按模型校验类型。
fn download_history_id(object: &Map<String, Value>) -> Result<i64, ApiError> {
    let mut body = Body::new(object);
    let id = body.int("id", true, None);
    let mut source = None;
    for field in [
        "path",
        "type",
        "title",
        "year",
        "media_source",
        "media_id",
        "seasons",
        "episodes",
        "image",
        "poster",
        "download_hash",
        "torrent_name",
        "torrent_description",
        "torrent_site",
        "userid",
        "username",
        "channel",
        "date",
        "note",
        "media_category_id",
        "media_category",
        "classification_rule_id",
        "classification_policy_revision",
        "classification_source",
        "episode_group",
    ] {
        match field {
            "media_source" => source = body.media_source(field, false),
            "note" => {}
            "classification_policy_revision" => {
                body.int(field, false, None);
            }
            _ if DOWNLOAD_STR_FIELDS.contains(&field) => {
                body.optional_str(field);
            }
            _ => {}
        }
    }
    let issues_empty = body.issues.is_empty();
    if issues_empty {
        optional_identity(&body, source.as_deref())?;
    }
    body.finish()?;
    Ok(id.unwrap_or_default())
}

/// `schemas.TransferHistory`：只取 `id`，其余字段按模型校验类型。
fn transfer_history_id(object: &Map<String, Value>) -> Result<i64, ApiError> {
    let mut body = Body::new(object);
    let id = body.int("id", true, None);
    let mut source = None;
    for field in [
        "origin",
        "registration",
        "transfer_task_id",
        "transfer_settlement_revision",
        "src_storage",
        "dest_storage",
        "src_fileitem",
        "dest_fileitem",
        "src",
        "dest",
        "mode",
        "type",
        "media_category_id",
        "category",
        "classification_rule_id",
        "classification_policy_revision",
        "classification_source",
        "title",
        "year",
        "media_source",
        "media_id",
        "seasons",
        "episodes",
        "image",
        "download_hash",
        "episode_group",
        "status",
        "errmsg",
        "failure_stage",
        "recovery_action",
        "retry_count",
        "retry_exhausted",
        "auto_paused",
        "cleanup_status",
        "cleanup_error",
        "date",
        "files",
    ] {
        match field {
            "origin" => match body.get(field) {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) if s == "external" => {}
                Some(_) => body.issue(field, "Input should be 'external'", "literal_error"),
            },
            "registration" => match body.get(field) {
                None | Some(Value::Null) => {}
                Some(value) => {
                    let location = [json!("body"), json!(field)];
                    let checked =
                        config_schema::submodel("TransferRegistrationAudit", value, &location);
                    body.issues.extend(checked.err().unwrap_or_default());
                }
            },
            "media_source" => source = body.media_source(field, false),
            "transfer_settlement_revision" | "classification_policy_revision" | "retry_count" => {
                body.int(field, false, None);
            }
            "status" | "retry_exhausted" | "auto_paused" => {
                body.optional_bool(field, false);
            }
            "src_fileitem" | "dest_fileitem" | "files" | "errmsg" => {}
            _ => {
                body.optional_str(field);
            }
        }
    }
    if body.issues.is_empty() {
        optional_identity(&body, source.as_deref())?;
    }
    body.finish()?;
    Ok(id.unwrap_or_default())
}

const REGISTER_FIELDS: [&str; 13] = [
    "src_storage",
    "dest_storage",
    "src",
    "dest",
    "mode",
    "type",
    "title",
    "year",
    "media_source",
    "media_id",
    "seasons",
    "episodes",
    "download_hash",
];

const SEASONS_PATTERN: &str = r"^S\d{2,4}(?:-S\d{2,4})?$";
const EPISODES_PATTERN: &str = r"^E(?:0[1-9]|[1-9]\d{1,3})(?:-E(?:0[1-9]|[1-9]\d{1,3}))?$";
const YEAR_PATTERN: &str = r"^\d{4}$";

fn matches_pattern(pattern: &str, text: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|re| re.is_match(text))
}

/// 登记请求的字符串字段：控制字符、去首尾空白、长度与格式。
fn register_str(
    body: &mut Body<'_>,
    field: &str,
    required: bool,
    min: usize,
    max: Option<usize>,
    pattern: Option<&str>,
) -> Option<String> {
    let value = match body.get(field) {
        None => {
            if required {
                body.missing(field);
            }
            return None;
        }
        Some(Value::Null) if !required => return None,
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            body.issue(field, "Input should be a valid string", "string_type");
            return None;
        }
    };
    if value.chars().any(char::is_control) {
        body.issue(
            field,
            "Value error, 登记字段不能包含控制字符",
            "value_error",
        );
        return None;
    }
    let value = mp_history::py::strip(&value).to_owned();
    let length = value.chars().count();
    if length < min {
        body.issue(
            field,
            format!(
                "String should have at least {min} character{}",
                if min == 1 { "" } else { "s" }
            ),
            "string_too_short",
        );
        return None;
    }
    if let Some(max) = max.filter(|max| length > *max) {
        body.issue(
            field,
            format!("String should have at most {max} characters"),
            "string_too_long",
        );
        return None;
    }
    if let Some(pattern) = pattern.filter(|p| !matches_pattern(p, &value)) {
        body.issue(
            field,
            format!("String should match pattern '{pattern}'"),
            "string_pattern_mismatch",
        );
        return None;
    }
    Some(value)
}

/// `TransferHistoryRegisterRequest`：字段约束、媒体身份与地址规范化。
fn register_request(object: &Map<String, Value>) -> Result<RegistrationDeclaration, ApiError> {
    let mut body = Body::new(object);
    let src_storage = register_str(&mut body, "src_storage", true, 1, Some(64), None);
    let dest_storage = register_str(&mut body, "dest_storage", true, 1, Some(64), None);
    let src = register_str(&mut body, "src", true, 1, Some(4096), None);
    let dest = register_str(&mut body, "dest", true, 1, Some(4096), None);
    let mode = control_then(&mut body, "mode", |b| {
        b.literal("mode", &["copy", "link", "move"])
    });
    let media_type = control_then(&mut body, "type", |b| {
        b.literal("type", &["电影", "电视剧"])
    });
    let title = register_str(&mut body, "title", true, 1, Some(512), None);
    let year = register_str(&mut body, "year", false, 0, None, Some(YEAR_PATTERN));
    let media_source = control_then(&mut body, "media_source", |b| {
        b.media_source("media_source", true)
    });
    let media_id = register_str(&mut body, "media_id", true, 1, Some(128), None);
    let seasons = register_str(
        &mut body,
        "seasons",
        false,
        0,
        Some(32),
        Some(SEASONS_PATTERN),
    );
    let episodes = register_str(
        &mut body,
        "episodes",
        false,
        0,
        Some(32),
        Some(EPISODES_PATTERN),
    );
    let download_hash = register_str(&mut body, "download_hash", false, 0, Some(128), None);
    body.extra(&REGISTER_FIELDS);
    body.finish()?;
    let (
        Some(src_storage),
        Some(dest_storage),
        Some(src),
        Some(dest),
        Some(mode),
        Some(media_type),
        Some(title),
        Some(media_source),
        Some(media_id),
    ) = (
        src_storage,
        dest_storage,
        src,
        dest,
        mode,
        media_type,
        title,
        media_source,
        media_id,
    )
    else {
        return Err(ApiError::internal(&"登记请求校验失败"));
    };
    if media_id == "0" {
        return Err(value_error("media_id 必须是非零的来源原生 ID"));
    }
    let src = absolute_address(&src)?;
    let dest = absolute_address(&dest)?;
    if src_storage == dest_storage && src == dest {
        return Err(value_error("源文件与目标文件不能是同一地址"));
    }
    if media_type == "电影"
        && (seasons.as_deref().is_some_and(|s| !s.is_empty())
            || episodes.as_deref().is_some_and(|s| !s.is_empty()))
    {
        return Err(value_error("电影登记不能包含季集信息"));
    }
    Ok(RegistrationDeclaration {
        src,
        src_storage,
        dest,
        dest_storage,
        mode,
        media_type,
        title,
        year,
        media_source,
        media_id,
        seasons,
        episodes,
        download_hash,
    })
}

/// 只规范地址拼写，拒绝相对路径与父目录跳转（`Path(value).as_posix()`）。
fn absolute_address(raw: &str) -> Result<String, ApiError> {
    let path = mp_storage::pathutil::py_path(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(value_error("登记路径必须为不含父目录跳转的绝对路径"));
    }
    Ok(path.to_string_lossy().into_owned())
}

/// 非字符串类型字段也先经过控制字符检查（字段级 `before` 校验器）。
fn control_then<T>(
    body: &mut Body<'_>,
    field: &str,
    check: impl FnOnce(&mut Body<'_>) -> Option<T>,
) -> Option<T> {
    if body
        .get(field)
        .and_then(Value::as_str)
        .is_some_and(|s| s.chars().any(char::is_control))
    {
        body.issue(
            field,
            "Value error, 登记字段不能包含控制字符",
            "value_error",
        );
        return None;
    }
    check(body)
}

const REPLAN_FIELDS: [&str; 7] = [
    "task_id",
    "settlement_revision",
    "media_source",
    "media_id",
    "media_type",
    "season",
    "episode",
];

/// `TransferHistoryReplanRequest`。
fn replan_request(
    object: &Map<String, Value>,
    path_issue: Option<ValidationIssue>,
) -> Result<ReplanRequest, ApiError> {
    let mut body = Body::new(object);
    if let Some(issue) = path_issue {
        body.issues.push(issue);
    }
    let task_id = match body.get("task_id") {
        None => {
            body.missing("task_id");
            None
        }
        Some(Value::String(s)) if s.is_empty() => {
            body.issue(
                "task_id",
                "String should have at least 1 character",
                "string_too_short",
            );
            None
        }
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            body.issue("task_id", "Input should be a valid string", "string_type");
            None
        }
    };
    let revision = body.int("settlement_revision", true, Some(1));
    let source = body.media_source("media_source", true);
    let media_id = match body.get("media_id") {
        None => {
            body.missing("media_id");
            None
        }
        Some(Value::String(s)) if s.is_empty() => {
            body.issue(
                "media_id",
                "String should have at least 1 character",
                "string_too_short",
            );
            None
        }
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            body.issue("media_id", "Input should be a valid string", "string_type");
            None
        }
    };
    let media_type = body.literal("media_type", &["movie", "tv"]);
    let season = body.int("season", false, Some(0));
    let episode = body.int("episode", false, Some(1));
    body.extra(&REPLAN_FIELDS);
    body.finish()?;
    let (Some(task_id), Some(revision), Some(source), Some(media_id), Some(media_type)) =
        (task_id, revision, source, media_id, media_type)
    else {
        return Err(ApiError::internal(&"重新规划请求校验失败"));
    };
    let media_id = mp_history::py::strip(&media_id).to_owned();
    if media_id.is_empty() || media_id == "0" {
        return Err(value_error("media_id 必须是非零的来源原生 ID"));
    }
    Ok(ReplanRequest {
        history_id: 0,
        task_id,
        settlement_revision: i32::try_from(revision).unwrap_or(i32::MAX),
        media_source: source,
        media_id,
        media_type,
        season,
        episode,
        requested_by: "history_ai_replan".to_owned(),
    })
}

// ---------------------------------------------------------------------------
// 接口
// ---------------------------------------------------------------------------

/// 下载历史应限定的用户名；管理员和下载管理权限用户为 `None`（查看全部）。
async fn download_username(
    service: &AuthService,
    parts: &mut Parts,
    state: &AppState,
) -> Result<Option<String>, ApiError> {
    let TokenAuth(token) = TokenAuth::from_request_parts(parts, state).await?;
    if token.agent_authorization_id.is_some() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "渠道授权服务不可用",
        ));
    }
    if token.super_user == Some(true) {
        return Ok(None);
    }
    if let Some(sub) = token.sub {
        let user = mp_auth::store::session_user(service.pool(), sub)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        let Some(mut user) = user.filter(|u| u.is_active) else {
            return Err(ApiError::unauthorized("用户未激活"));
        };
        NarrowedIdentity::apply(parts, &mut user);
        let perms = user.permissions.as_ref();
        if user.is_superuser
            || has_web_permission(false, perms, "manage", Some("manage.downloading"))
        {
            return Ok(None);
        }
        if has_web_permission(false, perms, "search", Some("search.resource"))
            || has_web_permission(false, perms, "subscribe", None)
        {
            return Ok(Some(user.name));
        }
        return Err(ApiError::forbidden("用户权限不足"));
    }
    if let Some(username) = token.username {
        return Ok(Some(username));
    }
    Err(ApiError::forbidden("用户权限不足"))
}

/// `GET /history/download`：按下载时间倒序分页，`X-Total-Count` 为精确总数。
async fn download_history(
    State(state): State<AppState>,
    ctx: Ctx,
    mut parts: Parts,
) -> Result<Response, ApiError> {
    let env = Env::load(&state)?;
    let page = ctx.query.int("page").unwrap_or(1);
    let count = ctx.query.int("count").unwrap_or(30);
    let username = download_username(&env.service, &mut parts, &state).await?;
    let mut conn = env.pool.acquire().await?;
    let items = query::list_download(&mut conn, page, count, username.as_deref()).await?;
    let total = query::count_download(&mut conn, username.as_deref()).await?;
    let items = items
        .iter()
        .map(mp_history::DownloadHistorySnapshot::to_api)
        .collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Plain {
            page: Some(1),
            count: Some(30),
        },
        items,
        Some(u64::try_from(total).unwrap_or_default()),
    ))
}

/// `DELETE /history/download`：删除一条下载历史。
async fn delete_download_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let id = download_history_id(&object)?;
    let env = Env::load(&state)?;
    let result = mp_history::mutation::delete_download_history(&env.pool, id).await?;
    Ok(response::reply(
        result.success,
        &result.message,
        Value::Null,
    ))
}

/// `GET /history/transfer`：分页查询整理记录（标题支持 `*`/`?` 通配与分词检索）。
async fn transfer_history(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let env = Env::load(&state)?;
    let request = TransferListQuery {
        title: ctx.query.str("title").map(str::to_owned),
        page: ctx.query.int("page").unwrap_or(1),
        count: ctx.query.int("count").unwrap_or(30),
        status: ctx.query.bool("status"),
        origin: ctx.query.str("origin").map(str::to_owned),
    };
    let policy = env.policy();
    let mut conn = env.pool.acquire().await?;
    let (items, total) = query::list_transfer(&mut conn, &policy, &request).await?;
    let list = items
        .iter()
        .map(mp_history::TransferHistorySnapshot::to_api)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(response::ok(json!({ "list": list, "total": total })))
}

/// `POST /history/transfer`：登记已完成的外部整理（只写历史）。
async fn register_transfer_history(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let declaration = register_request(&object)?;
    let user = ctx.user()?;
    let env = Env::load(&state)?;
    let records = storage_records(&env.service).await?;
    let storage = state.storage(&env.service);
    let policy = env.policy();
    let command =
        TransferRegistration::new(&env.pool, &storage, &records, &env.history.clock, &policy);
    let actor = RegistrationActor {
        id: user.id,
        name: user.name.clone(),
    };
    match command.execute(&declaration, &actor).await {
        Ok(result) => {
            let history = result.history.to_api()?;
            Ok(response::ok(
                json!({ "history": history, "created": result.created }),
            ))
        }
        Err(RegistrationError::Conflict(message)) => {
            Err(ApiError::new(StatusCode::CONFLICT, message))
        }
        Err(RegistrationError::Validation(message)) => {
            Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message))
        }
        Err(RegistrationError::Db(message)) => Err(ApiError::internal(&message)),
    }
}

async fn mutation_parts(
    state: &AppState,
    env: &Env,
) -> Result<(Vec<StorageRecord>, mp_naming::DirectoryHelper), ApiError> {
    let records = storage_records(&env.service).await?;
    let classification = state.classification(&env.service).await?;
    let policy = mp_classify::execution::PolicySource::active_policy(&*classification.runtime)
        .map(|policy| policy.to_value());
    let helper = directory_helper(&env.service, CategoryResolver::new(policy)).await?;
    Ok((records, helper))
}

/// `DELETE /history/transfer/all` 与旧入口 `GET /history/empty/transfer`：清空旧整理记录。
async fn clear_transfer_history(State(state): State<AppState>) -> Result<Response, ApiError> {
    let env = Env::load(&state)?;
    let mut tx = env.pool.begin().await?;
    mp_history::transfer_history::truncate_non_durable(&mut tx).await?;
    tx.commit().await?;
    Ok(response::reply(
        true,
        "已清空旧整理记录，失败任务记录已保留",
        Value::Null,
    ))
}

/// `DELETE /history/transfer`：删除整理记录，可选删除源文件与目标文件。
async fn delete_transfer_history(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let id = transfer_history_id(&object)?;
    let env = Env::load(&state)?;
    let (records, helper) = mutation_parts(&state, &env).await?;
    let storage = state.storage(&env.service);
    let (media_exts, unfinished_exts) = {
        let settings = env.service.settings();
        (
            settings.rmt_mediaext.clone(),
            settings.download_tmpext.clone(),
        )
    };
    let files =
        MediaFileDeleter::new(&storage, &records, &helper, &media_exts).keeping(&unfinished_exts);
    let recovery = env.recovery();
    let policy = env.policy();
    let command = TransferHistoryMutation::new(&env.pool, &recovery, &records, &files, &policy);
    let result = command
        .delete(
            id,
            ctx.query.bool("deletesrc").unwrap_or(false),
            ctx.query.bool("deletedest").unwrap_or(false),
        )
        .await?;
    if let (Some(payload), Some(bus)) = (&result.download_file_deleted, state.event_bus()) {
        bus.post(
            mp_runtime::event::EventType::DownloadFileDeleted,
            Some(payload.clone()),
            None,
        );
    }
    Ok(response::reply(
        result.success(),
        &result.message,
        result.to_json(),
    ))
}

/// `POST /history/transfer/{history_id}/cleanup-resolved`：确认下载器任务已人工清理。
async fn resolve_transfer_cleanup(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    let id = path_id(&raw_id).map_err(|issue| ApiError::validation(vec![issue]))?;
    let env = Env::load(&state)?;
    let (records, helper) = mutation_parts(&state, &env).await?;
    let storage = state.storage(&env.service);
    let files = MediaFileDeleter::new(&storage, &records, &helper, &[]);
    let recovery = env.recovery();
    let policy = env.policy();
    let command = TransferHistoryMutation::new(&env.pool, &recovery, &records, &files, &policy);
    let result = command.resolve_cleanup(id).await?;
    Ok(response::reply(
        result.success,
        &result.message,
        Value::Null,
    ))
}

/// `POST /history/transfer/{history_id}/discard-corrupt`：放弃无活动租约的损坏任务，保留历史。
async fn discard_corrupt_transfer_history(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    let id = path_id(&raw_id).map_err(|issue| ApiError::validation(vec![issue]))?;
    let env = Env::load(&state)?;
    let policy = env.policy();
    let history = {
        let mut conn = env.pool.acquire().await?;
        query::get_transfer(&mut conn, &policy, id).await?
    };
    let Some(history) = history else {
        return Ok(response::reply(false, "整理记录不存在", Value::Null));
    };
    let Some(task_id) = history
        .row
        .transfer_task_id
        .clone()
        .filter(|t| !t.is_empty())
    else {
        return Ok(response::reply(
            true,
            "整理任务已清理",
            json!({ "history_id": id }),
        ));
    };
    let result = env
        .recovery()
        .discard_corrupt_by_history(&task_id, history.id())
        .await?;
    Ok(response::reply(
        result.discarded,
        &result.message,
        json!({ "history_id": id }),
    ))
}

/// `POST /history/transfer/{history_id}/replan`：识别修正后的重新规划（`mp-transfer`）。
async fn replan_transfer_history(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let id = path_id(&raw_id);
    let path_issue = id.as_ref().err().cloned();
    let fields = Fields::parse_json_body(&body, content_type(&headers));
    if !fields.body_ok() {
        let mut issues: Vec<ValidationIssue> = path_issue.into_iter().collect();
        issues.extend(fields.issues);
        return Err(ApiError::validation(issues));
    }
    let object = json_object(&headers, &body)?;
    let mut request = replan_request(&object, path_issue)?;
    request.history_id = i32::try_from(id.unwrap_or_default()).unwrap_or(i32::MAX);
    let env = Env::load(&state)?;
    let command = TransferReplan::new(env.pool.clone(), env.history.clock.clone());
    match command
        .request_replan(&request, env.max_failed_retries)
        .await
    {
        Ok(accepted) => Ok(response::reply(true, &accepted.message, Value::Null)),
        // `TransferExecutionConflictError` 与 `ValueError`（含其子类）按业务拒绝返回。
        Err(
            TransferError::ExecutionConflict(message)
            | TransferError::Invalid(message)
            | TransferError::Conflict(message)
            | TransferError::Rejected(message),
        ) => Ok(response::reply(false, &message, Value::Null)),
        Err(error) => Err(ApiError::internal(&error)),
    }
}
