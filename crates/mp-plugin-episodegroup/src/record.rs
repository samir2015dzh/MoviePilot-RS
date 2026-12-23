//! 待处理数据：每部剧一条，键是 `tmdb:<编号>`，内容是剧集组与媒体信息，与原插件相同。
//!
//! 另外多存两项，原插件会忽略它们：[`IMAGES`] 记着传过哪张分集图，[`CHOSEN`] 记着手动选过的剧集组。

use mp_downloader::pyfmt::{py_str, truthy};
use mp_recognize::identity::{TMDB, normalize_source, resolve_explicit, resolve_values};
use serde_json::{Map, Value, json};

/// 剧集组列表。
pub const GROUPS: &str = "episode_groups";
/// 媒体信息。
pub const MEDIA: &str = "mediainfo_dict";
/// 传过的分集图：服务器名 → 条目编号 → [`crate::image::Placed`]。
pub const IMAGES: &str = "image_state";
/// 手动选过的剧集组。
pub const CHOSEN: &str = "selected_group";

/// 各来源自己的编号，只留统一的媒体身份。
const LEGACY_IDS: [&str; 8] = [
    "tmdb_id",
    "douban_id",
    "bangumi_id",
    "anilist_id",
    "imdb_id",
    "tvdb_id",
    "tvdb_slug",
    "anidb_id",
];

/// 要处理的剧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// TMDB 编号。
    pub id: String,
    /// 剧名。
    pub title: String,
    /// 年份，没有时为空串。
    pub year: String,
}

impl Media {
    /// 从媒体信息读出；没有剧名时为空串。
    #[must_use]
    pub fn new(id: &str, fields: &Map<String, Value>) -> Self {
        let text = |key: &str| {
            let value = fields.get(key).filter(|value| truthy(value));
            value.map(py_str).unwrap_or_default()
        };
        Self {
            id: id.to_owned(),
            title: text("title"),
            year: text("year"),
        }
    }

    /// 数据键。
    #[must_use]
    pub fn key(&self) -> String {
        media_key(&self.id)
    }

    /// 日志里的名称。
    #[must_use]
    pub fn name(&self) -> String {
        if self.year.is_empty() {
            self.title.clone()
        } else {
            format!("{} ({})", self.title, self.year)
        }
    }
}

/// 数据键（Python `build_media_key`，这里只有 TMDB）。
#[must_use]
pub fn media_key(id: &str) -> String {
    format!("tmdb:{id}")
}

/// 剧集组的编号；没有编号的不能用。
#[must_use]
pub fn group_id(group: &Value) -> Option<String> {
    group.get("id").filter(|id| truthy(id)).map(py_str)
}

/// 媒体信息的 TMDB 编号；来源不是 TMDB 时为 `None`。
#[must_use]
pub fn tmdb_id(fields: &Map<String, Value>) -> Option<String> {
    let found = resolve_values(fields.get("media_source"), fields.get("media_id"));
    tmdb_only(found)
}

fn tmdb_only(found: Option<(String, String)>) -> Option<String> {
    found.filter(|(source, _)| source == TMDB).map(|(_, id)| id)
}

/// 只留统一的媒体身份（Python `__sanitize_mediainfo_dict`）。
#[must_use]
pub fn sanitize(fields: &Map<String, Value>, id: &str) -> Map<String, Value> {
    let mut kept = fields.clone();
    kept.retain(|key, _| !LEGACY_IDS.contains(&key.as_str()));
    kept.insert("media_source".into(), TMDB.into());
    kept.insert("media_id".into(), id.into());
    kept
}

/// 一条数据的内容；旧数据可能是一段 JSON 文字。
#[must_use]
pub fn decode(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(record) => Some(record.clone()),
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => None,
    }
}

/// 旧数据按统一的媒体身份改写（Python `__migrate_media_identity_data`）；不用改或认不出时为 `None`。
#[must_use]
pub fn migrate(key: &str, value: &Value) -> Option<(String, Value)> {
    let mut record = decode(value)?;
    let fields = record.get(MEDIA)?.as_object()?;
    let own = resolve_values(fields.get("media_source"), fields.get("media_id"));
    let from_key = || {
        let (source, id) = key.split_once(':')?;
        resolve_explicit(Some(source), Some(id))
    };
    let old = |id: Option<&Value>| resolve_values(Some(&json!(TMDB)), id);
    let bare = || {
        let id = (!key.contains(':')).then(|| json!(key));
        old(id.as_ref())
    };
    let id = own
        .or_else(from_key)
        .or_else(|| old(fields.get("tmdb_id")))
        .or_else(bare);
    let id = tmdb_only(id)?;
    let fields = sanitize(fields, &id);
    record.insert(MEDIA.into(), fields.into());
    let (new_key, record) = (media_key(&id), Value::Object(record));
    // 只是存成了文字、内容不用改的，原插件也不重写。
    let same = decode(value).is_some_and(|old| Value::Object(old) == record);
    (new_key != key || !same).then_some((new_key, record))
}

/// 接口参数里的媒体来源与编号；不是 TMDB 时为 `None`。
#[must_use]
pub fn requested_id(source: &str, id: &str) -> Option<String> {
    let source = normalize_source(source);
    tmdb_only(resolve_explicit(source.as_deref(), Some(id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_records_get_the_unified_identity() {
        let old = json!({"episode_groups": [], "mediainfo_dict": {"title": "甲", "tmdb_id": 12, "imdb_id": "tt1"}});
        let new = json!({"episode_groups": [], "mediainfo_dict": {"title": "甲", "media_source": "themoviedb", "media_id": "12"}});
        let moved = Some(("tmdb:12".to_owned(), new.clone()));
        assert_eq!(migrate("12", &old), moved);
        assert_eq!(migrate("12", &json!(old.to_string())), moved);
        assert_eq!(migrate("tmdb:12", &old), moved);
        assert_eq!(migrate("tmdb:12", &new), None);
        assert_eq!(migrate("tmdb:12", &json!(new.to_string())), None);
        // 键里的编号
        let nameless = json!({"mediainfo_dict": {"title": "甲"}});
        assert_eq!(
            migrate("34", &nameless).map(|(key, _)| key),
            Some("tmdb:34".into())
        );
        assert_eq!(
            migrate("themoviedb:34", &nameless).map(|(key, _)| key),
            Some("tmdb:34".into())
        );
        // 别的来源与认不出的不动
        let other =
            json!({"mediainfo_dict": {"media_source": "douban", "media_id": "5", "tmdb_id": 12}});
        for value in [
            other,
            json!({}),
            json!([]),
            json!("坏的"),
            json!({"mediainfo_dict": 1}),
        ] {
            assert_eq!(migrate("12", &value), None, "{value}");
        }
    }
}
