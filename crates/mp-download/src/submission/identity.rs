//! 非 TMDB 下载身份转 TMDB（Python `app/chain/download/submission.py` 的
//! `convert_download_identity_to_tmdb` 及其季号、核验与外链回填规则）。
//!
//! 跨来源投影本身（`MediaChain.convert_media_identity`：共享映射、豆瓣详情名称匹配、IMDb 外部标识匹配与
//! 插件转换事件）经 [`IdentityConverter::convert_media_identity`] 注入；Rust 尚未移植投影实现时由宿主返回
//! `Ok(None)`，转换不生效、保留原身份（与 Python 投影失败时相同）。

use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{self, TMDB};
use serde_json::{Map, Value};
use tracing::{info, warn};

use super::BoxFuture;
use super::context::media_title_year;

/// 转换前可无损回填到 TMDB 媒体对象的非主来源外链字段。
const AUXILIARY_EXTERNAL_ID_FIELDS: [&str; 5] = [
    "douban_id",
    "bangumi_id",
    "anilist_id",
    "imdb_id",
    "tvdb_id",
];

/// 身份转换用到的识别端口（Python 传入的 `MediaChain`）。
pub trait IdentityConverter: Send + Sync {
    /// `convert_media_identity(target_source, media_source, media_id, mtype=..., season=...)`：跨来源投影，
    /// 返回目标来源的原始详情；无法投影为 `Ok(None)`，异常为 `Err`。
    fn convert_media_identity<'a>(
        &'a self,
        target_source: &'a str,
        media_source: &'a str,
        media_id: &'a str,
        mtype: Option<MediaType>,
        season: Option<i64>,
    ) -> BoxFuture<'a, Result<Option<Map<String, Value>>, String>>;

    /// `recognize_media(meta=..., mtype=..., media_source=..., media_id=..., episode_group=...)`；
    /// 元数据可能被识别模块改写（与 Python 一样作用在转换候选上）。
    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;
}

/// 转换结果：候选元数据、完整 TMDB 媒体与原来源追溯。
#[derive(Debug, Clone, PartialEq)]
pub struct ConvertedIdentity {
    /// 补齐缺失季号后的候选元数据。
    pub meta: MetaInfo,
    /// 通过核验的 TMDB 媒体。
    pub media: MediaInfo,
    /// `{"media_source": 原来源, "media_id": 原标识}`。
    pub origin_media: Map<String, Value>,
}

/// `_valid_season_number`：非负整数季号（排除布尔值与负数）。
#[must_use]
pub fn valid_season_number(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64().filter(|v| *v >= 0),
        _ => None,
    }
}

fn valid_season(value: Option<i64>) -> Option<i64> {
    value.filter(|v| *v >= 0)
}

/// `explicit_meta_seasons`：显式解析出的季号列表（只有集号时回填的第 1 季不算）。
#[must_use]
pub fn explicit_meta_seasons(meta: &MetaInfo) -> Vec<i64> {
    let Some(begin) = valid_season(meta.begin_season) else {
        return Vec::new();
    };
    if let Some(end) = valid_season(meta.end_season)
        && end >= begin
    {
        return (begin..=end).collect();
    }
    if begin == 1 && meta.total_season == 0 {
        return Vec::new();
    }
    vec![begin]
}

/// `_extract_source_media_season`：从非 TMDB 媒体对象提取季号（直接季号，否则解析标题）。
fn extract_source_media_season(
    source_media: Option<&MediaInfo>,
    options: &mp_meta::ParseOptions,
) -> Option<i64> {
    let media = source_media?;
    if let Some(season) = valid_season_number(media.season()) {
        return Some(season);
    }
    let title = match media.title() {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return None,
    };
    valid_season(mp_meta::parse_metainfo(&title, None, None, options).begin_season)
}

/// `_resolve_conversion_query_season`：传给跨来源投影的季号。
fn resolve_conversion_query_season(
    meta: &MetaInfo,
    media_source: &str,
    source_media: Option<&MediaInfo>,
    expected: Option<MediaType>,
    options: &mp_meta::ParseOptions,
) -> Option<i64> {
    if expected == Some(MediaType::Movie) {
        return None;
    }
    let explicit = explicit_meta_seasons(meta);
    let single = if explicit.len() == 1 {
        Some(explicit[0])
    } else {
        None
    };
    if let Some(media) = source_media {
        if single.is_some() {
            return single;
        }
        if explicit.is_empty() {
            return extract_source_media_season(source_media, options);
        }
        return valid_season_number(media.season());
    }
    if media_source == "imdb" {
        return if meta.media_type == MediaType::Tv {
            single
        } else {
            None
        };
    }
    single
}

/// `_parse_tmdb_media_type`：投影结果的 `media_type`（`movie`/`tv`，或中文枚举值）。
fn parse_tmdb_media_type(raw: Option<&Value>) -> Option<MediaType> {
    let text = match raw {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    identity::type_from_agent(text)
        .or_else(|| MediaType::from_zh(text))
        .filter(|kind| matches!(kind, MediaType::Movie | MediaType::Tv))
}

fn season_key(key: &str) -> Option<i64> {
    identity::is_ascii_digits(key)
        .then(|| key.parse().ok())
        .flatten()
}

/// `available_tmdb_seasons`：识别结果（或投影原始详情）列出的合法季号。
#[must_use]
pub fn available_tmdb_seasons(
    converted: &MediaInfo,
    tmdbinfo: Option<&Map<String, Value>>,
) -> std::collections::BTreeSet<i64> {
    let mut seasons = std::collections::BTreeSet::new();
    if let Some(Value::Object(map)) = converted.get("seasons") {
        seasons.extend(map.keys().filter_map(|key| season_key(key)));
    }
    if let Some(Value::Array(items)) = converted.get("season_info") {
        for item in items {
            if let Some(season) = valid_season_number(item.get("season_number")) {
                seasons.insert(season);
            }
        }
    }
    if !seasons.is_empty() || tmdbinfo.is_none_or(Map::is_empty) {
        return seasons;
    }
    let Some(Value::Array(raw)) = tmdbinfo.and_then(|info| info.get("seasons")) else {
        return seasons;
    };
    for item in raw {
        if let Some(season) = valid_season_number(item.get("season_number")) {
            seasons.insert(season);
        }
    }
    seasons
}

/// `_preserve_origin_media_fields`：在 TMDB 媒体上回填缺失的原来源外链标识。
fn preserve_origin_media_fields(
    converted: &mut MediaInfo,
    origin_source: &str,
    origin_id: &str,
    source_media: Option<&MediaInfo>,
) {
    let target = match origin_source {
        "douban" => Some(("douban_id", false)),
        "bangumi" => Some(("bangumi_id", true)),
        "anilist" => Some(("anilist_id", true)),
        "imdb" => Some(("imdb_id", false)),
        "tvdb" => Some(("tvdb_id", true)),
        _ => None,
    };
    if let Some((field, numeric)) = target
        && !mp_media::text::truthy(converted.get(field))
    {
        if numeric {
            if identity::is_ascii_digits(origin_id)
                && let Ok(number) = origin_id.parse::<i64>()
            {
                converted.set(field, Value::from(number));
            }
        } else {
            converted.set(field, Value::from(origin_id));
        }
    }
    let Some(source) = source_media else {
        return;
    };
    for field in AUXILIARY_EXTERNAL_ID_FIELDS {
        if !mp_media::text::truthy(converted.get(field))
            && let Some(value) = source.get(field)
            && mp_media::text::truthy(Some(value))
        {
            converted.set(field, value.clone());
        }
    }
}

/// `convert_download_identity_to_tmdb` 的可选约束。
#[derive(Debug, Clone, Copy, Default)]
pub struct ConvertOptions<'a> {
    /// 已知的原媒体对象（无媒体上下文的入口为 `None`）。
    pub source_media: Option<&'a MediaInfo>,
    /// 显式影视类型约束。
    pub mtype: Option<MediaType>,
    /// 显式剧集组。
    pub episode_group: Option<&'a str>,
}

fn media_type_label(kind: Option<MediaType>) -> String {
    kind.map_or_else(|| "None".to_owned(), |k| k.as_str().to_owned())
}

/// `convert_download_identity_to_tmdb`：把非 TMDB 影视下载目标转换为完整 TMDB 主身份。
///
/// 只有命中有效 TMDB 映射、二次完整识别成功且通过类型、电视剧季号与剧集组核验时才生效；否则返回 `None`，
/// 传入的元数据与媒体不受影响。
#[allow(clippy::too_many_lines, reason = "按 Python 步骤顺序逐项核验")]
pub async fn convert_download_identity_to_tmdb(
    converter: &dyn IdentityConverter,
    meta: &MetaInfo,
    media_source: &str,
    media_id: &str,
    options: ConvertOptions<'_>,
    parse_options: &mp_meta::ParseOptions,
) -> Option<ConvertedIdentity> {
    let (source, id) = identity::resolve_explicit(Some(media_source), Some(media_id))?;
    if source == TMDB {
        return None;
    }
    let source_type = options
        .source_media
        .and_then(MediaInfo::media_type)
        .filter(|kind| matches!(kind, MediaType::Movie | MediaType::Tv));
    let expected = options.mtype.or(source_type);
    if options.source_media.is_some() && !matches!(expected, Some(MediaType::Movie | MediaType::Tv))
    {
        return None;
    }
    let episode_group = options
        .episode_group
        .filter(|g| !g.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            options
                .source_media
                .and_then(|media| match media.get("episode_group") {
                    Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                })
        })
        .or_else(|| meta.episode_group.clone().filter(|g| !g.is_empty()));
    let query_season = resolve_conversion_query_season(
        meta,
        &source,
        options.source_media,
        expected,
        parse_options,
    );
    // _project_tmdb_payload
    let tmdbinfo = match converter
        .convert_media_identity(TMDB, &source, &id, expected, query_season)
        .await
    {
        Ok(Some(info)) => info,
        Ok(None) => {
            warn!("手动下载未能将 {source}:{id} 映射到 TMDB 主身份，保留原身份");
            return None;
        }
        Err(error) => {
            warn!("手动下载将 {source}:{id} 转换为 TMDB 主身份失败，保留原身份：{error}");
            return None;
        }
    };
    let tmdb_id = match tmdbinfo.get("id") {
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            warn!("手动下载转换 {source}:{id} 未返回有效 TMDB ID，保留原身份");
            return None;
        }
    };
    let tmdb_type = parse_tmdb_media_type(tmdbinfo.get("media_type"));
    if let (Some(expected), Some(actual)) = (expected, tmdb_type)
        && expected != actual
    {
        warn!(
            "手动下载转换 {source}:{id} 类型冲突（原：{}，映射：{}），保留原身份",
            expected.as_str(),
            actual.as_str()
        );
        return None;
    }
    let target_type = expected.or(tmdb_type);
    let mut candidate = meta.clone();
    if target_type == Some(MediaType::Tv) && explicit_meta_seasons(&candidate).is_empty() {
        let fallback = valid_season_number(tmdbinfo.get("season"))
            .or_else(|| extract_source_media_season(options.source_media, parse_options));
        if let Some(season) = fallback {
            candidate.begin_season = Some(season);
            if candidate.total_season == 0 {
                candidate.total_season = 1;
            }
        }
    }
    let recognized = match converter
        .recognize_media(
            &mut candidate,
            target_type,
            TMDB,
            &tmdb_id,
            episode_group.as_deref(),
        )
        .await
    {
        Ok(media) => media,
        Err(error) => {
            warn!("手动下载识别转换后的 TMDB {tmdb_id} 失败，保留原身份 {source}:{id}：{error}");
            return None;
        }
    };
    // _validate_converted_tmdb_media
    let Some(mut tmdb_media) = recognized else {
        warn!("手动下载未能识别转换后的 TMDB {tmdb_id}，保留原身份 {source}:{id}");
        return None;
    };
    if tmdb_media.identity() != Some((TMDB.to_owned(), tmdb_id.clone())) {
        warn!("手动下载识别结果与目标 TMDB {tmdb_id} 不一致，保留原身份 {source}:{id}");
        return None;
    }
    if let Some(expected) = expected
        && tmdb_media.media_type() != Some(expected)
    {
        warn!(
            "手动下载转换后的 TMDB {tmdb_id} 类型（{}）与原目标（{}）冲突，保留原身份 {source}:{id}",
            media_type_label(tmdb_media.media_type()),
            expected.as_str()
        );
        return None;
    }
    if tmdb_media.media_type() == Some(MediaType::Tv) {
        if let Some(group) = episode_group.as_deref() {
            let applied = match tmdb_media.get("episode_group") {
                Some(Value::String(s)) => s.as_str() == group,
                _ => false,
            };
            if !applied {
                warn!(
                    "手动下载转换后的 TMDB {tmdb_id} 未能应用剧集组 {group}，保留原身份 {source}:{id}"
                );
                return None;
            }
        }
        let requested = explicit_meta_seasons(&candidate);
        let available = available_tmdb_seasons(&tmdb_media, Some(&tmdbinfo));
        if !available.is_empty() && !requested.is_empty() {
            let missing: Vec<i64> = requested
                .iter()
                .copied()
                .filter(|season| !available.contains(season))
                .collect();
            if !missing.is_empty() {
                warn!(
                    "手动下载转换后的 TMDB {tmdb_id} 季列表未包含目标季 {missing:?}，保留原身份 {source}:{id}"
                );
                return None;
            }
        }
    }
    preserve_origin_media_fields(&mut tmdb_media, &source, &id, options.source_media);
    let mut origin = Map::new();
    origin.insert("media_source".into(), Value::String(source.clone()));
    origin.insert("media_id".into(), Value::String(id.clone()));
    info!(
        "手动下载主身份已由 {source}:{id} 转换为 TMDB {tmdb_id}：{}",
        media_title_year(&tmdb_media)
    );
    Some(ConvertedIdentity {
        meta: candidate,
        media: tmdb_media,
        origin_media: origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_seasons_ignore_default_first_season() {
        let mut meta = MetaInfo::default();
        assert!(explicit_meta_seasons(&meta).is_empty());
        meta.begin_season = Some(1);
        assert!(explicit_meta_seasons(&meta).is_empty());
        meta.total_season = 1;
        assert_eq!(explicit_meta_seasons(&meta), [1]);
        meta.begin_season = Some(2);
        meta.end_season = Some(4);
        assert_eq!(explicit_meta_seasons(&meta), [2, 3, 4]);
        meta.end_season = Some(1);
        assert_eq!(explicit_meta_seasons(&meta), [2]);
    }
}
