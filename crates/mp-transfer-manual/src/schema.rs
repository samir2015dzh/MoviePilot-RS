//! 接口响应模型投影（Python `app/schemas` 中 pydantic 模型对领域字典的校验与 `model_dump`）。
//!
//! 只覆盖已移植接口返回的模型：`FileItem`、`MetaInfo`、`MediaInfo`（含 `MediaCredit`、`MediaReleaseDate`、
//! `MediaEpisode` 等嵌套模型）、`TorrentInfo`、搜索与下载用的 `Context`、`TransferJob`/`TransferJobTask`、手动整理的预览项与提交回执。字段顺序与模型
//! 声明一致，缺省值与模型默认值一致；数值按 pydantic 宽松模式转换（整数字段接受整数值浮点与数字字符串，
//! 浮点字段接受整数），无法转换的值原样保留。

use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use mp_transfer_flow::jobs::{Job, JobOrigin, JobTask};
use serde_json::{Map, Number, Value, json};

/// 字段类型。
#[derive(Clone, Copy)]
enum Kind {
    /// 原样（字符串、字典与未细分的列表）。
    Any,
    /// 整数。
    Int,
    /// 浮点。
    Float,
    /// 布尔。
    Bool,
    /// `list[MediaCredit]`。
    Credits,
    /// `list[MediaReleaseDate]`。
    ReleaseDates,
    /// `Optional[MediaEpisode]`。
    Episode,
}

/// 缺省值。
#[derive(Clone, Copy)]
enum Default {
    Null,
    False,
    Zero,
    ZeroFloat,
    Empty,
    List,
    Dict,
    Root,
    Local,
    Unknown,
}

impl Default {
    fn value(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::False => Value::Bool(false),
            Self::Zero => json!(0),
            Self::ZeroFloat => json!(0.0),
            Self::Empty => Value::String(String::new()),
            Self::List => json!([]),
            Self::Dict => json!({}),
            Self::Root => json!("/"),
            Self::Local => json!("local"),
            Self::Unknown => json!("unknown"),
        }
    }
}

type Field = (&'static str, Kind, Default);

/// `app.schemas.context.MediaInfo` 的字段。
const MEDIA_FIELDS: &[Field] = &[
    ("media_source", Kind::Any, Default::Null),
    ("scrape_source", Kind::Any, Default::Null),
    ("type", Kind::Any, Default::Null),
    ("title", Kind::Any, Default::Null),
    ("en_title", Kind::Any, Default::Null),
    ("hk_title", Kind::Any, Default::Null),
    ("tw_title", Kind::Any, Default::Null),
    ("sg_title", Kind::Any, Default::Null),
    ("year", Kind::Any, Default::Null),
    ("title_year", Kind::Any, Default::Null),
    ("season", Kind::Int, Default::Null),
    ("tmdb_id", Kind::Int, Default::Null),
    ("imdb_id", Kind::Any, Default::Null),
    ("tvdb_id", Kind::Int, Default::Null),
    ("douban_id", Kind::Any, Default::Null),
    ("bangumi_id", Kind::Int, Default::Null),
    ("anilist_id", Kind::Int, Default::Null),
    ("anidb_id", Kind::Int, Default::Null),
    ("collection_id", Kind::Int, Default::Null),
    ("media_id", Kind::Any, Default::Null),
    ("original_language", Kind::Any, Default::Null),
    ("original_title", Kind::Any, Default::Null),
    ("release_date", Kind::Any, Default::Null),
    ("backdrop_path", Kind::Any, Default::Null),
    ("poster_path", Kind::Any, Default::Null),
    ("logo_path", Kind::Any, Default::Null),
    ("logo_language", Kind::Any, Default::Null),
    ("vote_average", Kind::Float, Default::ZeroFloat),
    ("overview", Kind::Any, Default::Null),
    ("library_category", Kind::Any, Default::Empty),
    ("metadata_category", Kind::Any, Default::Empty),
    ("classification", Kind::Any, Default::Null),
    ("classification_facts", Kind::Any, Default::Dict),
    ("category", Kind::Any, Default::Empty),
    ("seasons", Kind::Any, Default::Dict),
    ("season_info", Kind::Any, Default::List),
    ("season_years", Kind::Any, Default::Dict),
    ("names", Kind::Any, Default::List),
    ("actors", Kind::Any, Default::List),
    ("directors", Kind::Any, Default::List),
    ("detail_link", Kind::Any, Default::Null),
    ("adult", Kind::Bool, Default::False),
    ("created_by", Kind::Credits, Default::List),
    ("episode_run_time", Kind::Any, Default::List),
    ("genres", Kind::Any, Default::List),
    ("first_air_date", Kind::Any, Default::Null),
    ("homepage", Kind::Any, Default::Null),
    ("languages", Kind::Any, Default::List),
    ("last_air_date", Kind::Any, Default::Null),
    ("networks", Kind::Any, Default::List),
    ("number_of_episodes", Kind::Int, Default::Zero),
    ("number_of_seasons", Kind::Int, Default::Zero),
    ("origin_country", Kind::Any, Default::List),
    ("original_name", Kind::Any, Default::Null),
    ("production_companies", Kind::Any, Default::List),
    ("production_countries", Kind::Any, Default::List),
    ("spoken_languages", Kind::Any, Default::List),
    ("release_dates", Kind::ReleaseDates, Default::List),
    ("status", Kind::Any, Default::Null),
    ("tagline", Kind::Any, Default::Null),
    ("genre_ids", Kind::Any, Default::List),
    ("vote_count", Kind::Int, Default::Zero),
    ("popularity", Kind::Float, Default::ZeroFloat),
    ("runtime", Kind::Int, Default::Null),
    ("next_episode_to_air", Kind::Episode, Default::Null),
    ("content_rating", Kind::Any, Default::Null),
    ("episode_groups", Kind::Any, Default::List),
    ("episode_group", Kind::Any, Default::Null),
    ("tmdb_info", Kind::Any, Default::Null),
    ("douban_info", Kind::Any, Default::Null),
];

/// `MediaCredit` 的字段。
const CREDIT_FIELDS: &[Field] = &[
    ("id", Kind::Any, Default::Null),
    ("name", Kind::Any, Default::Null),
    ("original_name", Kind::Any, Default::Null),
    ("character", Kind::Any, Default::Null),
    ("type", Kind::Any, Default::Null),
    ("gender", Kind::Any, Default::Null),
    ("adult", Kind::Bool, Default::Null),
    ("known_for_department", Kind::Any, Default::Null),
    ("profile_path", Kind::Any, Default::Null),
    ("credit_id", Kind::Any, Default::Null),
    ("cast_id", Kind::Int, Default::Null),
    ("order", Kind::Int, Default::Null),
    ("department", Kind::Any, Default::Null),
    ("job", Kind::Any, Default::Null),
    ("popularity", Kind::Float, Default::Null),
    ("roles", Kind::Any, Default::List),
    ("title", Kind::Any, Default::Null),
    ("url", Kind::Any, Default::Null),
    ("uri", Kind::Any, Default::Null),
    ("sharing_url", Kind::Any, Default::Null),
    ("avatar", Kind::Any, Default::Null),
    ("images", Kind::Any, Default::Null),
    ("latin_name", Kind::Any, Default::Null),
    ("career", Kind::Any, Default::List),
    ("relation", Kind::Any, Default::Null),
    ("user", Kind::Any, Default::Null),
];

/// `MediaImageSet` 的字段。
const IMAGE_FIELDS: &[Field] = &[
    ("large", Kind::Any, Default::Null),
    ("common", Kind::Any, Default::Null),
    ("medium", Kind::Any, Default::Null),
    ("normal", Kind::Any, Default::Null),
    ("small", Kind::Any, Default::Null),
    ("grid", Kind::Any, Default::Null),
];

/// `MediaReleaseDate` 的字段。
const RELEASE_DATE_FIELDS: &[Field] = &[
    ("date", Kind::Any, Default::Null),
    ("iso_code", Kind::Any, Default::Null),
    ("note", Kind::Any, Default::Null),
    ("type", Kind::Int, Default::Null),
];

/// `MediaEpisode` 的字段。
const EPISODE_FIELDS: &[Field] = &[
    ("id", Kind::Int, Default::Null),
    ("air_date", Kind::Any, Default::Null),
    ("episode_number", Kind::Int, Default::Null),
    ("episode_type", Kind::Any, Default::Null),
    ("name", Kind::Any, Default::Null),
    ("overview", Kind::Any, Default::Null),
    ("production_code", Kind::Any, Default::Null),
    ("runtime", Kind::Int, Default::Null),
    ("season_number", Kind::Int, Default::Null),
    ("show_id", Kind::Int, Default::Null),
    ("still_path", Kind::Any, Default::Null),
    ("vote_average", Kind::Float, Default::Null),
    ("vote_count", Kind::Int, Default::Null),
];

/// `app.schemas.context.MetaInfo` 的字段。
const META_FIELDS: &[Field] = &[
    ("isfile", Kind::Bool, Default::False),
    ("org_string", Kind::Any, Default::Null),
    ("title", Kind::Any, Default::Null),
    ("subtitle", Kind::Any, Default::Null),
    ("type", Kind::Any, Default::Null),
    ("name", Kind::Any, Default::Null),
    ("cn_name", Kind::Any, Default::Null),
    ("en_name", Kind::Any, Default::Null),
    ("year", Kind::Any, Default::Null),
    ("total_season", Kind::Int, Default::Zero),
    ("begin_season", Kind::Int, Default::Null),
    ("end_season", Kind::Int, Default::Null),
    ("total_episode", Kind::Int, Default::Zero),
    ("begin_episode", Kind::Int, Default::Null),
    ("end_episode", Kind::Int, Default::Null),
    ("season_episode", Kind::Any, Default::Null),
    ("episode_list", Kind::Any, Default::List),
    ("part", Kind::Any, Default::Null),
    ("content_variant", Kind::Any, Default::Null),
    ("resource_type", Kind::Any, Default::Null),
    ("resource_effect", Kind::Any, Default::Null),
    ("resource_pix", Kind::Any, Default::Null),
    ("resource_team", Kind::Any, Default::Null),
    ("video_encode", Kind::Any, Default::Null),
    ("audio_encode", Kind::Any, Default::Null),
    ("edition", Kind::Any, Default::Null),
    ("web_source", Kind::Any, Default::Null),
    ("apply_words", Kind::Any, Default::Null),
    ("episode_group", Kind::Any, Default::Null),
    ("media_source", Kind::Any, Default::Null),
    ("media_id", Kind::Any, Default::Null),
];

/// `app.schemas.context.TorrentInfo` 的字段。
const TORRENT_FIELDS: &[Field] = &[
    ("site", Kind::Int, Default::Null),
    ("site_name", Kind::Any, Default::Null),
    ("site_cookie", Kind::Any, Default::Null),
    ("site_ua", Kind::Any, Default::Null),
    ("site_proxy", Kind::Bool, Default::False),
    ("site_order", Kind::Int, Default::Zero),
    ("site_downloader", Kind::Any, Default::Null),
    ("title", Kind::Any, Default::Null),
    ("description", Kind::Any, Default::Null),
    ("media_source", Kind::Any, Default::Null),
    ("media_id", Kind::Any, Default::Null),
    ("enclosure", Kind::Any, Default::Null),
    ("page_url", Kind::Any, Default::Null),
    ("size", Kind::Float, Default::ZeroFloat),
    ("seeders", Kind::Int, Default::Zero),
    ("peers", Kind::Int, Default::Zero),
    ("grabs", Kind::Int, Default::Zero),
    ("pubdate", Kind::Any, Default::Null),
    ("date_elapsed", Kind::Any, Default::Null),
    ("freedate", Kind::Any, Default::Null),
    ("uploadvolumefactor", Kind::Float, Default::Null),
    ("downloadvolumefactor", Kind::Float, Default::Null),
    ("hit_and_run", Kind::Bool, Default::False),
    ("labels", Kind::Any, Default::List),
    ("pri_order", Kind::Int, Default::Zero),
    ("category", Kind::Any, Default::Null),
    ("volume_factor", Kind::Any, Default::Null),
    ("freedate_diff", Kind::Any, Default::Null),
];

/// `app.schemas.context.Context` 的字段；三个嵌套模型另行投影。
const CONTEXT_FIELDS: &[Field] = &[
    ("meta_info", Kind::Any, Default::Null),
    ("media_info", Kind::Any, Default::Null),
    ("torrent_info", Kind::Any, Default::Null),
    ("resource_source", Kind::Any, Default::Unknown),
    ("match_source", Kind::Any, Default::Unknown),
    ("candidate_recognized", Kind::Bool, Default::False),
    ("media_info_is_target", Kind::Bool, Default::False),
    ("match_status", Kind::Any, Default::Null),
    ("match_reason", Kind::Any, Default::Null),
    ("confirmed_full_coverage", Kind::Bool, Default::False),
    ("subscription_download", Kind::Any, Default::Null),
    ("origin_media", Kind::Any, Default::Null),
];

/// `FileItem` 的字段（`source_item` 已是完整转储，只补齐被排除的字段）。
const FILEITEM_FIELDS: &[Field] = &[
    ("path", Kind::Any, Default::Root),
    ("storage", Kind::Any, Default::Local),
    ("type", Kind::Any, Default::Null),
    ("name", Kind::Any, Default::Null),
    ("basename", Kind::Any, Default::Null),
    ("extension", Kind::Any, Default::Null),
    ("size", Kind::Any, Default::Null),
    ("modify_time", Kind::Any, Default::Null),
    ("modify_time_ns", Kind::Any, Default::Null),
    ("change_time_ns", Kind::Any, Default::Null),
    ("children", Kind::Any, Default::List),
    ("fileid", Kind::Any, Default::Null),
    ("parent_fileid", Kind::Any, Default::Null),
    ("thumbnail", Kind::Any, Default::Null),
    ("pickcode", Kind::Any, Default::Null),
    ("drive_id", Kind::Any, Default::Null),
    ("url", Kind::Any, Default::Null),
];

/// `ManualTransferPreviewItem` 的字段。
const PREVIEW_ITEM_FIELDS: &[Field] = &[
    ("source", Kind::Any, Default::Null),
    ("source_storage", Kind::Any, Default::Null),
    ("source_item", Kind::Any, Default::Null),
    ("target", Kind::Any, Default::Null),
    ("target_dir", Kind::Any, Default::Null),
    ("success", Kind::Bool, Default::False),
    ("message", Kind::Any, Default::Null),
    ("failure_stage", Kind::Any, Default::Null),
    ("recovery_action", Kind::Any, Default::Null),
    ("overwrite_skipped", Kind::Bool, Default::False),
    ("type", Kind::Any, Default::Null),
    ("title", Kind::Any, Default::Null),
    ("season", Kind::Int, Default::Null),
    ("episode", Kind::Int, Default::Null),
    ("episode_end", Kind::Int, Default::Null),
    ("part", Kind::Any, Default::Null),
    ("org_string", Kind::Any, Default::Null),
    ("apply_words", Kind::Any, Default::List),
    ("resource_team", Kind::Any, Default::Null),
    ("customization", Kind::Any, Default::Null),
];

/// `ManualTransferSubmissionItem` 的字段（`state` 必填，单独校验）。
const SUBMISSION_ITEM_FIELDS: &[Field] = &[
    ("source", Kind::Any, Default::Null),
    ("target", Kind::Any, Default::Null),
    ("target_dir", Kind::Any, Default::Null),
    ("success", Kind::Bool, Default::False),
    ("message", Kind::Any, Default::Null),
    ("failure_stage", Kind::Any, Default::Null),
    ("recovery_action", Kind::Any, Default::Null),
    ("overwrite_skipped", Kind::Bool, Default::False),
];

/// `ManualTransferSubmissionItem.state` 的取值。
pub const SUBMISSION_STATES: [&str; 6] = [
    "accepted",
    "completed",
    "failed",
    "retry_wait",
    "skipped",
    "manual_review",
];

fn int_value(value: &Value) -> Value {
    match value {
        Value::Bool(b) => json!(i64::from(*b)),
        Value::Number(n) if n.is_f64() => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
            .map_or_else(
                || value.clone(),
                |f| {
                    #[allow(clippy::cast_possible_truncation)]
                    let i = f as i64;
                    json!(i)
                },
            ),
        Value::String(s) => {
            mp_transfer_flow::format::py_int(s).map_or_else(|| value.clone(), |i| json!(i))
        }
        other => other.clone(),
    }
}

fn float_value(value: &Value) -> Value {
    match value {
        Value::Number(n) if !n.is_f64() => n
            .as_f64()
            .and_then(Number::from_f64)
            .map_or_else(|| value.clone(), Value::Number),
        Value::Bool(b) => json!(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => mp_history::py::strip(s)
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map_or_else(|| value.clone(), Value::Number),
        other => other.clone(),
    }
}

fn bool_value(value: &Value) -> Value {
    mp_auth::lax::lax_bool(value).map_or_else(|_| value.clone(), Value::Bool)
}

fn convert(kind: Kind, value: &Value) -> Value {
    if value.is_null() {
        return Value::Null;
    }
    match kind {
        Kind::Any => value.clone(),
        Kind::Int => int_value(value),
        Kind::Float => float_value(value),
        Kind::Bool => bool_value(value),
        Kind::Credits => match value {
            Value::Array(items) => Value::Array(items.iter().map(credit).collect()),
            other => other.clone(),
        },
        Kind::ReleaseDates => match value {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| match item {
                        Value::Object(map) => Value::Object(model(map, RELEASE_DATE_FIELDS)),
                        other => other.clone(),
                    })
                    .collect(),
            ),
            other => other.clone(),
        },
        Kind::Episode => match value {
            Value::Object(map) => Value::Object(model(map, EPISODE_FIELDS)),
            other => other.clone(),
        },
    }
}

fn credit(value: &Value) -> Value {
    let Value::Object(map) = value else {
        return value.clone();
    };
    let mut out = model(map, CREDIT_FIELDS);
    for key in ["images", "avatar"] {
        if let Some(Value::Object(images)) = out.get(key) {
            let images = model(images, IMAGE_FIELDS);
            out.insert(key.into(), Value::Object(images));
        }
    }
    Value::Object(out)
}

/// 按字段表投影：取出已知字段（缺失时取缺省值）并转换类型，忽略多余字段。
fn model(data: &Map<String, Value>, fields: &[Field]) -> Map<String, Value> {
    fields
        .iter()
        .map(|(name, kind, default)| {
            let value = data
                .get(*name)
                .map_or_else(|| default.value(), |v| convert(*kind, v));
            ((*name).to_owned(), value)
        })
        .collect()
}

/// 可空文本。
#[must_use]
pub fn opt_text(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

/// 文件项路径文本。
#[must_use]
pub fn path_of(item: &FileItem) -> Option<String> {
    mp_transfer_flow::files::path_text(item)
}

/// `FileItem.model_dump()`。
#[must_use]
pub fn fileitem(item: &FileItem) -> Map<String, Value> {
    match mp_transfer_flow::submission::item_json(item) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `MediaInfo(**data)` 的 `model_dump()`（含 `category` 兼容字段的前置归一）。
#[must_use]
pub fn media_model(data: &Map<String, Value>) -> Map<String, Value> {
    let mut payload = data.clone();
    let library = match payload.get("library_category") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(other) => Some(other.clone()),
    };
    let library = library.unwrap_or_else(|| match payload.get("category") {
        Some(value) if mp_auth::lax::py_truthy(value) => value.clone(),
        _ => Value::String(String::new()),
    });
    payload.insert("library_category".into(), library.clone());
    payload.insert("category".into(), library);
    model(&payload, MEDIA_FIELDS)
}

/// `MetaInfo(**meta.to_dict())` 的 `model_dump()`。
#[must_use]
pub fn meta_model(meta: &MetaInfo) -> Map<String, Value> {
    model(&mp_transfer::snapshot::meta_to_dict(meta), META_FIELDS)
}

/// `Context.model_validate(context.to_dict())` 的 `model_dump()`。
#[must_use]
pub fn context_model(data: &Map<String, Value>) -> Map<String, Value> {
    let mut out = model(data, CONTEXT_FIELDS);
    for (name, value) in &mut out {
        if let Value::Object(fields) = value {
            let fields = match name.as_str() {
                "meta_info" => model(fields, META_FIELDS),
                "media_info" => media_model(fields),
                "torrent_info" => model(fields, TORRENT_FIELDS),
                _ => continue,
            };
            *value = Value::Object(fields);
        }
    }
    out
}

/// `MediaInfo.clear()` 后的 `to_dict()`。
fn cleared_media_dict(media: &MediaInfo) -> Map<String, Value> {
    let mut dict = mp_transfer::snapshot::media_to_dict(media);
    for key in ["seasons", "next_episode_to_air"] {
        dict.insert(key.into(), json!({}));
    }
    for key in [
        "genres",
        "season_info",
        "names",
        "actors",
        "directors",
        "production_companies",
        "production_countries",
        "spoken_languages",
        "networks",
        "episode_groups",
    ] {
        dict.insert(key.into(), json!([]));
    }
    dict
}

/// `JobManager.__get_media`：作业的媒体信息模型。
#[must_use]
pub fn job_media(origin: &JobOrigin) -> Map<String, Value> {
    let data = match origin {
        JobOrigin::Media(media) => cleared_media_dict(media),
        JobOrigin::Meta(meta) => {
            let name = meta.name();
            let year = meta.year.clone();
            let title_year = format!("{name} ({})", year.as_deref().unwrap_or("None"));
            let dict = mp_transfer::snapshot::meta_to_dict(meta);
            let mut data = Map::new();
            data.insert("title".into(), Value::String(name));
            data.insert("year".into(), opt_text(year));
            data.insert("title_year".into(), Value::String(title_year));
            data.insert(
                "type".into(),
                dict.get("type").cloned().unwrap_or(Value::Null),
            );
            data
        }
        JobOrigin::File(name) => {
            let mut data = Map::new();
            data.insert("title".into(), opt_text(name.clone()));
            data.insert("title_year".into(), opt_text(name.clone()));
            data
        }
    };
    media_model(&data)
}

/// `TransferJobTask` 的 `model_dump()`。
#[must_use]
pub fn job_task(task: &JobTask) -> Value {
    json!({
        "fileitem": Value::Object(fileitem(&task.fileitem)),
        "meta": task.meta.as_ref().map_or(Value::Null, |m| Value::Object(meta_model(m))),
        "state": task.state,
        "downloader": task.downloader,
        "download_hash": task.download_hash,
    })
}

/// `TransferJob` 的 `model_dump()`（完整 `GET /transfer/queue` 的列表项）。
#[must_use]
pub fn job(job: &Job) -> Value {
    json!({
        "media": Value::Object(job_media(&job.origin)),
        "season": job.season,
        "tasks": job.tasks.iter().map(job_task).collect::<Vec<_>>(),
    })
}

/// `ManualTransferPreviewItem.model_validate(item).model_dump()`：`source_item` 补齐转储时排除的
/// `children`/`url`/`thumbnail`。
#[must_use]
pub fn preview_item(item: &Map<String, Value>) -> Map<String, Value> {
    let mut out = model(item, PREVIEW_ITEM_FIELDS);
    if let Some(Value::Object(source)) = out.get("source_item") {
        let source = model(source, FILEITEM_FIELDS);
        out.insert("source_item".into(), Value::Object(source));
    }
    out
}

/// `ManualTransferSubmissionItem.model_validate(item).model_dump()`。
///
/// # Errors
///
/// `state` 缺失或不是允许的取值时返回 `Err`（Python 校验失败）。
pub fn submission_item(item: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let state = item
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| SUBMISSION_STATES.contains(s))
        .ok_or_else(|| "整理回执状态无效".to_owned())?;
    let mut out = Map::new();
    out.insert("state".into(), Value::String(state.to_owned()));
    out.extend(model(item, SUBMISSION_ITEM_FIELDS));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_model_fills_defaults_and_category() {
        let data = json!({"title": "A", "category": "动画", "vote_average": 7, "tmdb_id": "12"});
        let out = media_model(data.as_object().unwrap());
        assert_eq!(out.len(), MEDIA_FIELDS.len());
        assert_eq!(out["library_category"], "动画");
        assert_eq!(out["category"], "动画");
        assert_eq!(out["vote_average"], json!(7.0));
        assert_eq!(out["tmdb_id"], json!(12));
        assert_eq!(out["popularity"], json!(0.0));
        assert_eq!(out.keys().next().map(String::as_str), Some("media_source"));
    }
}
