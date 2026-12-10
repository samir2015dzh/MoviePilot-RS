//! 媒体身份的规范化（Python `app/schemas/media.py` 的 `normalize_media_source`、
//! `resolve_media_identity` 与 `app/schemas/types.py` 的 `media_type_to_agent`）。
//!
//! 来源用规范字符串表示：内置来源（`themoviedb`、`douban`、`bangumi`、`anilist`、`imdb`、`tvdb`，
//! `tmdb` 是 `themoviedb` 的别名）与插件扩展来源（`^[a-z][a-z0-9._-]{0,63}$`，Python 的动态枚举成员）。

use std::sync::LazyLock;

use mp_media::text::{py_str, truthy};
use mp_meta::{MediaSource, MediaType};
use regex::Regex;
use serde_json::Value;

/// TMDB 来源的规范值。
pub const TMDB: &str = "themoviedb";
/// 豆瓣来源的规范值。
pub const DOUBAN: &str = "douban";

static SOURCE_IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9._-]{0,63}$").expect("来源标识正则"));

/// Python `str.strip()`。
#[must_use]
pub fn py_strip(text: &str) -> &str {
    mp_config::py_strip(text)
}

/// `normalize_media_source(str)`：空串为 `None`；去空白并转小写后匹配内置别名，否则按插件来源标识校验。
#[must_use]
pub fn normalize_source(source: &str) -> Option<String> {
    if source.is_empty() {
        return None;
    }
    let normalized = py_strip(source).to_lowercase();
    match normalized.as_str() {
        "tmdb" | "themoviedb" => Some(TMDB.to_owned()),
        "douban" | "bangumi" | "anilist" | "imdb" | "tvdb" => Some(normalized),
        _ if SOURCE_IDENTIFIER.is_match(&normalized) => Some(normalized),
        _ => None,
    }
}

/// `normalize_media_source(value)`：任意 JSON 值（假值为 `None`，其余取 `str(value)`）。
#[must_use]
pub fn normalize_source_value(value: Option<&Value>) -> Option<String> {
    if !truthy(value) {
        return None;
    }
    normalize_source(&py_str(value?))
}

/// 规范来源对应的内置 [`MediaSource`]（插件来源为 `None`）。
#[must_use]
pub fn builtin_source(source: &str) -> Option<MediaSource> {
    MediaSource::normalize(source)
}

/// 规范化原生标识：`str(value).strip()`，空串与 `"0"` 无效。
fn normalize_id(media_id: &str) -> Option<String> {
    let id = py_strip(media_id);
    (!id.is_empty() && id != "0").then(|| id.to_owned())
}

/// `resolve_media_identity(media_source=..., media_id=...)`：显式字段，任一无效时为空身份。
#[must_use]
pub fn resolve_explicit(source: Option<&str>, media_id: Option<&str>) -> Option<(String, String)> {
    let source = normalize_source(source.unwrap_or_default())?;
    let media_id = normalize_id(media_id?)?;
    Some((source, media_id))
}

/// `resolve_media_identity(media=obj)`：对象上的 `media_source` 与 `media_id`（JSON 值）。
#[must_use]
pub fn resolve_values(
    source: Option<&Value>,
    media_id: Option<&Value>,
) -> Option<(String, String)> {
    let source = normalize_source_value(source)?;
    let media_id = match media_id {
        None | Some(Value::Null) => return None,
        Some(value) => normalize_id(&py_str(value))?,
    };
    Some((source, media_id))
}

/// `resolve_media_identity(media=meta)`：元数据上的身份。
#[must_use]
pub fn resolve_meta(meta: Option<&mp_meta::MetaInfo>) -> Option<(String, String)> {
    let meta = meta?;
    let source = normalize_source(meta.media_source?.as_str())?;
    let media_id = normalize_id(meta.media_id.as_deref()?)?;
    Some((source, media_id))
}

/// `MediaType.to_agent()`：电影 `movie`、电视剧 `tv`，其余为 `None`。
#[must_use]
pub fn type_to_agent(media_type: MediaType) -> Option<&'static str> {
    match media_type {
        MediaType::Movie => Some("movie"),
        MediaType::Tv => Some("tv"),
        _ => None,
    }
}

/// `MediaType.from_agent(key)`：`movie`/`tv`（去空白、不区分大小写）。
#[must_use]
pub fn type_from_agent(key: &str) -> Option<MediaType> {
    match py_strip(key).to_lowercase().as_str() {
        "movie" => Some(MediaType::Movie),
        "tv" => Some(MediaType::Tv),
        _ => None,
    }
}

/// `MoviePilotServerHelper._normalize_media_type`：统一为 `movie`/`tv`，兼容中文枚举值与 agent 键。
#[must_use]
pub fn normalize_agent_type(value: Option<&Value>) -> Option<&'static str> {
    let text = value?.as_str()?;
    type_from_agent(text)
        .or_else(|| MediaType::from_zh(text))
        .and_then(type_to_agent)
}

/// `str.isdigit()` 的 ASCII 近似：非空且全为 ASCII 数字。
#[must_use]
pub fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sources() {
        assert_eq!(normalize_source(" TMDB ").as_deref(), Some(TMDB));
        assert_eq!(normalize_source("Douban").as_deref(), Some(DOUBAN));
        assert_eq!(
            normalize_source("my.plugin-1").as_deref(),
            Some("my.plugin-1")
        );
        assert_eq!(normalize_source("1abc"), None);
        assert_eq!(normalize_source(""), None);
        assert_eq!(normalize_source_value(Some(&json!(0))), None);
        assert_eq!(
            resolve_explicit(Some("tmdb"), Some(" 550 ")),
            Some((TMDB.to_owned(), "550".to_owned()))
        );
        assert_eq!(resolve_explicit(Some("tmdb"), Some("0")), None);
        assert_eq!(resolve_explicit(None, Some("1")), None);
        assert_eq!(
            resolve_values(Some(&json!("bangumi")), Some(&json!(1234))),
            Some(("bangumi".to_owned(), "1234".to_owned()))
        );
    }

    #[test]
    fn agent_types() {
        assert_eq!(normalize_agent_type(Some(&json!("电影"))), Some("movie"));
        assert_eq!(normalize_agent_type(Some(&json!(" TV "))), Some("tv"));
        assert_eq!(normalize_agent_type(Some(&json!("系列"))), None);
        assert_eq!(normalize_agent_type(Some(&json!(1))), None);
    }
}
