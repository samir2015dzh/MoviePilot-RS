//! 手动添加下载接口（工单 #56；Python `app/api/endpoints/download.py` 的提交部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `POST /download/` | 当前用户 | 添加下载（含媒体信息）：请求的媒体在识别源为 TMDB 时按统一规则转为 TMDB 主身份，手动下载始终使用所选下载器 |
//! | `POST /download/add` | 当前用户 | 添加下载（不含媒体信息）：按显式身份或种子标题识别；识别不到时返回 `requires_confirmation`，确认后按种子分类构造最小媒体继续下载 |
//!
//! 提交经 [`AppState::download_submitter`]（`mp_download::submission`）。请求体按 pydantic 模型校验：
//! `TorrentInfo` 逐字段宽松校验；`MediaInfo` 只校验对象形状与媒体身份，其余字段按宽松模式转换后使用
//! （嵌套模型的类型错误不报 422，Python 报 422）。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::post;
use mp_download::submission::{
    ConvertOptions, DownloadContext, SubmitArgs, TorrentInfo, convert_download_identity_to_tmdb,
};
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{self, TMDB};
use serde_json::{Map, Number, Value, json};
use tracing::warn;

use crate::AppState;
use crate::query::expected_values;
use crate::recognize::MetaQuery;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, ValidationIssue, int_message};
use crate::routes::history::json_object;
use crate::routes::storage_files::lax_float;
use crate::routes::transfer::MEDIA_SOURCES;
use crate::torrent_secrets;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::POST,
            "/download/",
            Guard::ActiveUser,
            &[],
            post(download),
        ),
        route(
            Method::POST,
            "/download/add",
            Guard::ActiveUser,
            &[],
            post(add),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 请求体校验
// ---------------------------------------------------------------------------

/// 带位置前缀的字段校验。
pub(crate) struct Fields<'a> {
    pub(crate) object: &'a Map<String, Value>,
    pub(crate) location: Vec<Value>,
    pub(crate) issues: &'a mut Vec<ValidationIssue>,
}

impl Fields<'_> {
    pub(crate) fn issue(&mut self, field: &str, message: impl Into<String>, kind: &'static str) {
        let mut location = self.location.clone();
        location.push(json!(field));
        self.issues.push(ValidationIssue {
            location,
            message: message.into(),
            error_type: kind,
        });
    }

    /// `Optional[str]`。
    pub(crate) fn text(&mut self, field: &str) -> Value {
        match self.object.get(field) {
            None | Some(Value::Null) => Value::Null,
            Some(value @ Value::String(_)) => value.clone(),
            Some(_) => {
                self.issue(field, "Input should be a valid string", "string_type");
                Value::Null
            }
        }
    }

    /// `Optional[int] = default`。
    pub(crate) fn int(&mut self, field: &str, default: Value) -> Value {
        match self.object.get(field) {
            None => default,
            Some(Value::Null) => Value::Null,
            Some(value) => match mp_auth::lax::optional_int(Some(value)) {
                Ok(Some(n)) => json!(n),
                Ok(None) => Value::Null,
                Err(error) => {
                    self.issue(field, int_message(error.0), error.0);
                    Value::Null
                }
            },
        }
    }

    /// `Optional[float] = default`。
    pub(crate) fn float(&mut self, field: &str, default: Value) -> Value {
        match self.object.get(field) {
            None => default,
            Some(value) => match lax_float(value) {
                Ok(Some(f)) => Number::from_f64(f).map_or(Value::Null, Value::Number),
                Ok(None) => Value::Null,
                Err((kind, message)) => {
                    self.issue(field, message, kind);
                    Value::Null
                }
            },
        }
    }

    /// `Optional[bool] = default`。
    pub(crate) fn boolean(&mut self, field: &str, default: Value) -> Value {
        match self.object.get(field) {
            None => default,
            Some(Value::Null) => Value::Null,
            Some(value) => match mp_auth::lax::lax_bool(value) {
                Ok(b) => Value::Bool(b),
                Err(error) if error.0 == "bool_parsing" => {
                    self.issue(
                        field,
                        "Input should be a valid boolean, unable to interpret input",
                        "bool_parsing",
                    );
                    Value::Null
                }
                Err(_) => {
                    self.issue(field, "Input should be a valid boolean", "bool_type");
                    Value::Null
                }
            },
        }
    }

    /// `Optional[list[str]] = []`。
    pub(crate) fn str_list(&mut self, field: &str) -> Value {
        match self.object.get(field) {
            None => json!([]),
            Some(Value::Null) => Value::Null,
            Some(Value::Array(items)) => {
                let mut valid = true;
                for (index, item) in items.iter().enumerate() {
                    if !item.is_string() {
                        valid = false;
                        let mut location = self.location.clone();
                        location.extend([json!(field), json!(index)]);
                        self.issues.push(ValidationIssue {
                            location,
                            message: "Input should be a valid string".to_owned(),
                            error_type: "string_type",
                        });
                    }
                }
                if valid {
                    Value::Array(items.clone())
                } else {
                    Value::Null
                }
            }
            Some(_) => {
                self.issue(field, "Input should be a valid list", "list_type");
                Value::Null
            }
        }
    }

    /// `Optional[MediaSource]`。
    pub(crate) fn media_source(&mut self, field: &str, value: Option<&Value>) -> Value {
        match value {
            None | Some(Value::Null) => Value::Null,
            Some(value) => {
                if let Some(source) = value.as_str().and_then(identity::normalize_source) {
                    Value::String(source)
                } else {
                    self.issue(
                        field,
                        format!("Input should be {}", expected_values(MEDIA_SOURCES)),
                        "enum",
                    );
                    Value::Null
                }
            }
        }
    }
}

/// `_normalize_legacy_media_source`：旧数据的 `source` 键迁移为 `media_source`。
pub(crate) fn legacy_media_source(object: &Map<String, Value>) -> Option<&Value> {
    if let Some(value) = object.get("media_source") {
        return Some(value);
    }
    let source = object.get("source")?;
    if object.contains_key("media_id")
        && mp_transfer::codec::truthy(Some(source))
        && source
            .as_str()
            .and_then(identity::normalize_source)
            .is_some()
    {
        return Some(source);
    }
    None
}

/// `OptionalMediaIdentityMixin` 的后置校验：显式提供的来源与编号必须成对、非空且不为 0；返回规范化编号。
pub(crate) fn validate_identity(
    object: &Map<String, Value>,
    source: &Value,
    media_id: &Value,
) -> Result<Value, &'static str> {
    let source_provided = legacy_media_source(object).is_some();
    let id_provided = object.contains_key("media_id");
    if source_provided != id_provided {
        return Err("media_source 和 media_id 必须同时提供");
    }
    let normalized = media_id
        .as_str()
        .map(|id| identity::py_strip(id).to_owned());
    let has_source = source.as_str().is_some_and(|s| !s.is_empty());
    if has_source != normalized.as_deref().is_some_and(|id| !id.is_empty()) {
        return Err("media_source 和 media_id 必须同时提供");
    }
    if normalized.as_deref() == Some("0") {
        return Err("media_id 不能为 0");
    }
    Ok(normalized.map_or(Value::Null, Value::String))
}

fn model_issue(issues: &mut Vec<ValidationIssue>, param: Option<&str>, message: &str) {
    let mut location = vec![json!("body")];
    location.extend(param.map(|param| json!(param)));
    issues.push(ValidationIssue {
        location,
        message: format!("Value error, {message}"),
        error_type: "value_error",
    });
}

/// 必填的模型参数：缺失或不是对象时记录问题。
fn model_object<'a>(
    body: &'a Map<String, Value>,
    param: &str,
    issues: &mut Vec<ValidationIssue>,
) -> Option<&'a Map<String, Value>> {
    match body.get(param) {
        None => {
            issues.push(ValidationIssue {
                location: vec![json!("body"), json!(param)],
                message: "Field required".to_owned(),
                error_type: "missing",
            });
            None
        }
        Some(Value::Object(object)) => Some(object),
        Some(_) => {
            issues.push(ValidationIssue {
                location: vec![json!("body"), json!(param)],
                message: "Input should be a valid dictionary or object to extract fields from"
                    .to_owned(),
                error_type: "model_attributes_type",
            });
            None
        }
    }
}

/// `TorrentInfo` 模型：校验并返回 `model_dump()`（字段声明顺序）；站点资源接口也用它投影响应。
pub(crate) fn torrent_model(
    object: &Map<String, Value>,
    issues: &mut Vec<ValidationIssue>,
) -> Option<Map<String, Value>> {
    let before = issues.len();
    let mut fields = Fields {
        object,
        location: vec![json!("body"), json!("torrent_in")],
        issues,
    };
    let mut out = Map::new();
    out.insert("site".into(), fields.int("site", Value::Null));
    for name in ["site_name", "site_cookie", "site_ua"] {
        out.insert(name.into(), fields.text(name));
    }
    out.insert(
        "site_proxy".into(),
        fields.boolean("site_proxy", json!(false)),
    );
    out.insert("site_order".into(), fields.int("site_order", json!(0)));
    for name in ["site_downloader", "title", "description"] {
        out.insert(name.into(), fields.text(name));
    }
    let source = fields.media_source("media_source", legacy_media_source(object));
    out.insert("media_source".into(), source.clone());
    let media_id = fields.text("media_id");
    out.insert("media_id".into(), media_id.clone());
    for name in ["enclosure", "page_url"] {
        out.insert(name.into(), fields.text(name));
    }
    out.insert("size".into(), fields.float("size", json!(0.0)));
    for name in ["seeders", "peers", "grabs"] {
        out.insert(name.into(), fields.int(name, json!(0)));
    }
    for name in ["pubdate", "date_elapsed", "freedate"] {
        out.insert(name.into(), fields.text(name));
    }
    for name in ["uploadvolumefactor", "downloadvolumefactor"] {
        out.insert(name.into(), fields.float(name, Value::Null));
    }
    out.insert(
        "hit_and_run".into(),
        fields.boolean("hit_and_run", json!(false)),
    );
    out.insert("labels".into(), fields.str_list("labels"));
    out.insert("pri_order".into(), fields.int("pri_order", json!(0)));
    out.insert("category".into(), fields.text("category"));
    out.insert("volume_factor".into(), fields.text("volume_factor"));
    out.insert("freedate_diff".into(), fields.text("freedate_diff"));
    if issues.len() > before {
        return None;
    }
    match validate_identity(object, &source, &media_id) {
        Ok(id) => {
            out.insert("media_id".into(), id);
            Some(out)
        }
        Err(message) => {
            model_issue(issues, Some("torrent_in"), message);
            None
        }
    }
}

/// `MediaInfo` 请求模型：校验对象形状与媒体身份，返回 `model_dump()`（宽松转换）；`param` 为嵌入式请求体的参数名，
/// 整个请求体就是模型时为 `None`。
pub(crate) fn media_model(
    object: &Map<String, Value>,
    param: Option<&str>,
    issues: &mut Vec<ValidationIssue>,
) -> Option<Map<String, Value>> {
    let before = issues.len();
    let mut location = vec![json!("body")];
    location.extend(param.map(|param| json!(param)));
    let mut fields = Fields {
        object,
        location,
        issues,
    };
    let source = fields.media_source("media_source", legacy_media_source(object));
    let media_id = fields.text("media_id");
    if issues.len() > before {
        return None;
    }
    let normalized = match validate_identity(object, &source, &media_id) {
        Ok(id) => id,
        Err(message) => {
            model_issue(issues, param, message);
            return None;
        }
    };
    let mut payload = object.clone();
    payload.insert("media_source".into(), source);
    payload.insert("media_id".into(), normalized);
    Some(mp_transfer_manual::schema::media_model(&payload))
}

/// 可选文本参数（`Annotated[str | None, Body()] = None`）。
fn optional_text(
    body: &Map<String, Value>,
    param: &str,
    issues: &mut Vec<ValidationIssue>,
) -> Option<String> {
    match body.get(param) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            issues.push(ValidationIssue {
                location: vec![json!("body"), json!(param)],
                message: "Input should be a valid string".to_owned(),
                error_type: "string_type",
            });
            None
        }
    }
}

/// 多个 `Body()` 参数的嵌入式请求体：空体或 `null` 视同空对象；其他非对象值时每个参数都报缺失；参数为
/// `null` 视同未提供（取默认值，必填参数报缺失）。JSON 解析失败按通用规则报错。
fn embedded_body(
    headers: &HeaderMap,
    body: &Bytes,
    params: &[&str],
) -> Result<Map<String, Value>, ApiError> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(mut object)) => {
            object.retain(|_, value| !value.is_null());
            Ok(object)
        }
        Ok(Value::Null) => Ok(Map::new()),
        Ok(_) => Err(ApiError::validation(
            params
                .iter()
                .map(|param| ValidationIssue {
                    location: vec![json!("body"), json!(param)],
                    message: "Field required".to_owned(),
                    error_type: "missing",
                })
                .collect(),
        )),
        Err(_) => json_object(headers, body),
    }
}

pub(crate) fn finish(issues: Vec<ValidationIssue>) -> Result<(), ApiError> {
    if issues.is_empty() {
        Ok(())
    } else {
        Err(ApiError::validation(issues))
    }
}

// ---------------------------------------------------------------------------
// 媒体身份
// ---------------------------------------------------------------------------

pub(crate) fn tmdb_recognize_source(state: &AppState) -> Result<bool, ApiError> {
    let service = state.auth()?;
    let source = service.settings().recognize_source.clone();
    Ok(identity::normalize_source(&source).as_deref() == Some(TMDB))
}

fn added(download_id: &str) -> Response {
    response::reply(
        true,
        "",
        json!({"download_id": download_id, "requires_confirmation": false}),
    )
}

/// `MetaInfo(title=torrent_in.title or "", subtitle=torrent_in.description)`。
fn torrent_meta(torrent: &Map<String, Value>, state: &AppState) -> Result<MetaInfo, ApiError> {
    let service = state.auth()?;
    let options = state.recognizer(&service).parse_options();
    let title = torrent
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let subtitle = torrent.get("description").and_then(Value::as_str);
    Ok(mp_meta::parse_metainfo(title, subtitle, None, &options))
}

/// 下载器提交并返回接口结果。
async fn submit(
    state: &AppState,
    mut context: DownloadContext,
    args: SubmitArgs,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let submitter = state.download_submitter(&service).await?;
    let outcome = submitter
        .download_single(&mut context, &args, None)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    match outcome.hash.filter(|h| !h.is_empty()) {
        Some(hash) => Ok(added(&hash)),
        None => Ok(response::fail("任务添加失败")),
    }
}

/// `POST /download/`：添加下载（含媒体信息）。
async fn download(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = embedded_body(
        &headers,
        &body,
        &["media_in", "torrent_in", "downloader", "save_path"],
    )?;
    let mut issues = Vec::new();
    let media_in = model_object(&object, "media_in", &mut issues)
        .and_then(|media| media_model(media, Some("media_in"), &mut issues));
    let torrent_in = model_object(&object, "torrent_in", &mut issues)
        .and_then(|torrent| torrent_model(torrent, &mut issues));
    let downloader = optional_text(&object, "downloader", &mut issues);
    let save_path = optional_text(&object, "save_path", &mut issues);
    finish(issues)?;
    let (Some(media_in), Some(mut torrent_in)) = (media_in, torrent_in) else {
        return Err(ApiError::internal(&"请求体无效"));
    };
    let user = ctx.user()?.name.clone();
    if let Err(message) = torrent_secrets::restore(&state, &state.auth()?, &mut torrent_in).await {
        return Ok(response::fail(message));
    }
    let mut media = MediaInfo::from_dict(&media_in).map_err(|e| ApiError::internal(&e.0))?;
    let mut meta = torrent_meta(&torrent_in, &state)?;
    let mut origin_media = None;
    // _convert_manual_download_media
    if matches!(media.media_type(), Some(MediaType::Movie | MediaType::Tv))
        && tmdb_recognize_source(&state)?
        && let Some((source, id)) = media.identity()
        && source != TMDB
    {
        let service = state.auth()?;
        let submitter = state.download_submitter(&service).await?;
        let options = submitter.settings().parse_options.clone();
        if let Some(converted) = convert_download_identity_to_tmdb(
            submitter.recognizer().as_ref(),
            &meta,
            &source,
            &id,
            ConvertOptions {
                source_media: Some(&media),
                ..ConvertOptions::default()
            },
            &options,
        )
        .await
        {
            meta = converted.meta;
            media = converted.media;
            origin_media = Some(converted.origin_media);
        }
    }
    let mut torrent = TorrentInfo::from_dict(&torrent_in);
    // 手动下载始终使用选择的下载器
    torrent.set_site_downloader(downloader.as_deref());
    let mut context = DownloadContext::new(meta, media, torrent);
    context.origin_media = origin_media;
    submit(
        &state,
        context,
        SubmitArgs {
            username: Some(user),
            save_path,
            source: Some("Manual".to_owned()),
            user_specified: true,
            ..SubmitArgs::default()
        },
    )
    .await
}

/// `_build_unrecognized_media_info`：用户确认的未识别资源的最小媒体。
fn unrecognized_media(
    torrent: &Map<String, Value>,
    meta: &MetaInfo,
) -> Result<MediaInfo, ApiError> {
    let category = torrent
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let collapse = |kind: MediaType| {
        if kind == MediaType::Collection {
            MediaType::Movie
        } else {
            kind
        }
    };
    let mut kind = MediaType::from_zh(category)
        .or_else(|| identity::type_from_agent(category))
        .map_or(MediaType::Unknown, collapse);
    if !matches!(kind, MediaType::Movie | MediaType::Tv) {
        kind = collapse(meta.media_type);
    }
    if !matches!(kind, MediaType::Movie | MediaType::Tv) {
        kind = MediaType::Unknown;
    }
    let name = meta.name();
    let title = if name.is_empty() {
        torrent.get("title").cloned().unwrap_or(Value::Null)
    } else {
        Value::String(name)
    };
    let mut data = Map::new();
    data.insert("type".into(), Value::from(kind.as_str()));
    data.insert("title".into(), title);
    data.insert(
        "year".into(),
        meta.year.clone().map_or(Value::Null, Value::String),
    );
    MediaInfo::from_dict(&data).map_err(|e| ApiError::internal(&e.0))
}

/// `POST /download/add`：添加下载（不含媒体信息）。
#[allow(clippy::too_many_lines, reason = "按 Python 识别分支逐项对应")]
async fn add(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let object = embedded_body(
        &headers,
        &body,
        &[
            "torrent_in",
            "media_source",
            "media_id",
            "allow_unrecognized",
            "downloader",
            "save_path",
        ],
    )?;
    let mut issues = Vec::new();
    let torrent_in = model_object(&object, "torrent_in", &mut issues)
        .and_then(|torrent| torrent_model(torrent, &mut issues));
    let media_source = {
        let mut fields = Fields {
            object: &object,
            location: vec![json!("body")],
            issues: &mut issues,
        };
        match fields.media_source("media_source", object.get("media_source")) {
            Value::String(s) => Some(s),
            _ => None,
        }
    };
    let media_id = optional_text(&object, "media_id", &mut issues);
    let allow_unrecognized = {
        let mut fields = Fields {
            object: &object,
            location: vec![json!("body")],
            issues: &mut issues,
        };
        fields.boolean("allow_unrecognized", json!(false)) == json!(true)
    };
    let downloader = optional_text(&object, "downloader", &mut issues);
    let save_path = optional_text(&object, "save_path", &mut issues);
    finish(issues)?;
    let Some(mut torrent_in) = torrent_in else {
        return Err(ApiError::internal(&"请求体无效"));
    };
    let user = ctx.user()?.name.clone();
    if let Err(message) = torrent_secrets::restore(&state, &state.auth()?, &mut torrent_in).await {
        return Ok(response::fail(message));
    }
    // _resolve_add_media
    if media_source.is_none() != media_id.is_none() {
        return Ok(response::fail("媒体来源和媒体 ID 必须同时提供"));
    }
    let service = state.auth()?;
    let recognizer = state.recognizer(&service);
    let mut meta = torrent_meta(&torrent_in, &state)?;
    let explicit = media_source
        .clone()
        .filter(|s| !s.is_empty())
        .zip(media_id.clone().filter(|id| !id.is_empty()));
    let mut media = None;
    if let Some((source, id)) = explicit {
        // _resolve_explicit_download_media
        if let Some((normalized_source, normalized_id)) =
            identity::resolve_explicit(Some(&source), Some(&id))
            && normalized_source != TMDB
            && tmdb_recognize_source(&state)?
            && (normalized_source == "imdb"
                || identity::resolve_values(
                    torrent_in.get("media_source"),
                    torrent_in.get("media_id"),
                ) == Some((normalized_source.clone(), normalized_id.clone())))
        {
            let submitter = state.download_submitter(&service).await?;
            let options = submitter.settings().parse_options.clone();
            if let Some(converted) = convert_download_identity_to_tmdb(
                submitter.recognizer().as_ref(),
                &meta,
                &normalized_source,
                &normalized_id,
                ConvertOptions::default(),
                &options,
            )
            .await
            {
                meta = converted.meta;
                media = Some(converted.media);
            }
        }
        if media.is_none() {
            media = recognizer
                .recognize_media_with_meta(&mut meta, None, &source, &id, None)
                .await
                .unwrap_or_else(|error| {
                    warn!("手动下载识别失败：{error}");
                    None
                });
        }
    } else {
        media = recognizer
            .recognize_by_meta(
                &mut meta,
                MetaQuery {
                    media_source: media_source.clone(),
                    ..MetaQuery::default()
                },
            )
            .await
            .unwrap_or_else(|error| {
                warn!("手动下载识别失败：{error}");
                None
            });
    }
    let media = match media {
        Some(media) => media,
        None if !allow_unrecognized => {
            return Ok(response::reply(
                false,
                "无法识别媒体信息",
                json!({"download_id": null, "requires_confirmation": true}),
            ));
        }
        None => unrecognized_media(&torrent_in, &meta)?,
    };
    // _origin_media_for_converted_add
    let origin_media = match (
        identity::resolve_explicit(media_source.as_deref(), media_id.as_deref()),
        media.identity(),
    ) {
        (Some((origin_source, origin_id)), Some((final_source, _)))
            if origin_source != TMDB && final_source == TMDB =>
        {
            let mut origin = Map::new();
            origin.insert("media_source".into(), Value::String(origin_source));
            origin.insert("media_id".into(), Value::String(origin_id));
            Some(origin)
        }
        _ => None,
    };
    let torrent = TorrentInfo::from_dict(&torrent_in);
    let mut context = DownloadContext::new(meta, media, torrent);
    context.origin_media = origin_media;
    submit(
        &state,
        context,
        SubmitArgs {
            username: Some(user),
            downloader,
            save_path,
            source: Some("Manual".to_owned()),
            user_specified: true,
            ..SubmitArgs::default()
        },
    )
    .await
}
