//! 资源与目标媒体的身份匹配（Python `app/application/torrent/download.py` 的 `TorrentHelper` 匹配规则）。
//!
//! 先比对显式媒体身份，再按类型、年份、季集范围排除，最后按标题、别名和副标题确认。只靠别名命中、
//! 且只有一侧带年份的剧集要再识别一次（[`requires_identity_disambiguation`] 与 [`same_work_evidence`]）。

use std::collections::{BTreeSet, HashMap, HashSet};

use mp_download::submission::TorrentInfo;
use mp_download::submission::context::{media_text, media_year};
use mp_media::text::{as_int, parse_py_int, prefix_chars, py_str, remove_punctuation, truthy};
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{TMDB, resolve_meta};
use serde_json::Value;

/// 季号到集号列表；空列表表示整季。
pub type SeasonEpisodes = HashMap<i64, Vec<i64>>;

/// 资源在日志中的写法：`站点 - 标题`。
#[must_use]
pub fn label(torrent: &TorrentInfo) -> String {
    format!(
        "{} - {}",
        torrent.site_name().as_deref().unwrap_or("None"),
        torrent.title().as_deref().unwrap_or("None")
    )
}

/// 移除标点与首尾空白并转大写。
#[must_use]
pub fn normalize_upper(value: &str) -> String {
    mp_media::text::py_strip(&remove_punctuation(value).to_uppercase()).to_owned()
}

fn is_english_word(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphabetic())
}

/// `_drop_truncated_tail`：去掉站点截断副标题后留下的最后一段。
///
/// 列表页截断过长的副标题后以 `..` 或 `…` 收尾，最后一段只剩名称前缀，如“约瑟芬·..”去掉标点后恰好等于别名
/// “约瑟芬”，不能作为作品身份依据。
fn drop_truncated_tail(description: &str) -> &str {
    let text = description.trim_end_matches(mp_media::text::is_py_space);
    if !text.ends_with("..") && !text.ends_with('…') {
        return description;
    }
    text.rfind(|c: char| mp_media::text::is_py_space(c) || ['/', '【', '】', '|'].contains(&c))
        .map_or("", |at| {
            let end = at + text[at..].chars().next().map_or(0, char::len_utf8);
            &text[..end]
        })
}

/// 先归一化再排除英文碎片，避免 `Dream!` 等片段绕过单词过滤。
fn fragments(value: &str, separators: &[char]) -> HashSet<String> {
    value
        .split(|c: char| mp_media::text::is_py_space(c) || separators.contains(&c))
        .map(normalize_upper)
        .filter(|part| !part.is_empty() && !is_english_word(part))
        .collect()
}

fn upper_set<S: AsRef<str>>(values: impl IntoIterator<Item = Option<S>>) -> HashSet<String> {
    values
        .into_iter()
        .flatten()
        .map(|value| normalize_upper(value.as_ref()))
        .filter(|value| !value.is_empty())
        .collect()
}

/// 媒体别名（`mediainfo.names` 中的非空项）。
#[must_use]
pub fn media_names(media: &MediaInfo) -> Vec<String> {
    media
        .get("names")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|name| truthy(Some(name)))
        .map(py_str)
        .collect()
}

struct Names {
    titles: HashSet<String>,
    aliases: HashSet<String>,
    meta: HashSet<String>,
}

fn names(media: &MediaInfo, meta: &MetaInfo) -> Names {
    Names {
        titles: upper_set([
            media_text(media, "title"),
            media_text(media, "original_title"),
        ]),
        aliases: upper_set(media_names(media).into_iter().map(Some)),
        meta: upper_set([meta.cn_name.as_deref(), meta.en_name.as_deref()]),
    }
}

/// 非空年份文本。
fn year_of(media: &MediaInfo) -> Option<String> {
    media_year(media).filter(|year| !year.is_empty())
}

fn meta_year(meta: &MetaInfo) -> Option<&str> {
    meta.year.as_deref().filter(|year| !year.is_empty())
}

fn season_years(media: &MediaInfo) -> impl Iterator<Item = (&String, &Value)> {
    media
        .get("season_years")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

fn is_tv(media: &MediaInfo) -> bool {
    media.media_type() == Some(MediaType::Tv)
}

/// 年份是否相符：剧集比对各季年份、资源没有年份时不比较；其余类型允许相差一年，资源必须带年份。
fn year_matched(media: &MediaInfo, meta: &MetaInfo, torrent: &TorrentInfo) -> bool {
    let Some(year) = year_of(media) else {
        return true;
    };
    if is_tv(media) {
        let matched = meta_year(meta)
            .is_none_or(|year| season_years(media).any(|(_, known)| known.as_str() == Some(year)));
        if !matched {
            let years = media.get("season_years").map(Value::to_string);
            tracing::debug!(
                "{} 年份不匹配 {}",
                label(torrent),
                years.unwrap_or_default()
            );
        }
        return matched;
    }
    let matched = meta_year(meta).is_some_and(|actual| {
        actual == year
            || parse_py_int(&year).is_some_and(|year| {
                [year.checked_sub(1), year.checked_add(1)]
                    .into_iter()
                    .flatten()
                    .any(|near| near.to_string() == actual)
            })
    });
    if !matched {
        tracing::debug!("{} 年份不匹配 {year}", label(torrent));
    }
    matched
}

/// 资源是否属于目标媒体。
///
/// 完整名称可以匹配英文标题或别名；拆分出的片段排除英文单词，防止普通单词变成作品身份依据。
/// `season_episodes` 为本次明确请求的季集号，可以扩展默认的季内集数上限，空列表不扩展。
#[must_use]
pub fn match_torrent(
    media: &MediaInfo,
    meta: &MetaInfo,
    torrent: &TorrentInfo,
    season_episodes: Option<&SeasonEpisodes>,
) -> bool {
    let title = media_text(media, "title").unwrap_or_else(|| "None".to_owned());
    let identity = resolve_meta(Some(meta));
    if let Some((source, id)) = &identity
        && identity == media.identity()
    {
        tracing::info!(
            "{title} 通过词表指定媒体身份 {source}:{id} 匹配到资源：{}",
            label(torrent)
        );
        return true;
    }
    let media_type = media.media_type().unwrap_or(MediaType::Unknown);
    if meta.media_type == MediaType::Tv && media_type != MediaType::Tv {
        tracing::debug!(
            "{} 种子标题类型为 {}，不匹配 {}",
            label(torrent),
            meta.media_type.as_str(),
            media_type.as_str()
        );
        return false;
    }
    if torrent.category().as_deref() == Some(MediaType::Tv.as_str()) && media_type != MediaType::Tv
    {
        tracing::debug!(
            "{} 种子在站点中归类为 {}，不匹配 {}",
            label(torrent),
            MediaType::Tv.as_str(),
            media_type.as_str()
        );
        return false;
    }
    if !year_matched(media, meta, torrent)
        || (is_tv(media) && !match_tv_topology(media, meta, torrent, season_episodes))
    {
        return false;
    }
    let names = names(media, meta);
    if !names.meta.is_disjoint(&names.titles) {
        tracing::info!("{title} 通过标题匹配到资源：{}", label(torrent));
        return true;
    }
    if !names.meta.is_disjoint(&names.aliases) {
        tracing::info!("{title} 通过别名或译名匹配到资源：{}", label(torrent));
        return true;
    }
    if let Some(org) = &meta.org_string
        && !fragments(org, &['/', '【', '】', '.', '[', ']', '-']).is_disjoint(&names.titles)
    {
        tracing::info!("{title} 通过标题匹配到资源：{}", label(torrent));
        return true;
    }
    if let Some(description) = torrent.description() {
        let parts = fragments(drop_truncated_tail(&description), &['/', '【', '】', '|']);
        if !parts.is_disjoint(&names.titles) || !parts.is_disjoint(&names.aliases) {
            tracing::info!(
                "{title} 通过副标题匹配到资源：{}，副标题：{description}",
                label(torrent)
            );
            return true;
        }
    }
    tracing::debug!("{} 标题不匹配，识别名称：{:?}", label(torrent), names.meta);
    false
}

fn known_seasons(media: &MediaInfo) -> BTreeSet<i64> {
    let known: BTreeSet<i64> = ["seasons", "season_years"]
        .into_iter()
        .filter_map(|field| media.get(field).and_then(Value::as_object))
        .flat_map(|seasons| seasons.keys())
        .filter_map(|season| parse_py_int(season))
        .collect();
    if !known.is_empty() {
        return known;
    }
    (1..=as_int(media.get("number_of_seasons")).unwrap_or(0)).collect()
}

/// 用目标剧已知的季集范围排除不可能的同名候选。
fn match_tv_topology(
    media: &MediaInfo,
    meta: &MetaInfo,
    torrent: &TorrentInfo,
    season_episodes: Option<&SeasonEpisodes>,
) -> bool {
    let (first, last) = match (meta.begin_season, meta.end_season) {
        (None, _) => return true,
        (Some(season), None) => (season, season),
        (Some(begin), Some(end)) => (begin.min(end), begin.max(end)),
    };
    let known = known_seasons(media);
    if !known.is_empty() && !(first..=last).all(|season| known.contains(&season)) {
        tracing::debug!(
            "{} 季范围 {first}-{last} 超出目标媒体季范围 {known:?}",
            label(torrent)
        );
        return false;
    }
    if first != last {
        return true;
    }
    let requested = season_episodes.and_then(|seasons| seasons.get(&first));
    let limit = tv_episode_limit(
        media,
        first,
        known.len(),
        requested.map_or(&[], Vec::as_slice),
    );
    let actual = meta.episode_list().into_iter().max();
    if let (Some(limit), Some(actual)) = (limit, actual)
        && actual > limit
    {
        tracing::debug!(
            "{} 最大集数 {actual} 超出目标媒体第 {first} 季集数上限 {limit}",
            label(torrent)
        );
        return false;
    }
    true
}

/// 目标季的已知集号上限；媒体源没有提供时为 `None`。明确请求的集号只能扩展上限，不能缩小。
fn tv_episode_limit(
    media: &MediaInfo,
    season: i64,
    known_seasons: usize,
    requested: &[i64],
) -> Option<i64> {
    let limit = media
        .get("seasons")
        .and_then(|seasons| seasons.get(season.to_string()))
        .and_then(Value::as_array)
        .and_then(|episodes| episodes.iter().filter_map(Value::as_i64).max())
        .or_else(|| {
            (known_seasons == 1)
                .then(|| as_int(media.get("number_of_episodes")))
                .flatten()
                .filter(|count| *count > 0)
        })?;
    requested.iter().copied().chain([limit]).max()
}

/// 只靠别名命中的剧集是否要再识别一次：目标和资源只有一侧带年份时才需要。
#[must_use]
pub fn requires_identity_disambiguation(media: &MediaInfo, meta: &MetaInfo) -> bool {
    if !is_tv(media) || year_of(media).is_some() == meta_year(meta).is_some() {
        return false;
    }
    let names = names(media, meta);
    !names.meta.is_disjoint(&names.aliases) && names.meta.is_disjoint(&names.titles)
}

fn short_year(value: &Value) -> String {
    prefix_chars(&py_str(value), 4).to_owned()
}

fn short_media_year(media: &MediaInfo) -> String {
    year_of(media).map_or_else(String::new, |year| prefix_chars(&year, 4).to_owned())
}

fn short_meta_year(meta: &MetaInfo) -> String {
    prefix_chars(meta_year(meta).unwrap_or_default(), 4).to_owned()
}

/// 媒体已知日期能否印证资源标注的年份：优先用资源覆盖的季的首播年份，查不到才用整剧首播年。
fn matches_torrent_year(media: &MediaInfo, meta: &MetaInfo) -> bool {
    let torrent_year = short_meta_year(meta);
    if torrent_year.is_empty() {
        return false;
    }
    let years = media.get("season_years").and_then(Value::as_object);
    let known: Vec<String> = meta
        .season_list()
        .iter()
        .filter_map(|season| years?.get(&season.to_string()))
        .filter(|year| truthy(Some(year)))
        .map(short_year)
        .collect();
    if known.is_empty() {
        short_media_year(media) == torrent_year
    } else {
        known.contains(&torrent_year)
    }
}

/// 缺少年份的别名命中能否按目标作品处理，以及给用户看的依据或拒绝原因。
///
/// TMDB 的电影与电视剧数字 ID 不可跨类型比较。
#[must_use]
pub fn same_work_evidence(
    target: &MediaInfo,
    candidate: &MediaInfo,
    meta: &MetaInfo,
) -> (bool, String) {
    let accept = |reason: &str| (true, reason.to_owned());
    let name = |media: &MediaInfo| media_text(media, "title").unwrap_or_else(|| "None".to_owned());
    let target_identity = target.identity();
    let candidate_identity = candidate.identity();
    let same_type = target.media_type() == candidate.media_type();
    if let Some((source, _)) = &target_identity
        && target_identity == candidate_identity
        && (same_type || source != TMDB)
    {
        return accept("识别结果就是订阅的作品");
    }
    let candidate_year = short_media_year(candidate);
    let torrent_year = short_meta_year(meta);
    let target_year = year_of(target);
    if target_year.is_some() {
        if candidate_year.is_empty() {
            return (
                true,
                format!(
                    "按名字查到的《{}》没有首播日期，不能说明是另一部作品",
                    name(candidate)
                ),
            );
        }
        let known: HashSet<String> = season_years(target)
            .filter(|(_, year)| truthy(Some(year)))
            .map(|(_, year)| short_year(year))
            .chain([short_media_year(target)])
            .collect();
        if known.contains(&candidate_year)
            || (!torrent_year.is_empty() && known.contains(&torrent_year))
        {
            return accept("年份与订阅的作品一致");
        }
    }
    for field in ["tmdb_id", "imdb_id", "tvdb_id", "douban_id", "bangumi_id"] {
        if field == "tmdb_id" && !same_type {
            continue;
        }
        let id = |media: &MediaInfo| media.get(field).filter(|v| truthy(Some(v))).map(py_str);
        if let Some(target_id) = id(target)
            && Some(target_id) == id(candidate)
        {
            return accept("与订阅的作品有相同的媒体编号");
        }
    }
    let known = |media: &MediaInfo, field: &str| truthy(media.get(field));
    let comparable = ["tmdb_id", "imdb_id", "tvdb_id", "douban_id", "bangumi_id"]
        .into_iter()
        .filter(|field| *field != "tmdb_id" || same_type)
        .any(|field| known(target, field) && known(candidate, field));
    if target_year.is_some()
        && torrent_year.is_empty()
        && !comparable
        && let (Some((target_source, _)), Some((candidate_source, _))) =
            (&target_identity, &candidate_identity)
        && target_source != candidate_source
    {
        return accept(
            "资源未标年份且缺少可比较的媒体编号，跨来源首播年份不能证明资源属于另一作品",
        );
    }
    let Some(target_year) = target_year else {
        if matches_torrent_year(target, meta) {
            return accept("资源标注的年份与订阅的作品一致");
        }
        if same_type
            && let (Some(target_identity), Some(candidate_identity)) =
                (&target_identity, &candidate_identity)
            && target_identity.0 == candidate_identity.0
            && matches_torrent_year(candidate, meta)
        {
            return (
                false,
                format!(
                    "按名字查到的《{}》与资源年份（{torrent_year}）一致，与订阅的《{}》媒体编号不同",
                    name(candidate),
                    name(target)
                ),
            );
        }
        return accept("没有找到资源年份吻合且媒体编号不同的作品");
    };
    (
        false,
        format!(
            "按名字查到的是另一部作品《{}》（{candidate_year}），和订阅的《{}》（{target_year}）首播年份不同",
            name(candidate),
            name(target)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::drop_truncated_tail;

    #[test]
    fn truncated_description_tail_is_not_a_title() {
        for (text, expected) in [
            ("别的剧 / 约瑟芬·..", "别的剧 / "),
            ("别的剧/约瑟芬…  ", "别的剧/"),
            ("【别的剧】约瑟芬..", "【别的剧】"),
            ("约瑟芬...", ""),
            ("别的剧 / 约瑟芬", "别的剧 / 约瑟芬"),
            ("第1集.", "第1集."),
        ] {
            assert_eq!(drop_truncated_tail(text), expected, "{text}");
        }
    }
}
