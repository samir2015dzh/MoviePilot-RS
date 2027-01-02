//! 媒体身份：`MediaServerIdentityHelper`（`app/application/mediaserver.py`）与
//! `resolve_media_identity`（`app/schemas/media.py`）。

use mp_config::py_strip;
use serde_json::Value;

use crate::model::{MediaServerItem, MediaSource};
use crate::pyval::{PyResult, py_str};

/// 按固定优先级读取的 `ProviderIds` 键。
const PROVIDER_KEYS: [(MediaSource, &[&str]); 6] = [
    (MediaSource::Tmdb, &["Tmdb", "TMDB", "tmdb", "tmdb_id"]),
    (MediaSource::Douban, &["Douban", "douban", "douban_id"]),
    (MediaSource::Bangumi, &["Bangumi", "bangumi", "bangumi_id"]),
    (
        MediaSource::AniList,
        &["AniList", "Anilist", "anilist", "anilist_id"],
    ),
    (MediaSource::Imdb, &["Imdb", "IMDb", "imdb", "imdb_id"]),
    (MediaSource::Tvdb, &["Tvdb", "TVDB", "tvdb", "tvdb_id"]),
];

/// `MediaServerIdentityHelper.from_provider_ids`：按固定优先级选一个身份；值用 `str()` 转文本后去空白。
#[must_use]
pub fn from_provider_ids(provider_ids: &Value) -> (Option<MediaSource>, Option<String>) {
    let Value::Object(map) = provider_ids else {
        return (None, None);
    };
    for (source, keys) in PROVIDER_KEYS {
        for key in keys {
            if let Some(value) = map.get(*key).filter(|v| !v.is_null()) {
                let text = py_str(value);
                let text = py_strip(&text);
                // 有的媒体服务器用 0 占位（官方 aae20747b）。
                if !text.is_empty() && text != "0" {
                    return (Some(source), Some(text.to_owned()));
                }
            }
        }
    }
    (None, None)
}

/// `resolve_media_identity(media_source=..., media_id=...)`：两项都未给出时为空身份；来源无法识别、
/// ID 为空或为 `0` 时也为空身份。
#[must_use]
pub fn resolve_identity(
    media_source: Option<&str>,
    media_id: Option<&str>,
) -> Option<(MediaSource, String)> {
    if media_source.is_none() && media_id.is_none() {
        return None;
    }
    let source = media_source.and_then(MediaSource::normalize)?;
    let id = py_strip(media_id.unwrap_or_default());
    (!id.is_empty() && id != "0").then(|| (source, id.to_owned()))
}

/// `MediaServerIdentityHelper.are_compatible`：两组身份没有可证实的同来源 ID 冲突。
#[must_use]
pub fn are_compatible(
    left_source: Option<&str>,
    left_id: Option<&str>,
    right_source: Option<&str>,
    right_id: Option<&str>,
) -> bool {
    let (Some((ls, lid)), Some((rs, rid))) = (
        resolve_identity(left_source, left_id),
        resolve_identity(right_source, right_id),
    ) else {
        return true;
    };
    ls != rs || lid == rid
}

/// `MediaServerIdentityHelper.is_compatible`：目标与媒体库条目没有明确身份冲突。
#[must_use]
pub fn is_compatible(
    item: &MediaServerItem,
    media_source: Option<&str>,
    media_id: Option<&str>,
) -> bool {
    let item_identity = match (item.media_source, item.media_id.as_deref()) {
        (Some(source), Some(id)) => {
            let id = py_strip(id);
            (!id.is_empty() && id != "0").then(|| (source, id.to_owned()))
        }
        _ => None,
    };
    let Some((ls, lid)) = item_identity else {
        return true;
    };
    are_compatible(Some(ls.as_str()), Some(&lid), media_source, media_id)
}

/// 条目身份成对校验（`OptionalMediaIdentityMixin`）：来源与 ID 必须同时有值，ID 去空白后不能为 `0`。
pub fn validate_pair(
    media_source: Option<MediaSource>,
    media_id: Option<String>,
) -> PyResult<(Option<MediaSource>, Option<String>)> {
    let id = media_id.map(|id| py_strip(&id).to_owned());
    if media_source.is_some() != id.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err(crate::pyval::PyErr::validation(
            "media_source 和 media_id 必须同时提供",
        ));
    }
    if id.as_deref() == Some("0") {
        return Err(crate::pyval::PyErr::validation("media_id 不能为 0"));
    }
    Ok((media_source, id))
}
