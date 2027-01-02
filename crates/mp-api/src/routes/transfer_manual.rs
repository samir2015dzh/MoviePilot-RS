//! 手动整理、目的路径匹配与集数定位推荐（Python `app/api/endpoints/transfer.py`，工单 #51）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `POST /transfer/manual` | 管理用户 | 按文件项、多选文件项或整理记录（`logid`/`logids`）手动整理；`background` 查询参数为真时进入整理队列，`preview` 只预览 |
//! | `POST /transfer/manual/target-path` | 管理用户 | 按源文件匹配整理目录，返回媒体库存储、路径与整理设置 |
//! | `POST /transfer/episode-format/recommend` | 管理用户 | 按目录或多选文件样本推荐集数定位模板 |
//!
//! 请求体按 `ManualTransferItem`/`EpisodeFormatRecommendItem` 校验（`POST /transfer/manual/history` 共用同一
//! 校验）。手动整理经 [`mp_transfer_flow::TransferFlow::do_transfer`] 执行；按来源与编号指定媒体时先经识别端口
//! 识别并补全图片。响应组装见 [`mp_transfer_manual::manual`]。
//!
//! 与 Python 版的差异：`logid`/`logids` 超出数据库整数范围时按“整理记录不存在”回复（Python 由数据库驱动
//! 报错为 500）；整理工作流尚未注入时（[`AppState::set_transfer_flow`]）需要执行整理的请求返回 500。

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::post;
use mp_auth::service::AuthService;
use mp_history::feedback::refused_existing_target;
use mp_history::transfer_history::{self, TransferHistoryRow};
use mp_meta::MediaType;
use mp_storage::FileItem;
use mp_storage::instances::StorageSnapshot;
use mp_transfer_flow::files::FileRules;
use mp_transfer_flow::recognizer::IdQuery;
use mp_transfer_flow::workflow::TransferRequest;
use mp_transfer_flow::{TransferFlow, submission::WorkflowResult};
use mp_transfer_manual::manual::{self, PreviewBatch, Reply};
use mp_transfer_manual::recommend::{EpisodeFormatRecommender, enabled_rules};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, ValidationIssue, int_message};
use crate::routes::history::{Body, json_object, optional_identity, storage_records};
use crate::routes::storage_files::item_from_object;
use crate::routes::system::system_config;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const MANUAL: &[Param] = &[Param::bool("background")];
    vec![
        route(
            Method::POST,
            "/transfer/manual/target-path",
            Guard::ManageUser,
            &[],
            post(match_target_path),
        ),
        route(
            Method::POST,
            "/transfer/manual",
            Guard::ManageUser,
            MANUAL,
            post(manual_transfer),
        ),
        route(
            Method::POST,
            "/transfer/episode-format/recommend",
            Guard::ManageUser,
            &[],
            post(recommend_episode_format),
        ),
    ]
}

// ---------------------------------------------------------------------------
// ManualTransferItem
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

/// 校验后的 `ManualTransferItem`。
#[allow(clippy::struct_excessive_bools)] // 与 Python 请求模型字段一一对应。
#[derive(Debug, Clone, Default)]
pub(crate) struct ManualItem {
    pub(crate) fileitem: Option<FileItem>,
    pub(crate) fileitems: Option<Vec<FileItem>>,
    pub(crate) logid: Option<i64>,
    pub(crate) logids: Option<Vec<i64>>,
    target_storage: Option<String>,
    target_path: Option<String>,
    media_source: Option<String>,
    media_id: Option<String>,
    type_name: Option<String>,
    season: Option<i64>,
    transfer_type: Option<String>,
    episode_format: Option<String>,
    episode_detail: Option<String>,
    episode_part: Option<String>,
    episode_offset: Option<String>,
    min_filesize: Option<i64>,
    scrape: Option<bool>,
    library_type_folder: Option<bool>,
    library_category_folder: Option<bool>,
    from_history: bool,
    episode_group: Option<String>,
    preview: bool,
    reorganize: bool,
    skip_success: bool,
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

/// `Optional[List[FileItem]]` 字段（元素不能为 `null`）。
fn fileitem_list(
    value: Option<&Value>,
    field: &str,
    issues: &mut Vec<ValidationIssue>,
) -> Option<Vec<FileItem>> {
    optional_list(value, field, issues, |value, location, issues| {
        if value.is_null() {
            issues.push(model_attributes_issue(location));
            return None;
        }
        optional_fileitem(Some(value), location, issues)
    })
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

/// 按 `ManualTransferItem` 校验请求体。
pub(crate) fn manual_transfer_item(object: &Map<String, Value>) -> Result<ManualItem, ApiError> {
    let object = normalize_legacy_source(object);
    let mut body = Body::new(&object);
    let mut item = ManualItem::default();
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
                item.fileitem = optional_fileitem(body.get(field), &location, &mut body.issues);
            }
            "fileitems" => {
                let value = body.get(field);
                item.fileitems = fileitem_list(value, field, &mut body.issues);
            }
            "logid" => item.logid = body.int(field, false, None),
            "logids" => {
                let value = body.get(field);
                item.logids =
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
            "media_source" => item.media_source = body.media_source(field, false),
            "season" => item.season = body.int(field, false, None),
            "min_filesize" => {
                item.min_filesize = match body.get(field) {
                    None => Some(0),
                    Some(_) => body.int(field, false, None),
                };
            }
            "skip_success" => item.skip_success = body.optional_bool(field, false).unwrap_or(false),
            "scrape" => item.scrape = body.optional_bool(field, true),
            "library_type_folder" => item.library_type_folder = body.optional_bool(field, true),
            "library_category_folder" => {
                item.library_category_folder = body.optional_bool(field, true);
            }
            "from_history" => item.from_history = body.optional_bool(field, true).unwrap_or(false),
            "preview" => item.preview = body.optional_bool(field, true).unwrap_or(false),
            "reorganize" => item.reorganize = body.optional_bool(field, true).unwrap_or(false),
            _ => {
                debug_assert!(MANUAL_STR_FIELDS.contains(&field));
                let value = body.optional_str(field);
                match field {
                    "target_storage" => item.target_storage = value,
                    "target_path" => item.target_path = value,
                    "media_id" => item.media_id = value,
                    "type_name" => item.type_name = value,
                    "transfer_type" => item.transfer_type = value,
                    "episode_format" => item.episode_format = value,
                    "episode_detail" => item.episode_detail = value,
                    "episode_part" => item.episode_part = value,
                    "episode_offset" => item.episode_offset = value,
                    _ => item.episode_group = value,
                }
            }
        }
    }
    if body.issues.is_empty() {
        optional_identity(&body, item.media_source.as_deref())?;
    }
    body.finish()?;
    // 身份校验后的规范化：`media_id` 去除首尾空白。
    item.media_id = item
        .media_id
        .map(|id| mp_history::py::strip(&id).to_owned());
    Ok(item)
}

// ---------------------------------------------------------------------------
// 整理记录
// ---------------------------------------------------------------------------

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

/// 按主键读取整理记录（超出数据库整数范围时视为不存在）。
async fn history(
    conn: &mut sqlx::PgConnection,
    logid: i64,
) -> Result<Option<TransferHistoryRow>, ApiError> {
    Ok(match i32::try_from(logid) {
        Ok(id) => transfer_history::get(conn, id).await?,
        Err(_) => None,
    })
}

/// 成功的移动整理以目标文件为源。
fn moved(history: &TransferHistoryRow) -> bool {
    history.status.unwrap_or(false)
        && history
            .mode
            .as_deref()
            .is_some_and(|mode| mode.contains("move"))
}

/// 历史文件项快照（`ManualTransferHistory` 只保留对象）。
fn snapshot(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| v.is_object())
}

/// 非空对象。
fn nonempty_object(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_object)
        .is_some_and(|o| !o.is_empty())
}

/// 按主键取历史并选出手动整理的源文件项；失败时返回公开文案。
async fn history_fileitem(
    conn: &mut sqlx::PgConnection,
    logid: i64,
) -> Result<Result<FileItem, String>, ApiError> {
    let Some(history) = history(conn, logid).await? else {
        return Ok(Err(format!("整理记录不存在，ID：{logid}")));
    };
    let payload = if moved(&history) {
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
pub(crate) async fn source_fileitems(
    conn: &mut sqlx::PgConnection,
    item: &ManualItem,
) -> Result<Result<Vec<FileItem>, String>, ApiError> {
    let logids = match (&item.logids, item.logid) {
        (Some(ids), _) if !ids.is_empty() => ids.clone(),
        (_, Some(id)) if id != 0 => vec![id],
        _ => {
            return Ok(Ok(match &item.fileitems {
                Some(items) if !items.is_empty() => items.clone(),
                _ => item.fileitem.clone().into_iter().collect(),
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

// ---------------------------------------------------------------------------
// POST /transfer/manual/target-path
// ---------------------------------------------------------------------------

/// `POST /transfer/manual/target-path`：根据源文件匹配手动整理目的路径。
async fn match_target_path(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let item = manual_transfer_item(&object)?;
    let service = state.auth()?;
    let mut conn = service.pool().acquire().await?;
    let items = match source_fileitems(&mut conn, &item).await? {
        Ok(items) => manual::deduplicate(items),
        Err(message) => return Ok(response::fail(&message)),
    };
    drop(conn);
    let directories = system_config(&service, "Directories").await?;
    let dumps = directories
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .map(|raw| {
                    mp_transfer::snapshot::directory_dump(raw)
                        .map_err(|error| ApiError::internal(&error))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    let helper =
        crate::routes::transfer::directory_helper(&service, mp_naming::CategoryResolver::new(None))
            .await?;
    let data = mp_transfer_manual::target::match_target_path(
        &helper,
        &dumps,
        &items,
        item.target_storage.as_deref(),
    );
    Ok(response::ok(data))
}

// ---------------------------------------------------------------------------
// POST /transfer/manual
// ---------------------------------------------------------------------------

/// 手动整理的执行上下文（`_execute_manual_transfer` 的参数）。
struct Execution<'a> {
    flow: Option<&'a Arc<TransferFlow>>,
    item: &'a ManualItem,
    background: bool,
    target_path: Option<String>,
    mtype: Option<MediaType>,
    force: bool,
    downloader: Option<String>,
    download_hash: Option<String>,
    cleanup_dest_fileitem: Option<FileItem>,
}

impl Execution<'_> {
    /// `TransferChain.manual_transfer`：按来源与编号预先识别，再执行整理请求。
    async fn manual_transfer(
        &self,
        fileitem: &FileItem,
        sync_extra_files: bool,
        selected_fileitems: Option<Vec<FileItem>>,
    ) -> Result<WorkflowResult, ApiError> {
        let item = self.item;
        tracing::info!(
            "手动整理：{} ...",
            mp_transfer_flow::files::path_text(fileitem).unwrap_or_default()
        );
        let explicit_identity = item.media_source.is_some() || item.media_id.is_some();
        let source = item.media_source.clone().filter(|s| !s.is_empty());
        let media_id = item.media_id.clone().filter(|s| !s.is_empty());
        if explicit_identity && (source.is_none() || media_id.is_none()) {
            return Ok(WorkflowResult::failure(
                "手动整理需要同时提供 media_source 和 media_id",
            ));
        }
        let flow = self
            .flow
            .ok_or_else(|| ApiError::internal(&"整理工作流未启用"))?;
        let report_results = !item.preview;
        let mut request = TransferRequest::new(fileitem.clone());
        request.target_storage = item.target_storage.clone();
        request.target_path = self.target_path.clone();
        request.media_source = item.media_source.clone();
        request.mtype = self.mtype;
        request.transfer_type = item.transfer_type.clone();
        request.season = item.season;
        request.epformat = manual::episode_format(
            item.episode_format.as_deref(),
            item.episode_detail.as_deref(),
            item.episode_part.as_deref(),
            item.episode_offset.as_deref(),
        );
        request.min_filesize = item.min_filesize.unwrap_or(0);
        request.scrape = item.scrape;
        request.library_type_folder = item.library_type_folder;
        request.library_category_folder = item.library_category_folder;
        request.force = self.force;
        request.background = self.background;
        request.manual = true;
        request.downloader = self.downloader.clone();
        request.download_hash = self.download_hash.clone();
        request.preview = item.preview;
        request.reorganize = item.reorganize;
        request.sync_extra_files = sync_extra_files;
        request.cleanup_dest_fileitem = self.cleanup_dest_fileitem.clone();
        request.selected_fileitems = selected_fileitems;
        request.report_results = report_results;
        request.skip_success = item.skip_success;
        if let (Some(source), Some(media_id)) = (source, media_id) {
            let recognizer = flow.recognizer();
            let found = recognizer
                .recognize_media(IdQuery {
                    mtype: self.mtype,
                    media_source: source.clone(),
                    media_id: media_id.clone(),
                    episode_group: item.episode_group.clone(),
                })
                .await;
            let Some(mut media) = found else {
                return Ok(WorkflowResult::failure(
                    "未识别到媒体信息，请检查媒体来源和媒体 ID 后重试",
                ));
            };
            media.set("scrape_source", Value::String(source));
            request.mediainfo = Some(recognizer.obtain_images(media).await);
            request.media_id = Some(media_id);
        }
        let result = flow
            .do_transfer(request, None)
            .await
            .map_err(|error| ApiError::internal(&error))?;
        if explicit_identity && result.success {
            tracing::info!(
                "{} 整理请求处理完成",
                mp_transfer_flow::files::path_text(fileitem).unwrap_or_default()
            );
            return Ok(WorkflowResult {
                success: true,
                payload: if item.preview || report_results {
                    result.payload
                } else {
                    Value::String(String::new())
                },
            });
        }
        Ok(result)
    }
}

fn reply(reply: Reply) -> Response {
    response::reply(reply.success, &reply.message, reply.data)
}

/// 逐条读取多选历史与各自的源文件，同一源文件只取第一条；内层 `Err` 为给用户的说明。
async fn history_records(
    conn: &mut sqlx::PgConnection,
    logids: &[i64],
) -> Result<Result<Vec<(TransferHistoryRow, FileItem)>, String>, ApiError> {
    let mut seen = HashSet::new();
    let mut records = Vec::with_capacity(logids.len());
    for &logid in logids {
        let Some(history) = history(conn, logid).await? else {
            return Ok(Err(format!("整理记录不存在，ID：{logid}")));
        };
        let payload = if moved(&history) {
            snapshot(history.dest_fileitem.as_ref())
        } else {
            snapshot(history.src_fileitem.as_ref())
        };
        if !nonempty_object(payload) {
            return Ok(Err(format!("整理记录缺少文件信息，ID：{logid}")));
        }
        if let Some(fileitem) = restore_history_fileitem(payload)?
            && let Some(key) = manual::source_key(&fileitem)
            && seen.insert(key)
        {
            records.push((history, fileitem));
        }
    }
    Ok(Ok(records))
}

/// 多选历史重整：每条记录用自己的媒体身份、季集与下载上下文整理，合并成一份回执。
async fn retransfer_histories(
    flow: Option<&Arc<TransferFlow>>,
    item: &ManualItem,
    records: Vec<(TransferHistoryRow, FileItem)>,
    background: bool,
) -> Result<Response, ApiError> {
    let target_path = manual::target_path(item.target_path.as_deref());
    let mut results = ManualResults::default();
    for (history, fileitem) in records {
        let mut context = item.clone();
        if item.from_history {
            restore_history_metadata(&mut context, &history);
        }
        let mtype = match manual::media_type(context.type_name.as_deref()) {
            Ok(mtype) => mtype,
            Err(message) => return Ok(response::fail(&message)),
        };
        let execution = Execution {
            flow,
            item: &context,
            background,
            target_path: target_path.clone(),
            mtype,
            force: history.status.unwrap_or(false),
            downloader: history.downloader.filter(|_| item.from_history),
            download_hash: history.download_hash.filter(|_| item.from_history),
            cleanup_dest_fileitem: None,
        };
        results.run(&execution, &fileitem).await?;
    }
    Ok(results.finish(item.preview))
}

/// 逐个文件整理的合并结果。
#[derive(Default)]
struct ManualResults {
    preview: PreviewBatch,
    submissions: Vec<Map<String, Value>>,
    failed: bool,
}

impl ManualResults {
    async fn run(&mut self, execution: &Execution<'_>, src: &FileItem) -> Result<(), ApiError> {
        let result = execution.manual_transfer(src, false, None).await?;
        if execution.item.preview {
            self.preview.push(src, &result);
            return Ok(());
        }
        self.failed |= !result.success;
        let target_path = execution.target_path.as_deref();
        self.submissions.extend(
            manual::submission_items(src, result.success, &result.payload, target_path)
                .map_err(|error| ApiError::internal(&error))?,
        );
        Ok(())
    }

    fn finish(self, preview: bool) -> Response {
        reply(if preview {
            self.preview.finish()
        } else {
            manual::submission_reply(!self.failed, self.submissions)
        })
    }
}

/// `restore_manual_transfer_history_metadata`：用单条历史还原媒体身份与合并集范围；无法解析的季集按没有处理。
fn restore_history_metadata(item: &mut ManualItem, history: &TransferHistoryRow) {
    let nonempty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    if let Some(kind) = nonempty(&history.media_type) {
        item.type_name = Some(kind);
    }
    if let Some(source) = nonempty(&history.media_source) {
        item.media_source = Some(source);
    }
    if let Some(media_id) = nonempty(&history.media_id) {
        item.media_id = Some(media_id);
    }
    if let Some(season) = history.seasons.as_deref().and_then(manual::history_season) {
        item.season = Some(season);
    }
    if let Some(group) = nonempty(&history.episode_group) {
        item.episode_group = Some(group);
    }
    if let Some(detail) = history
        .episodes
        .as_deref()
        .and_then(manual::history_episode_detail)
    {
        item.episode_detail = Some(detail);
    }
}

/// 历史的目标位置是否已是其他成功记录的文件：是则不能当旧目标清理。
async fn target_taken_over(
    service: &AuthService,
    conn: &mut sqlx::PgConnection,
    history: &TransferHistoryRow,
) -> Result<bool, ApiError> {
    let records = storage_records(service).await?;
    let snapshot = StorageSnapshot::new(&records);
    let owner = transfer_history::other_target_owner(conn, history, &snapshot).await?;
    Ok(owner.is_some())
}

/// `POST /transfer/manual`：手动整理（`_route_manual_transfer` 与 `_execute_manual_transfer`）。
#[allow(clippy::too_many_lines)]
async fn manual_transfer(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let mut item = manual_transfer_item(&object)?;
    let background = ctx.query.bool("background").unwrap_or(false);
    let service = state.auth()?;
    let mut conn = service.pool().acquire().await?;
    if let Some(logids) = item.logids.take().filter(|ids| !ids.is_empty()) {
        let records = match history_records(&mut conn, &logids).await? {
            Ok(records) if !records.is_empty() => records,
            Ok(_) => return Ok(response::fail("缺少参数")),
            Err(message) => return Ok(response::fail(&message)),
        };
        drop(conn);
        let flow = state.transfer_flow();
        return Box::pin(retransfer_histories(flow, &item, records, background)).await;
    }

    let mut force = false;
    let mut downloader = None;
    let mut download_hash = None;
    let target_path = manual::target_path(item.target_path.as_deref());
    let mut cleanup_dest_fileitem = None;
    let src_fileitems = if let Some(logid) = item.logid.filter(|id| *id != 0) {
        let Some(history) = history(&mut conn, logid).await? else {
            return Ok(response::fail(&format!("整理记录不存在，ID：{logid}")));
        };
        // 失败历史必须经过整理链的重试/重整判定，不能绕过旧任务直接重新准入。
        force = history.status.unwrap_or(false);
        downloader = history.downloader.clone().filter(|_| item.from_history);
        download_hash = history.download_hash.clone().filter(|_| item.from_history);
        let dest = snapshot(history.dest_fileitem.as_ref());
        let fileitem = if moved(&history) {
            restore_history_fileitem(dest)?
        } else {
            let fileitem = restore_history_fileitem(snapshot(history.src_fileitem.as_ref()))?;
            if nonempty_object(dest)
                && !item.preview
                && !item.reorganize
                && !refused_existing_target(
                    history.status,
                    history.failure_stage.as_deref(),
                    history.errmsg.as_deref(),
                )
                && !target_taken_over(&service, &mut conn, &history).await?
            {
                cleanup_dest_fileitem = restore_history_fileitem(dest)?;
            }
            fileitem
        };
        if item.from_history {
            restore_history_metadata(&mut item, &history);
        }
        fileitem.into_iter().collect()
    } else if let Some(items) = item.fileitems.clone().filter(|items| !items.is_empty()) {
        items
    } else if let Some(fileitem) = item.fileitem.clone() {
        vec![fileitem]
    } else {
        return Ok(response::fail("缺少参数"));
    };
    drop(conn);
    let src_fileitems = manual::deduplicate(src_fileitems);
    if src_fileitems.is_empty() {
        return Ok(response::fail("缺少参数"));
    }
    let mtype = match manual::media_type(item.type_name.as_deref()) {
        Ok(mtype) => mtype,
        Err(message) => return Ok(response::fail(&message)),
    };
    let rules = FileRules::from_settings(&service.settings());
    let explicit = item
        .fileitems
        .as_ref()
        .is_some_and(|items| !items.is_empty());
    // Python 按 API 运行配置快照中并不存在的 `video_extensions` 判定主视频（回退为空表），批次从不成立。
    let selected = manual::selected_media_fileitems(&src_fileitems, explicit, mtype, &[], &rules);
    let explicit = explicit && selected.is_none();
    let execution = Execution {
        flow: state.transfer_flow(),
        item: &item,
        background,
        target_path,
        mtype,
        force,
        downloader,
        download_hash,
        cleanup_dest_fileitem,
    };
    let target_path = execution.target_path.as_deref();

    // 前端显式传入文件列表时，按选中的文件逐个处理，避免将目录整体展开。
    if explicit {
        let mut results = ManualResults::default();
        for src in &src_fileitems {
            results.run(&execution, src).await?;
        }
        return Ok(results.finish(item.preview));
    }

    let src = &src_fileitems[0];
    let result = execution.manual_transfer(src, true, selected).await?;
    if !item.preview {
        let items = manual::submission_items(src, result.success, &result.payload, target_path)
            .map_err(|error| ApiError::internal(&error))?;
        return Ok(reply(manual::submission_reply(result.success, items)));
    }
    let preview = manual::single_preview_reply(src, &result, target_path)
        .map_err(|error| ApiError::internal(&error))?;
    Ok(reply(preview))
}

// ---------------------------------------------------------------------------
// POST /transfer/episode-format/recommend
// ---------------------------------------------------------------------------

/// `POST /transfer/episode-format/recommend`：根据目录样本推荐集数定位模板。
async fn recommend_episode_format(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let mut body = Body::new(&object);
    let location = [json!("body"), json!("fileitem")];
    let fileitem = optional_fileitem(body.get("fileitem"), &location, &mut body.issues);
    let value = body.get("fileitems");
    let fileitems = fileitem_list(value, "fileitems", &mut body.issues);
    body.finish()?;
    let service = state.auth()?;
    let target = fileitem
        .as_ref()
        .and_then(mp_transfer_flow::files::path_text)
        .unwrap_or_else(|| "None".to_owned());
    tracing::info!("开始推荐集数定位模板：{target}");
    let table = system_config(&service, "EpisodeFormatRuleTable").await?;
    let rules = enabled_rules(Some(&table));
    let file_rules = FileRules::from_settings(&service.settings());
    let options = state.recognizer(&service).parse_options();
    let recommender = EpisodeFormatRecommender {
        rules: &file_rules,
        parse_options: &options,
    };
    let fileitems: Option<Vec<Option<FileItem>>> =
        fileitems.map(|items| items.into_iter().map(Some).collect());
    let storage = state.storage(&service);
    let result = recommender
        .recommend_episode_format(&storage, &rules, fileitem.as_ref(), fileitems.as_deref())
        .await;
    match result {
        Ok(data) => {
            tracing::info!("推荐集数定位模板成功：{target} - 规则 {}", data.rule_name);
            Ok(response::ok(data.to_value()))
        }
        Err(message) => {
            tracing::warn!("推荐集数定位模板失败：{target} - {message}");
            let public = mp_transfer_exec::feedback::public_transfer_message(Some(&message))
                .unwrap_or_default();
            Ok(response::fail(&public))
        }
    }
}
