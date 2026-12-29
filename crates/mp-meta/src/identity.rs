//! 媒体类型、媒体身份来源与标题显式标签提取（`find_metainfo`）。
//!
//! 对齐 Python `app/domain/metainfo.py::find_metainfo` 与上游
//! `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`find_explicit_metainfo`，
//! 补齐圆括号 TMDB 标签 `(tmdbid=...)` / `(tmdb-...)`、多来源标签优先级及通用标签拒收行为。

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::regex::Regex;

/// 官方版的音乐类型。Rust 版不处理音乐，接管官方版的库后，这类记录和目录一律跳过、原样保留（工单 #120）。
pub const MUSIC_TYPE: &str = "音乐";

/// 媒体识别类型，序列化取值与 Python `MediaType` 中文值一致。
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum MediaType {
    /// 电影。
    #[serde(rename = "电影")]
    Movie,
    /// 电视剧。
    #[serde(rename = "电视剧")]
    Tv,
    /// 合集（Python `MediaType.COLLECTION`，取值 `系列`）。
    #[serde(rename = "系列")]
    Collection,
    /// 未知。
    #[default]
    #[serde(rename = "未知")]
    Unknown,
}

impl MediaType {
    /// 返回与 Python `MediaType.value` 一致的中文名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "电影",
            Self::Tv => "电视剧",
            Self::Collection => "系列",
            Self::Unknown => "未知",
        }
    }

    /// 从中文取值解析媒体类型。
    #[must_use]
    pub fn from_zh(value: &str) -> Option<Self> {
        match value {
            "电影" => Some(Self::Movie),
            "电视剧" => Some(Self::Tv),
            "系列" => Some(Self::Collection),
            "未知" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// 媒体主身份来源，序列化取值与 Python `MediaSource` 一致。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum MediaSource {
    /// TMDB（`themoviedb`）。
    #[serde(rename = "themoviedb")]
    TheMovieDb,
    /// 豆瓣（`douban`）。
    #[serde(rename = "douban")]
    Douban,
    /// Bangumi（`bangumi`）。
    #[serde(rename = "bangumi")]
    Bangumi,
    /// `AniList`（`anilist`）。
    #[serde(rename = "anilist")]
    AniList,
    /// `IMDb`（`imdb`）。
    #[serde(rename = "imdb")]
    Imdb,
    /// `TheTVDB`（`tvdb`）。
    #[serde(rename = "tvdb")]
    Tvdb,
}

impl MediaSource {
    /// 返回与 Python `MediaSource.value` 一致的规范标识字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TheMovieDb => "themoviedb",
            Self::Douban => "douban",
            Self::Bangumi => "bangumi",
            Self::AniList => "anilist",
            Self::Imdb => "imdb",
            Self::Tvdb => "tvdb",
        }
    }

    /// 按 Python `normalize_media_source` 口径规范化内置来源别名（忽略首尾空白与大小写）。
    #[must_use]
    pub fn normalize(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tmdb" | "themoviedb" => Some(Self::TheMovieDb),
            "douban" => Some(Self::Douban),
            "bangumi" => Some(Self::Bangumi),
            "anilist" => Some(Self::AniList),
            "imdb" => Some(Self::Imdb),
            "tvdb" => Some(Self::Tvdb),
            _ => None,
        }
    }
}

/// 标题中提取出的显式媒体标签信息。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExplicitMetaInfo {
    /// 媒体主身份来源（优先级：TMDB > Douban > Bangumi > `AniList`）。
    pub media_source: Option<MediaSource>,
    /// 媒体主身份原生 ID（非零纯数字字符串）。
    pub media_id: Option<String>,
    /// 显式声明的媒体类型。
    #[serde(rename = "type")]
    pub media_type: Option<MediaType>,
    /// 显式声明的 TMDB 剧集组 ID（`g=<hex>`）。
    pub episode_group: Option<String>,
    /// 显式起始季号。
    pub begin_season: Option<i64>,
    /// 显式结束季号。
    pub end_season: Option<i64>,
    /// 显式总季数。
    pub total_season: Option<i64>,
    /// 显式起始集号。
    pub begin_episode: Option<i64>,
    /// 显式结束集号。
    pub end_episode: Option<i64>,
    /// 显式总集数。
    pub total_episode: Option<i64>,
}

/// [`find_metainfo`] 的完整返回结果。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FindMetaInfoResult {
    /// 移除已识别显式标签并规范化首尾空白后的标题。
    pub title: String,
    /// 提取出的显式媒体标签信息。
    pub metainfo: ExplicitMetaInfo,
}

static BRACED_METAINFO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=\{\[)([\W\w]+)(?=\]\})").unwrap());
static BRACED_TMDBID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=tmdbid=)(\s*\d*\s*)(?=;|$)").unwrap());
static BRACED_DOUBANID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=doubanid=)(\s*\d*\s*)(?=;|$)").unwrap());
static BRACED_BANGUMIID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=bangumiid=)(\s*\d*\s*)(?=;|$)").unwrap());
static BRACED_ANILISTID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=anilistid=)(\s*\d*\s*)(?=;|$)").unwrap());
static BRACED_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?<=type=)(\w+)").unwrap());
static BRACED_EPISODE_GROUP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|;)g=([0-9a-fA-F]+)(?=;|$)").unwrap());
static BRACED_BEGIN_SEASON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=s=)(\d+)").unwrap());
static BRACED_END_SEASON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=s=\d+-)(\d+)").unwrap());
static BRACED_BEGIN_EPISODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=e=)(\d+)").unwrap());
static BRACED_END_EPISODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=e=\d+-)(\d+)").unwrap());

/// Emby / 圆括号 TMDB 标签列表，按优先级依次匹配：`[tmdbid]` > `[tmdb]` > `{tmdbid}` > `{tmdb}` > `(tmdbid)` > `(tmdb)`。
static EMBY_TMDB_RE_LIST: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"\[tmdbid[=\-]\s*(\d*)\s*\]").unwrap(),
        Regex::new(r"\[tmdb[=\-]\s*(\d*)\s*\]").unwrap(),
        Regex::new(r"\{tmdbid[=\-]\s*(\d*)\s*\}").unwrap(),
        Regex::new(r"\{tmdb[=\-]\s*(\d*)\s*\}").unwrap(),
        Regex::new(r"(?i)\(tmdbid[=\-]\s*(\d+)\s*\)").unwrap(),
        Regex::new(r"(?i)\(tmdb[=\-]\s*(\d+)\s*\)").unwrap(),
    ]
});
static BANGUMI_ID_RE_LIST: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"\[bangumiid[=\-]\s*(\d*)\s*\]").unwrap(),
        Regex::new(r"\[bangumi[=\-]\s*(\d*)\s*\]").unwrap(),
        Regex::new(r"\{bangumiid[=\-]\s*(\d*)\s*\}").unwrap(),
        Regex::new(r"\{bangumi[=\-]\s*(\d*)\s*\}").unwrap(),
    ]
});
static ANILIST_ID_RE_LIST: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"\[anilistid[=\-]\s*(\d*)\s*\]").unwrap(),
        Regex::new(r"\[anilist[=\-]\s*(\d*)\s*\]").unwrap(),
        Regex::new(r"\{anilistid[=\-]\s*(\d*)\s*\}").unwrap(),
        Regex::new(r"\{anilist[=\-]\s*(\d*)\s*\}").unwrap(),
    ]
});

/// 暂存解析过程中各数据源提取出的原生 ID，最后按优先级归一。
#[derive(Default)]
struct LegacyIds {
    tmdbid: Option<String>,
    doubanid: Option<String>,
    bangumiid: Option<String>,
    anilistid: Option<String>,
}

/// 从标题中提取显式媒体标签（`{[...]}`、Emby 方括号/花括号/圆括号标签），并移除已识别标签。
///
/// 规则说明：
/// - `{[...]}` 只接受各数据源专用键（`tmdbid`/`doubanid`/`bangumiid`/`anilistid`），
///   通用键 `media_source`/`media_id` 不作为自定义识别词语法接收；
/// - `[tmdbid=...]` 优先级最高，可覆盖先前 `{[tmdbid=...]}` 中声明的 TMDB ID；
/// - ID 为全零（如 `0`）时移除标签但不写入 `media_source`/`media_id`；
/// - 显式季/集范围中 `s=0` 或单值时 `total_season`/`total_episode` 记为 `Some(1)`（对齐生产 Rust 后端）；
/// - 倒序范围自动交换起止值并计算总数。
#[must_use]
pub fn find_metainfo(title: &str) -> FindMetaInfoResult {
    if title.is_empty() {
        return FindMetaInfoResult::default();
    }

    let mut parsed_title = title.to_string();
    let mut info = ExplicitMetaInfo::default();
    let mut ids = LegacyIds::default();

    extract_braced_tags(title, &mut parsed_title, &mut info, &mut ids);

    ids.bangumiid = remove_explicit_media_id(
        &mut parsed_title,
        ids.bangumiid,
        BANGUMI_ID_RE_LIST.as_slice(),
    );
    ids.anilistid = remove_explicit_media_id(
        &mut parsed_title,
        ids.anilistid,
        ANILIST_ID_RE_LIST.as_slice(),
    );

    // `[tmdbid=...]` 历史上始终优先处理，允许覆盖 `{[tmdbid=...]}` 中声明的旧 ID。
    if EMBY_TMDB_RE_LIST[0].is_match(&parsed_title) {
        if let Some(id) = EMBY_TMDB_RE_LIST[0]
            .captures_iter(&parsed_title)
            .filter_map(|cap| cap.get(1))
            .find_map(|item| normalize_legacy_media_id(item.as_str()))
        {
            ids.tmdbid = Some(id);
        }
        parsed_title = EMBY_TMDB_RE_LIST[0]
            .replace_all(&parsed_title, "")
            .trim()
            .to_string();
    }
    ids.tmdbid = remove_explicit_media_id(&mut parsed_title, ids.tmdbid, &EMBY_TMDB_RE_LIST[1..]);

    // 统一归一为单一主身份，优先级：TMDB > Douban > Bangumi > AniList。
    if let Some(id) = ids.tmdbid {
        info.media_source = Some(MediaSource::TheMovieDb);
        info.media_id = Some(id);
    } else if let Some(id) = ids.doubanid {
        info.media_source = Some(MediaSource::Douban);
        info.media_id = Some(id);
    } else if let Some(id) = ids.bangumiid {
        info.media_source = Some(MediaSource::Bangumi);
        info.media_id = Some(id);
    } else if let Some(id) = ids.anilistid {
        info.media_source = Some(MediaSource::AniList);
        info.media_id = Some(id);
    }

    apply_range_total(
        &mut info.begin_season,
        &mut info.end_season,
        &mut info.total_season,
    );
    apply_range_total(
        &mut info.begin_episode,
        &mut info.end_episode,
        &mut info.total_episode,
    );

    FindMetaInfoResult {
        title: parsed_title,
        metainfo: info,
    }
}

/// 解析并从标题中移除 `{[...]}` 形式的自定义识别词显式标签。
fn extract_braced_tags(
    original_title: &str,
    parsed_title: &mut String,
    info: &mut ExplicitMetaInfo,
    ids: &mut LegacyIds,
) {
    let captures: Vec<String> = BRACED_METAINFO_RE
        .captures_iter(original_title)
        .filter_map(|cap| cap.get(1).map(|item| item.as_str().to_string()))
        .collect();

    for result in captures {
        let cap_tmdb = BRACED_TMDBID_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_douban = BRACED_DOUBANID_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_bangumi = BRACED_BANGUMIID_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_anilist = BRACED_ANILISTID_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_type = BRACED_TYPE_RE.captures(&result).and_then(|cap| cap.get(1));
        let cap_group = BRACED_EPISODE_GROUP_RE
            .captures(&result)
            .and_then(|cap| cap.get(1).map(|item| item.as_str().to_string()));
        let cap_begin_season = BRACED_BEGIN_SEASON_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_end_season = BRACED_END_SEASON_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_begin_episode = BRACED_BEGIN_EPISODE_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));
        let cap_end_episode = BRACED_END_EPISODE_RE
            .captures(&result)
            .and_then(|cap| cap.get(1));

        if let Some(value) = cap_tmdb
            && let Some(id) = normalize_legacy_media_id(value.as_str())
        {
            ids.tmdbid = Some(id);
        }
        if let Some(value) = cap_douban
            && let Some(id) = normalize_legacy_media_id(value.as_str())
        {
            ids.doubanid = Some(id);
        }
        if let Some(value) = cap_bangumi
            && let Some(id) = normalize_legacy_media_id(value.as_str())
        {
            ids.bangumiid = Some(id);
        }
        if let Some(value) = cap_anilist
            && let Some(id) = normalize_legacy_media_id(value.as_str())
        {
            ids.anilistid = Some(id);
        }
        if let Some(value) = cap_type {
            match value.as_str() {
                "movie" | "movies" => info.media_type = Some(MediaType::Movie),
                "tv" => info.media_type = Some(MediaType::Tv),
                _ => {}
            }
        }
        if let Some(value) = cap_group.as_ref() {
            info.episode_group = Some(value.clone());
        }
        if let Some(value) = cap_begin_season {
            info.begin_season = value.as_str().parse::<i64>().ok();
        }
        if let Some(value) = cap_end_season {
            info.end_season = value.as_str().parse::<i64>().ok();
        }
        if let Some(value) = cap_begin_episode {
            info.begin_episode = value.as_str().parse::<i64>().ok();
        }
        if let Some(value) = cap_end_episode {
            info.end_episode = value.as_str().parse::<i64>().ok();
        }

        if cap_tmdb.is_some()
            || cap_douban.is_some()
            || cap_bangumi.is_some()
            || cap_anilist.is_some()
            || cap_type.is_some()
            || cap_group.is_some()
            || cap_begin_season.is_some()
            || cap_end_season.is_some()
            || cap_begin_episode.is_some()
            || cap_end_episode.is_some()
        {
            *parsed_title = parsed_title.replace(&format!("{{[{result}]}}"), "");
        }
    }
}

/// 从标题依次移除指定标签列表并提取首个合法 ID。
fn remove_explicit_media_id(
    title: &mut String,
    current: Option<String>,
    patterns: &[Regex],
) -> Option<String> {
    let mut media_id = current;
    for pattern in patterns {
        if media_id.is_none() {
            media_id = pattern
                .captures_iter(title)
                .filter_map(|cap| cap.get(1))
                .find_map(|item| normalize_legacy_media_id(item.as_str()));
        }
        *title = pattern.replace_all(title, "").trim().to_string();
    }
    media_id
}

/// 规范化旧版数字媒体 ID，只接受至少包含一位非零数字的纯数字串。
fn normalize_legacy_media_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()
        && trimmed.chars().all(|ch| ch.is_ascii_digit())
        && trimmed.chars().any(|ch| ch != '0'))
    .then(|| trimmed.to_string())
}

/// 计算显式季/集范围总数，兼容倒序输入并保持 `s=0` -> `total=1` 的生产语义。
fn apply_range_total(begin: &mut Option<i64>, end: &mut Option<i64>, total: &mut Option<i64>) {
    match (*begin, *end) {
        (Some(b), Some(e)) => {
            let (b, e) = if b > e { (e, b) } else { (b, e) };
            // 标题由站点给出，跨度离谱的范围不可信：只留起始值，否则展开列表会耗尽内存。
            if !crate::model::sane_range(b, e) {
                (*begin, *end, *total) = (Some(b), None, Some(1));
                return;
            }
            *begin = Some(b);
            *end = Some(e);
            *total = Some(e - b + 1);
        }
        (Some(_), None) => {
            *total = Some(1);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{MediaSource, MediaType, find_metainfo};

    #[test]
    fn extracts_braced_and_bracketed_tags() {
        let res = find_metainfo("Movie {[tmdbid=111;type=movies]} [tmdbid=222]");
        assert_eq!(res.title, "Movie");
        assert_eq!(res.metainfo.media_source, Some(MediaSource::TheMovieDb));
        assert_eq!(res.metainfo.media_id.as_deref(), Some("222"));
        assert_eq!(res.metainfo.media_type, Some(MediaType::Movie));

        let paren = find_metainfo("狩猎 (2022) (tmdb-727340)");
        assert_eq!(paren.title, "狩猎 (2022)");
        assert_eq!(paren.metainfo.media_source, Some(MediaSource::TheMovieDb));
        assert_eq!(paren.metainfo.media_id.as_deref(), Some("727340"));

        let zero = find_metainfo("Test {[tmdbid=0;type=tv;s=0]}");
        assert_eq!(zero.metainfo.media_source, None);
        assert_eq!(zero.metainfo.media_id, None);
        assert_eq!(zero.metainfo.begin_season, Some(0));
        assert_eq!(zero.metainfo.total_season, Some(1));
    }

    #[test]
    fn ignores_generic_media_source_syntax() {
        let res = find_metainfo("Movie {[media_source=themoviedb;media_id=550;type=movies]}");
        assert_eq!(res.title, "Movie");
        assert_eq!(res.metainfo.media_source, None);
        assert_eq!(res.metainfo.media_id, None);
        assert_eq!(res.metainfo.media_type, Some(MediaType::Movie));
    }

    /// 文件名由发布者决定：离谱的集数范围不能展开成几十亿项。
    #[test]
    fn absurd_ranges_keep_only_the_start() {
        let res = find_metainfo("Test {[tmdbid=1;type=tv;s=1;e=1-9999999999]}");
        assert_eq!(res.metainfo.begin_episode, Some(1));
        assert_eq!(res.metainfo.end_episode, None);
        let normal = find_metainfo("Test {[tmdbid=1;type=tv;s=1;e=1-1200]}");
        assert_eq!(normal.metainfo.end_episode, Some(1200));
        assert_eq!(normal.metainfo.total_episode, Some(1200));
    }
}
