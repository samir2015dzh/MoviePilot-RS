//! 领域对象与持久快照之间的转换：文件项、目录配置、剧集详情（pydantic `model_validate` /
//! `model_dump(mode="json")`）、元数据与媒体信息（`to_jsonable_python`、`to_dict`）以及
//! Python `TransferChain.__restore_meta_snapshot` / `__restore_mediainfo_snapshot`。

use std::ffi::OsString;

use mp_meta::{MediaType, MetaInfo, MetaKind};
use mp_recognize::MediaInfo;
use mp_storage::fileitem::{FileItem, LOCAL};
use serde_json::{Map, Value};

use crate::classification::classification_result_dump;
use crate::codec::JsonMap;
use crate::error::{TransferError, TransferResult};

fn field_error(model: &str, key: &str) -> TransferError {
    TransferError::invalid(format!("{model} 字段 {key} 无效"))
}

/// pydantic 宽松模式的可选整数：整数、整值浮点数或十进制字符串。
fn lax_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e18)
                .map(|f| {
                    #[allow(clippy::cast_possible_truncation)]
                    let int = f as i64;
                    int
                })
        }),
        Value::String(text) => mp_config::parse_py_int(text).and_then(|v| i64::try_from(v).ok()),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
}

/// pydantic 宽松模式的可选浮点数。
fn lax_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => mp_media::text::py_strip(text).parse().ok(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        _ => None,
    }
}

/// pydantic 宽松模式的可选布尔值。
fn lax_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// 模型字段的类型。
#[derive(Clone, Copy)]
enum Kind {
    Text,
    Int,
    Float,
    Bool,
    List,
}

fn coerce(model: &str, key: &str, kind: Kind, value: &Value) -> TransferResult<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let converted = match kind {
        Kind::Text => value.as_str().map(|text| Value::String(text.to_owned())),
        Kind::Int => lax_int(value).map(Value::from),
        Kind::Float => lax_float(value)
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number),
        Kind::Bool => lax_bool(value).map(Value::Bool),
        Kind::List => value.is_array().then(|| value.clone()),
    };
    converted.ok_or_else(|| field_error(model, key))
}

fn dump_model(
    model: &str,
    fields: &[(&str, Kind, Value)],
    payload: &JsonMap,
) -> TransferResult<JsonMap> {
    let mut out = Map::new();
    for (key, kind, default) in fields {
        let value = match payload.get(*key) {
            None => default.clone(),
            Some(value) => coerce(model, key, *kind, value)?,
        };
        out.insert((*key).to_owned(), value);
    }
    Ok(out)
}

/// `TransferDirectoryConf.model_validate(payload).model_dump(mode="json")`。
pub fn directory_dump(payload: &JsonMap) -> TransferResult<JsonMap> {
    use Kind::{Bool, Int, Text};
    let fields = [
        ("name", Text, Value::Null),
        ("priority", Int, Value::from(0)),
        ("storage", Text, Value::Null),
        ("download_path", Text, Value::Null),
        ("media_type", Text, Value::Null),
        ("media_category", Text, Value::Null),
        ("media_category_id", Text, Value::Null),
        ("download_type_folder", Bool, Value::Bool(false)),
        ("download_category_folder", Bool, Value::Bool(false)),
        ("monitor_type", Text, Value::Null),
        ("monitor_mode", Text, Value::String("fast".into())),
        ("transfer_type", Text, Value::Null),
        ("overwrite_mode", Text, Value::Null),
        ("library_path", Text, Value::Null),
        ("library_storage", Text, Value::Null),
        ("renaming", Bool, Value::Bool(false)),
        ("scraping", Bool, Value::Bool(false)),
        ("notify", Bool, Value::Bool(true)),
        ("library_type_folder", Bool, Value::Bool(false)),
        ("library_category_folder", Bool, Value::Bool(false)),
    ];
    dump_model("TransferDirectoryConf", &fields, payload)
}

/// `TmdbEpisode.model_validate(payload).model_dump(mode="json")`（演职人员列表原样保留）。
pub fn episode_dump(payload: &JsonMap) -> TransferResult<JsonMap> {
    use Kind::{Float, Int, List, Text};
    let fields = [
        ("air_date", Text, Value::Null),
        ("episode_number", Int, Value::Null),
        ("episode_type", Text, Value::Null),
        ("id", Int, Value::Null),
        ("name", Text, Value::Null),
        ("overview", Text, Value::Null),
        ("runtime", Int, Value::Null),
        ("season_number", Int, Value::Null),
        ("still_path", Text, Value::Null),
        ("vote_average", Float, Value::Null),
        ("crew", List, Value::Array(Vec::new())),
        ("guest_stars", List, Value::Array(Vec::new())),
    ];
    dump_model("TmdbEpisode", &fields, payload)
}

/// 一组剧集详情的规范化快照。
pub fn episodes_dump(items: &[JsonMap]) -> TransferResult<Vec<JsonMap>> {
    items.iter().map(episode_dump).collect()
}

/// 目录配置快照转为目录规则使用的配置。
#[must_use]
pub fn directory_conf(payload: &JsonMap) -> mp_naming::DirectoryConf {
    mp_naming::DirectoryConf::from_value(&Value::Object(payload.clone()))
}

/// `FileItem.model_validate(payload)`：字段按宽松模式转换，类型不符时报错。
pub fn fileitem_from_payload(payload: &JsonMap) -> TransferResult<FileItem> {
    const MODEL: &str = "FileItem";
    let text = |key: &str, default: Option<&str>| -> TransferResult<Option<String>> {
        match payload.get(key) {
            None => Ok(default.map(str::to_owned)),
            Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(field_error(MODEL, key)),
        }
    };
    let int = |key: &str| -> TransferResult<Option<i64>> {
        match payload.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => lax_int(value)
                .map(Some)
                .ok_or_else(|| field_error(MODEL, key)),
        }
    };
    let os = |value: Option<String>| value.map(OsString::from);
    let children = match payload.get("children") {
        None => Some(Vec::new()),
        Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|child| {
                    child
                        .as_object()
                        .ok_or_else(|| field_error(MODEL, "children"))
                        .and_then(fileitem_from_payload)
                })
                .collect::<TransferResult<Vec<_>>>()?,
        ),
        Some(_) => return Err(field_error(MODEL, "children")),
    };
    Ok(FileItem {
        path: os(text("path", Some("/"))?),
        storage: text("storage", Some(LOCAL))?,
        kind: text("type", None)?,
        name: os(text("name", None)?),
        basename: os(text("basename", None)?),
        extension: os(text("extension", None)?),
        size: int("size")?,
        modify_time: match payload.get("modify_time") {
            None | Some(Value::Null) => None,
            Some(value) => Some(lax_float(value).ok_or_else(|| field_error(MODEL, "modify_time"))?),
        },
        modify_time_ns: int("modify_time_ns")?,
        change_time_ns: int("change_time_ns")?,
        children,
        fileid: text("fileid", None)?,
        parent_fileid: text("parent_fileid", None)?,
        thumbnail: text("thumbnail", None)?,
        pickcode: text("pickcode", None)?,
        drive_id: text("drive_id", None)?,
        url: text("url", None)?,
    })
}

/// `fileitem.model_dump(mode="json")`；路径含非 UTF-8 字节时无法写入 JSON。
pub fn fileitem_payload(item: &FileItem) -> TransferResult<JsonMap> {
    match item.to_json() {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) | Err(_) => Err(TransferError::invalid(
            "'utf-8' codec can't encode characters: surrogates not allowed",
        )),
    }
}

/// 元数据对象的 Python 类名（`type(meta).__name__`）。
#[must_use]
pub fn meta_kind_name(meta: &MetaInfo) -> &'static str {
    match meta.kind {
        MetaKind::Video => "MetaVideo",
        MetaKind::Anime => "MetaAnime",
    }
}

/// 媒体信息对象的 Python 类名。
pub const MEDIAINFO_KIND: &str = "MediaInfo";

fn meta_fields(meta: &MetaInfo) -> JsonMap {
    match serde_json::to_value(meta) {
        Ok(Value::Object(mut map)) => {
            map.remove("kind");
            map
        }
        _ => Map::new(),
    }
}

fn explicit_episodes_value(meta: &MetaInfo) -> Value {
    meta.explicit_episodes()
        .map_or(Value::Null, |episodes| Value::from(episodes.to_vec()))
}

/// `to_jsonable_python(meta)`：数据类全部字段（含 `_explicit_episodes`），按声明顺序。
#[must_use]
pub fn meta_jsonable(meta: &MetaInfo) -> JsonMap {
    let fields = meta_fields(meta);
    let mut out = Map::new();
    for (key, value) in fields {
        let after_end_episode = key == "end_episode";
        out.insert(key, value);
        if after_end_episode {
            out.insert("_explicit_episodes".into(), explicit_episodes_value(meta));
        }
    }
    out
}

/// `meta.to_dict()`：字段（`_explicit_episodes` 只在非空时出现）加 `season_episode`、`edition`、
/// `name`、`episode_list` 派生值。
#[must_use]
pub fn meta_to_dict(meta: &MetaInfo) -> JsonMap {
    let mut out = meta_fields(meta);
    if meta.explicit_episodes().is_some() {
        out.insert("_explicit_episodes".into(), explicit_episodes_value(meta));
    }
    out.insert(
        "season_episode".into(),
        Value::String(meta.season_episode()),
    );
    out.insert("edition".into(), Value::String(meta.edition()));
    out.insert("name".into(), Value::String(meta.name()));
    out.insert("episode_list".into(), Value::from(meta.episode_list()));
    out
}

/// 只读属性（Python `property` 且没有 setter），恢复时跳过。
const META_READONLY: [&str; 3] = ["season_episode", "edition", "episode_list"];

/// `__restore_meta_snapshot`：从持久快照恢复元数据，不重新解析文件名。
///
/// 按快照键顺序写入：`name` 走 setter（纯中文写入 `cn_name`，否则写入 `en_name` 并清空
/// `cn_name`），`type` 必须是有效媒体类型，`_explicit_episodes` 原样恢复，未知键忽略。
#[allow(clippy::too_many_lines)]
pub fn restore_meta(payload: Option<&JsonMap>, kind: Option<&Value>) -> TransferResult<MetaInfo> {
    let Some(payload) = payload.filter(|map| !map.is_empty()) else {
        return Err(TransferError::planning_state(
            "整理持久快照缺少已解析元数据",
        ));
    };
    let kind = if kind.and_then(Value::as_str) == Some("MetaAnime") {
        MetaKind::Anime
    } else {
        MetaKind::Video
    };
    let mut meta = MetaInfo::new(kind, "", None, false);
    let mut fields = serde_json::to_value(&meta)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let mut explicit = meta.explicit_episodes().map(<[i64]>::to_vec);
    let invalid = |key: &str| TransferError::invalid(format!("整理持久快照元数据字段 {key} 无效"));
    let rebuild = |fields: &JsonMap| -> TransferResult<MetaInfo> {
        serde_json::from_value(Value::Object(fields.clone()))
            .map_err(|error| TransferError::invalid(format!("整理持久快照元数据无效: {error}")))
    };
    for (key, value) in payload {
        let key = key.as_str();
        if META_READONLY.contains(&key) || key == "kind" {
            continue;
        }
        match key {
            "name" => {
                let mut current = rebuild(&fields)?;
                current.set_name(value.as_str().ok_or_else(|| invalid(key))?);
                fields = serde_json::to_value(&current)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
            }
            "type" => {
                let media_type = match value {
                    Value::String(text) => MediaType::from_zh(text).ok_or_else(|| {
                        TransferError::invalid(format!("'{text}' is not a valid MediaType"))
                    })?,
                    Value::Null => MediaType::default(),
                    _ => return Err(invalid(key)),
                };
                fields.insert(
                    "type".into(),
                    serde_json::to_value(media_type).unwrap_or(Value::Null),
                );
            }
            "media_source" => {
                let source = value.as_str().and_then(|text| {
                    serde_json::from_value::<mp_meta::MediaSource>(Value::String(text.to_owned()))
                        .ok()
                });
                fields.insert(
                    "media_source".into(),
                    source.map_or(Value::Null, |s| Value::String(s.as_str().to_owned())),
                );
            }
            "_explicit_episodes" => {
                explicit = match value {
                    Value::Null => None,
                    Value::Array(items) => Some(
                        items
                            .iter()
                            .map(|item| item.as_i64().ok_or_else(|| invalid(key)))
                            .collect::<TransferResult<Vec<_>>>()?,
                    ),
                    _ => return Err(invalid(key)),
                };
            }
            "year" => {
                let year = match value {
                    Value::Null => Value::Null,
                    Value::String(_) => value.clone(),
                    Value::Number(number) => Value::String(number.to_string()),
                    _ => return Err(invalid(key)),
                };
                fields.insert("year".into(), year);
            }
            "total_season" | "total_episode" => {
                fields.insert(key.to_owned(), Value::from(value.as_i64().unwrap_or(0)));
            }
            "apply_words" => {
                fields.insert(
                    key.to_owned(),
                    if value.is_null() {
                        Value::Array(Vec::new())
                    } else {
                        value.clone()
                    },
                );
            }
            "isfile" => {
                fields.insert(
                    key.to_owned(),
                    Value::Bool(crate::codec::truthy(Some(value))),
                );
            }
            "title" => {
                fields.insert(
                    key.to_owned(),
                    if value.is_null() {
                        Value::String(String::new())
                    } else {
                        value.clone()
                    },
                );
            }
            _ if fields.contains_key(key) => {
                fields.insert(key.to_owned(), value.clone());
            }
            _ => {}
        }
    }
    meta = rebuild(&fields)?;
    meta.set_explicit_episodes(explicit);
    Ok(meta)
}

/// `to_jsonable_python(mediainfo)`：数据类声明字段（插件扩展属性不在其中），分类结果为完整模型形式。
#[must_use]
pub fn media_jsonable(media: &MediaInfo) -> JsonMap {
    let declared = MediaInfo::new();
    let mut out = Map::new();
    for key in declared.fields().keys() {
        let value = media.get(key).cloned().unwrap_or(Value::Null);
        out.insert(key.clone(), dump_classification(key, value));
    }
    out
}

/// `mediainfo.to_dict()`（分类结果为完整模型形式）。
#[must_use]
pub fn media_to_dict(media: &MediaInfo) -> JsonMap {
    media
        .to_dict()
        .into_iter()
        .map(|(key, value)| {
            let value = dump_classification(&key, value);
            (key, value)
        })
        .collect()
}

fn dump_classification(key: &str, value: Value) -> Value {
    match (key, value) {
        ("classification", Value::Object(result)) => classification_result_dump(&result),
        (_, value) => value,
    }
}

/// `__restore_mediainfo_snapshot`：从持久快照恢复媒体信息，不访问任何在线数据源。
pub fn restore_media(payload: Option<&JsonMap>) -> TransferResult<MediaInfo> {
    let Some(payload) = payload.filter(|map| !map.is_empty()) else {
        return Err(TransferError::planning_state(
            "整理持久快照缺少已识别媒体信息",
        ));
    };
    MediaInfo::from_dict(payload).map_err(|error| TransferError::invalid(error.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn directory_dump_fills_defaults() {
        let payload = json!({"name": "库", "renaming": 1, "priority": "3"});
        let dumped = directory_dump(payload.as_object().unwrap()).unwrap();
        assert_eq!(dumped["priority"], json!(3));
        assert_eq!(dumped["renaming"], json!(true));
        assert_eq!(dumped["monitor_mode"], json!("fast"));
        assert_eq!(dumped["notify"], json!(true));
        assert_eq!(dumped.len(), 20);
        let bad = json!({"name": 3});
        assert!(directory_dump(bad.as_object().unwrap()).is_err());
    }

    #[test]
    fn fileitem_round_trip_keeps_nanoseconds() {
        let payload = json!({
            "storage": "local", "path": "/a/b.mkv", "type": "file", "name": "b.mkv",
            "modify_time": 1, "modify_time_ns": "1700000000000000000", "fileid": "1:2",
        });
        let item = fileitem_from_payload(payload.as_object().unwrap()).unwrap();
        let dumped = fileitem_payload(&item).unwrap();
        assert_eq!(dumped["modify_time_ns"], json!("1700000000000000000"));
        assert_eq!(dumped["modify_time"], json!(1.0));
        assert_eq!(dumped["children"], json!([]));
    }

    #[test]
    fn restore_meta_applies_name_setter_in_order() {
        let payload = json!({
            "cn_name": "混合A", "en_name": "Show", "type": "电视剧", "begin_episode": 2,
            "name": "Show", "season_episode": "ignored", "_explicit_episodes": [2, 4],
        });
        let meta = restore_meta(payload.as_object(), Some(&json!("MetaAnime"))).unwrap();
        assert_eq!(meta.kind, MetaKind::Anime);
        assert_eq!(meta.cn_name, None);
        assert_eq!(meta.en_name.as_deref(), Some("Show"));
        assert_eq!(meta.media_type, MediaType::Tv);
        assert_eq!(meta.episode_list(), vec![2, 4]);
        assert_eq!(
            restore_meta(None, None).unwrap_err().to_string(),
            "整理持久快照缺少已解析元数据"
        );
        let bad = json!({"type": "动画"});
        assert_eq!(
            restore_meta(bad.as_object(), None).unwrap_err().to_string(),
            "'动画' is not a valid MediaType"
        );
    }
}
