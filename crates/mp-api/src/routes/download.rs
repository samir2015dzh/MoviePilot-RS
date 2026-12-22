//! 下载任务管理接口（工单 #52；Python `app/api/endpoints/download.py`）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /download/` | 下载查看用户 | 下载中任务（补下载历史的媒体摘要、站点与用户）；管理员与下载管理权限看全部，其余只看自己发起的任务（兼容分页） |
//! | `GET /download/start/{hashString}` | 管理用户 | 启动任务 |
//! | `GET /download/stop/{hashString}` | 管理用户 | 暂停任务 |
//! | `DELETE /download/{hashString}` | 管理用户 | 删除任务及其源文件 |
//! | `PATCH /download/{hashString}` | 管理用户 | 高级修改：启停、标签、限速、Tracker、保存位置与分类 |
//! | `POST /download/{hashString}/classify-source` | 管理用户 | 识别并归类已有任务（预览或经下载器执行保存位置调整与根目录重命名） |
//! | `GET /download/clients` | 令牌 | 已启用的下载器名称与类型（兼容分页参数，不据此分页） |
//! | `GET /download/paths` | 令牌 | 可直接用作 `save_path` 的下载目录 |
//!
//! 下载器运行时见 [`AppState::downloader`]；改动任务的操作在下载器任务锁内执行（`mp_download::locks`）。
//! 渠道令牌（`authorization_id`）在 Rust 侧一律拒绝，因此“下载管理权限可看全部”不再需要排除渠道令牌。

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::permissions::has_web_permission;
use mp_auth::service::AuthService;
use mp_download::{
    ClassifyRequest, OrganizeError, RecognizeQuery, SourceRecognizer, organize_existing_source,
};
use mp_meta::{MetaInfo, ParseOptions};
use mp_naming::{CategoryResolver, DirectoryConf, DirectoryHelper};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::AppState;
use crate::query::{Param, expected_values};
use crate::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, ValidationIssue};
use crate::routes::history::{Body, json_object, value_error};
use crate::routes::storage_files::lax_float;
use crate::routes::system::system_config;
use crate::routes::transfer::directory_helper;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const NAME: &[Param] = &[Param::str("name")];
    const CURRENT: &[Param] = &[Param::str("name"), Param::PAGE, Param::COUNT];
    const COMPAT: &[Param] = &[Param::PAGE, Param::COUNT];
    let manage = Guard::ManageUser;
    vec![
        route(
            Method::GET,
            "/download/",
            Guard::DownloadViewer,
            CURRENT,
            get(current),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/download/start/{hashString}",
            manage,
            NAME,
            get(start),
        ),
        route(
            Method::GET,
            "/download/stop/{hashString}",
            manage,
            NAME,
            get(stop),
        ),
        route(
            Method::GET,
            "/download/clients",
            Guard::Token,
            COMPAT,
            get(clients),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/download/paths",
            Guard::Token,
            COMPAT,
            get(paths),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::DELETE,
            "/download/{hashString}",
            manage,
            NAME,
            axum::routing::delete(remove),
        ),
        route(
            Method::PATCH,
            "/download/{hashString}",
            manage,
            &[],
            axum::routing::patch(update_task),
        ),
        route(
            Method::POST,
            "/download/{hashString}/classify-source",
            manage,
            &[],
            post(classify_source),
        ),
    ]
}

/// `GET /download/`：下载中任务。
async fn current(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let user = ctx.user()?;
    let runtime = state.downloader(&service).await?;
    let tasks = mp_download::tasks::downloading(&runtime, service.pool(), ctx.query.str("name"))
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let can_view_all = user.is_superuser
        || has_web_permission(
            false,
            user.permissions.as_ref(),
            "manage",
            Some("manage.downloading"),
        );
    let items = tasks
        .into_iter()
        .filter(|task| can_view_all || task.username.as_deref() == Some(user.name.as_str()))
        .map(|task| serde_json::to_value(task).map_err(|e| ApiError::internal(&e)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `GET /download/start/{hashString}`。
async fn start(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    set_downloading(&state, &hash, "start", ctx.query.str("name")).await
}

/// `GET /download/stop/{hashString}`。
async fn stop(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    set_downloading(&state, &hash, "stop", ctx.query.str("name")).await
}

async fn set_downloading(
    state: &AppState,
    hash: &str,
    operation: &str,
    name: Option<&str>,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let runtime = state.downloader(&service).await?;
    let ok = mp_download::tasks::set_downloading(&runtime, hash, operation, name).await;
    Ok(response::reply(ok, "", Value::Null))
}

/// `DELETE /download/{hashString}`：删除任务及其源文件。
async fn remove(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let runtime = state.downloader(&service).await?;
    let ok = mp_download::tasks::remove_downloading(&runtime, &hash, ctx.query.str("name")).await;
    Ok(response::reply(ok, "", Value::Null))
}

/// `GET /download/clients`：已启用的下载器。
async fn clients(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let downloaders = system_config(&service, "Downloaders").await?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        enabled_clients(&downloaders),
        None,
    ))
}

/// 已启用的服务实例的名称与类型（`ServiceClientInfo`）。
pub(crate) fn enabled_clients(services: &Value) -> Vec<Value> {
    services
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| truthy(d.get("enabled")))
        .map(|d| {
            json!({
                "name": d.get("name").cloned().unwrap_or(Value::Null),
                "type": d.get("type").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// Python 真值。
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// `GET /download/paths`：可直接作为下载 `save_path` 的下载目录（按优先级）。
async fn paths(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let helper = directory_helper(&service, CategoryResolver::new(None)).await?;
    let items = helper
        .download_dirs()
        .into_iter()
        .map(|dir| {
            let (storage, save_path) = save_location(dir);
            json!({
                "name": dir.name,
                "storage": storage,
                "download_path": dir.download_path,
                "save_path": save_path,
                "priority": dir.priority,
                "media_type": dir.media_type,
                "media_category": dir.media_category,
                "media_category_id": dir.media_category_id,
            })
        })
        .collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// 下载目录所在的存储，与可直接用作下载 `save_path` 的位置（`FileURI(storage, path).uri`）。
pub(crate) fn save_location(dir: &DirectoryConf) -> (String, String) {
    let storage = dir
        .storage
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned());
    let path = dir.download_path.as_deref().unwrap_or_default();
    let save_path = match (storage.as_str(), path) {
        ("local", "") => "/".to_owned(),
        ("local", path) => path.to_owned(),
        (storage, path) => format!("{storage}:{path}"),
    };
    (storage, save_path)
}

/// 带当前分类策略的目录规则助手（下载目录按分类定位）。
pub(crate) async fn classified_directories(
    state: &AppState,
    service: &Arc<AuthService>,
) -> Result<DirectoryHelper, ApiError> {
    let classification = state.classification(service).await?;
    let policy = mp_classify::execution::PolicySource::active_policy(&*classification.runtime)
        .map(|policy| policy.to_value());
    directory_helper(service, CategoryResolver::new(policy)).await
}

// ---------------------------------------------------------------------------
// 请求体校验
// ---------------------------------------------------------------------------

/// `Optional[Literal[...]]`：缺失与 `null` 为 `None`。
fn optional_literal(body: &mut Body<'_>, field: &str, allowed: &[&str]) -> Option<String> {
    match body.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Some(s.clone()),
        Some(_) => {
            body.issue(
                field,
                format!("Input should be {}", expected_values(allowed)),
                "literal_error",
            );
            None
        }
    }
}

/// `Optional[list[str]]`。
fn optional_str_list(body: &mut Body<'_>, field: &str) -> Option<Vec<String>> {
    match body.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            let mut valid = true;
            for (index, item) in items.iter().enumerate() {
                if let Value::String(s) = item {
                    out.push(s.clone());
                } else {
                    valid = false;
                    body.issues.push(ValidationIssue {
                        location: vec![json!("body"), json!(field), json!(index)],
                        message: "Input should be a valid string".to_owned(),
                        error_type: "string_type",
                    });
                }
            }
            valid.then_some(out)
        }
        Some(_) => {
            body.issue(field, "Input should be a valid list", "list_type");
            None
        }
    }
}

/// `Optional[float]`。
fn optional_float(body: &mut Body<'_>, field: &str) -> Option<f64> {
    let value = body.get(field)?;
    match lax_float(value) {
        Ok(number) => number,
        Err((kind, message)) => {
            body.issue(field, message, kind);
            None
        }
    }
}

/// `DownloadTaskUpdateRequest`。
fn parse_task_update(
    object: &Map<String, Value>,
) -> Result<mp_download::tasks::TaskUpdate, ApiError> {
    let mut body = Body::new(object);
    let update = mp_download::tasks::TaskUpdate {
        action: optional_literal(&mut body, "action", &["start", "stop"]),
        tags: optional_str_list(&mut body, "tags"),
        downloader: body.optional_str("downloader"),
        download_limit: optional_float(&mut body, "download_limit"),
        upload_limit: optional_float(&mut body, "upload_limit"),
        trackers: optional_str_list(&mut body, "trackers"),
        save_path: body.optional_str("save_path"),
        category: body.optional_str("category"),
        ratio_limit: optional_float(&mut body, "ratio_limit"),
        seeding_time_limit: body.int("seeding_time_limit", false, None),
    };
    body.finish()?;
    Ok(update)
}

/// `DownloadSourceClassificationRequest`（含模型校验器）。
fn parse_classify(object: &Map<String, Value>) -> Result<ClassifyRequest, ApiError> {
    let mut body = Body::new(object);
    let downloader = body.optional_str("downloader");
    let execute = body.optional_bool("execute", false).unwrap_or(false);
    let mode = match body.get("mode") {
        None => Some("recognize".to_owned()),
        Some(Value::String(s)) if s == "recognize" || s == "manual" => Some(s.clone()),
        Some(_) => {
            body.issue(
                "mode",
                format!(
                    "Input should be {}",
                    expected_values(&["recognize", "manual"])
                ),
                "literal_error",
            );
            None
        }
    };
    let target_path = body.optional_str("target_path");
    let type_name = optional_literal(&mut body, "type_name", &["电影", "电视剧"]);
    let media_source = body.media_source("media_source", false);
    let media_id = body.optional_str("media_id");
    let episode_group = body.optional_str("episode_group");
    let media_category = body.optional_str("media_category");
    let smart_rename = body.optional_bool("smart_rename", false).unwrap_or(true);
    let expected_current_path = body.optional_str("expected_current_path");
    let expected_target_path = body.optional_str("expected_target_path");
    let expected_content_path = body.optional_str("expected_content_path");
    let expected_root_name = body.optional_str("expected_root_name");
    body.finish()?;
    let mode = mode.unwrap_or_default();
    if mode == "manual" && target_path.as_deref().is_none_or(|p| p.trim().is_empty()) {
        return Err(value_error("手动指定目录模式必须填写目标路径"));
    }
    if media_source.is_none() && media_id.as_deref().is_some_and(|id| !id.trim().is_empty()) {
        return Err(value_error("填写媒体 ID 时必须选择数据源"));
    }
    Ok(ClassifyRequest {
        downloader,
        execute,
        mode,
        target_path,
        type_name,
        media_source,
        media_id,
        episode_group,
        media_category,
        smart_rename,
        expected_current_path,
        expected_target_path,
        expected_content_path,
        expected_root_name,
    })
}

/// `PATCH /download/{hashString}`：高级修改。
async fn update_task(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let request = parse_task_update(&object)?;
    let service = state.auth()?;
    let directories = classified_directories(&state, &service).await?;
    let runtime = state.downloader(&service).await?;
    match mp_download::tasks::update_task(&runtime, &directories, &hash, &request).await {
        Ok(data) => {
            let success = data["results"]
                .as_array()
                .is_none_or(|results| results.iter().all(|r| r["success"] == true));
            Ok(response::reply(success, "", data))
        }
        Err(message) => Ok(response::fail(&message)),
    }
}

/// `POST /download/{hashString}/classify-source`：识别并归类已有任务。
async fn classify_source(
    State(state): State<AppState>,
    Path(hash): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = json_object(&headers, &body)?;
    let request = parse_classify(&object)?;
    let service = state.auth()?;
    let directories = classified_directories(&state, &service).await?;
    let runtime = state.downloader(&service).await?;
    let recognizer = ChainSourceRecognizer {
        inner: state.recognizer(&service),
    };
    match organize_existing_source(
        &hash,
        &request,
        &runtime,
        service.pool(),
        &directories,
        &recognizer,
    )
    .await
    {
        Ok(data) => Ok(response::ok(data)),
        Err(OrganizeError::Invalid(message)) => Ok(response::fail(&message)),
        Err(OrganizeError::Internal(message)) => Err(ApiError::internal(&message)),
    }
}

/// 识别服务到下载归类识别端口的适配：识别出错记录日志并按未识别处理（Python 识别链同样吞掉异常）。
struct ChainSourceRecognizer {
    inner: Arc<dyn MediaRecognizer>,
}

impl SourceRecognizer for ChainSourceRecognizer {
    fn parse_options(&self) -> Arc<ParseOptions> {
        self.inner.parse_options()
    }

    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: RecognizeQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move {
            let result = match (query.media_source.as_deref(), query.media_id.as_deref()) {
                (Some(source), Some(id)) if !source.is_empty() && !id.is_empty() => {
                    self.inner
                        .recognize_media(query.mtype, source, id, query.episode_group.as_deref())
                        .await
                }
                _ => {
                    self.inner
                        .recognize_by_meta(
                            meta,
                            MetaQuery {
                                mtype: query.mtype,
                                media_source: query.media_source,
                                media_id: None,
                                episode_group: query.episode_group,
                            },
                        )
                        .await
                }
            };
            result.unwrap_or_else(|error| {
                warn!("下载任务归类识别失败：{error}");
                None
            })
        })
    }
}
