//! 从媒体信息构造分类事实（Python `app/domain/classification/facts.py`）。

use std::sync::LazyLock;

use indexmap::IndexMap;
use mp_recognize::MediaInfo;
use regex::Regex;
use serde_json::{Map, Value};

use crate::model::{Facts, IdentityFacts, MediaFacts};
use crate::pyval::{casefold, enum_text, is_digits, prefix, py_str, py_strip};
use crate::vocabulary::VOCABULARY;

/// 事实构造失败（Python `ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct FactsError(pub String);

/// 扩展事实：来源 → 字段 → 值。
pub type Extensions = IndexMap<String, IndexMap<String, Value>>;

/// `build_classification_facts`：要求媒体具备完整来源身份，类型只能是电影或电视剧。
pub fn build_facts(
    media: &MediaInfo,
    extensions: Option<&Extensions>,
) -> Result<Facts, FactsError> {
    build_facts_from_fields(media.fields(), extensions)
}

/// 对任意媒体字段对象（预览请求的媒体载荷等）构造事实。
pub fn build_facts_from_fields(
    fields: &Map<String, Value>,
    extensions: Option<&Extensions>,
) -> Result<Facts, FactsError> {
    let media_source = enum_text(fields.get("media_source"));
    let media_id = optional_text(fields.get("media_id"));
    let Some(media_id) = media_id.filter(|_| !media_source.is_empty()) else {
        return Err(FactsError(
            "分类事实要求完整的 media_source 与 media_id".into(),
        ));
    };
    let media_type = enum_text(fields.get("type"));
    if media_type != "电影" && media_type != "电视剧" {
        let shown = if media_type.is_empty() {
            fields.get("type").map_or_else(|| "None".into(), py_str)
        } else {
            media_type
        };
        return Err(FactsError(format!("不支持的分类媒体类型：{shown}")));
    }
    let media = MediaFacts {
        media_type,
        title: optional_text(fields.get("title")),
        year: optional_year(fields.get("year")),
        language: optional_text(fields.get("original_language")),
        countries: video_countries(fields),
        genre_keys: genre_keys(fields),
        genre_names: genre_names(fields.get("genres")),
        adult: fields.get("adult").and_then(Value::as_bool),
        runtime: video_runtime(fields),
        content_rating: optional_text(fields.get("content_rating")),
        companies: genre_names(fields.get("production_companies")),
        networks: genre_names(fields.get("networks")),
    };
    Ok(Facts {
        identity: IdentityFacts {
            media_source,
            media_id,
        },
        media,
        extensions: extensions.cloned().unwrap_or_default(),
        field_sources: IndexMap::new(),
    })
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    Some(enum_text(value)).filter(|text| !text.is_empty())
}

fn optional_year(value: Option<&Value>) -> Option<i64> {
    let text = enum_text(value);
    let head = prefix(&text, 4);
    if is_digits(head) {
        head.parse().ok()
    } else {
        None
    }
}

/// `_optional_int`：`None`、空串与布尔值无效，其余按 `int(str(value))`。
fn optional_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Null | Value::Bool(_) => None,
        Value::String(text) if text.is_empty() => None,
        Value::Number(number) => number.as_i64(),
        other => mp_config::parse_py_int(&py_str(other)).and_then(|n| i64::try_from(n).ok()),
    }
}

fn as_items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn item_value<'a>(item: &'a Value, key: &str) -> Option<&'a Value> {
    item.as_object().and_then(|map| map.get(key))
}

fn video_countries(fields: &Map<String, Value>) -> Option<Vec<String>> {
    if let Some(origin) = country_codes(fields.get("origin_country")) {
        return Some(origin);
    }
    let mut countries: Vec<String> = Vec::new();
    for item in as_items(fields.get("production_countries")) {
        let iso = item_value(item, "iso_3166_1").filter(|v| crate::pyval::truthy(v));
        let value = iso.or_else(|| item_value(item, "name"));
        if let Some(text) = country_code(value)
            && !countries.contains(&text)
        {
            countries.push(text);
        }
    }
    Some(countries).filter(|c| !c.is_empty())
}

fn country_codes(value: Option<&Value>) -> Option<Vec<String>> {
    let single;
    let values: &[Value] = match value {
        Some(Value::Array(items)) => items,
        other => {
            single = [other.cloned().unwrap_or(Value::Null)];
            &single
        }
    };
    let mut countries = Vec::new();
    for item in values {
        if let Some(country) = country_code(Some(item)) {
            append_unique(&mut countries, country);
        }
    }
    Some(countries).filter(|c| !c.is_empty())
}

/// `_country_code`：两位 ASCII 字母转大写，其余查别名表，查不到保留原文。
#[must_use]
pub fn country_code(value: Option<&Value>) -> Option<String> {
    let text = optional_text(value)?;
    if text.chars().count() == 2 && text.chars().all(|c| c.is_ascii_alphabetic()) {
        return Some(text.to_ascii_uppercase());
    }
    Some(
        VOCABULARY
            .country_code_aliases
            .get(&normalized_label(&text))
            .cloned()
            .unwrap_or(text),
    )
}

/// `_normalized_label`：casefold 后把空白与 `_&/+-` 连续段归一为单个空格。
#[must_use]
pub fn normalized_label(value: &str) -> String {
    static SEPARATORS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\s_&/+\-]+").expect("合法正则"));
    let folded = casefold(py_strip(value));
    py_strip(&SEPARATORS.replace_all(&folded, " ")).to_owned()
}

fn video_runtime(fields: &Map<String, Value>) -> Option<i64> {
    optional_int(fields.get("runtime")).or_else(|| {
        as_items(fields.get("episode_run_time"))
            .iter()
            .find_map(|value| optional_int(Some(value)))
    })
}

fn genre_keys(fields: &Map<String, Value>) -> Option<Vec<String>> {
    let mut values: Vec<String> = Vec::new();
    for item in optional_string_list(fields.get("classification_genre_keys")).unwrap_or_default() {
        append_unique(&mut values, item);
    }
    for item in as_items(fields.get("genre_ids")) {
        let key = py_str(item);
        if let Some(composite) = VOCABULARY.tmdb_composite_genre_keys.get(&key) {
            for genre_key in composite {
                append_unique(&mut values, genre_key.clone());
            }
        }
        if let Some(genre_key) = VOCABULARY.tmdb_genre_keys.get(&key) {
            append_unique(&mut values, genre_key.clone());
        }
    }
    for name in genre_names(fields.get("genres")).unwrap_or_default() {
        if let Some(key) = VOCABULARY.genre_key_aliases.get(&normalized_label(&name)) {
            append_unique(&mut values, key.clone());
        }
    }
    Some(values).filter(|v| !v.is_empty())
}

/// `_genre_names`：字符串或带 `name` 的对象，去重保序。
fn genre_names(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    let mut names: Vec<String> = Vec::new();
    for item in items {
        let candidate = if item.is_string() {
            Some(item)
        } else {
            item_value(item, "name")
        };
        if let Some(text) = optional_text(candidate)
            && !names.contains(&text)
        {
            names.push(text);
        }
    }
    Some(names).filter(|n| !n.is_empty())
}

fn optional_string_list(value: Option<&Value>) -> Option<Vec<String>> {
    let value = value.filter(|v| !v.is_null())?;
    let single;
    let values: &[Value] = match value {
        Value::Array(items) => items,
        other => {
            single = [other.clone()];
            &single
        }
    };
    let mut output: Vec<String> = Vec::new();
    for item in values {
        if let Some(text) = optional_text(Some(item))
            && !output.contains(&text)
        {
            output.push(text);
        }
    }
    Some(output).filter(|o| !o.is_empty())
}

fn append_unique(values: &mut Vec<String>, value: String) {
    if !value.is_empty() && !values.contains(&value) {
        values.push(value);
    }
}
