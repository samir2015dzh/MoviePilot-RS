//! 模块级名称识别计划（Python `app/modules/themoviedb/__init__.py` 中 `TheMovieDbModule` 的
//! `_prepare_search_names`、`_build_match_plan`、`_async_search_by_name`、`async_match_tmdbinfo`、
//! `_async_get_info_by_tmdbid` 与 `_disambiguate_by_meta`）。
//!
//! 识别缓存、`MediaInfo` 组装与 `recognize_media` 整条识别链属于后续工单（#36）。

use mp_meta::{MediaType, MetaInfo};
use serde_json::Value;

use super::api::{MatchRequest, TmdbApi};
use super::error::TmdbError;
use super::plan::media_type_of;
use crate::text::{Record, capitalize, get_str, prefix_chars, str_or};
use crate::zh::ChineseConverter;

/// 名称识别用到的元数据字段（Python `MetaBase` 的子集）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MatchMeta {
    /// 媒体类型
    pub media_type: MediaType,
    /// 中文名
    pub cn_name: Option<String>,
    /// 英文名
    pub en_name: Option<String>,
    /// 年份
    pub year: Option<String>,
    /// 起始季号
    pub begin_season: Option<i64>,
}

impl From<&MetaInfo> for MatchMeta {
    fn from(meta: &MetaInfo) -> Self {
        Self {
            media_type: meta.media_type,
            cn_name: meta.cn_name.clone(),
            en_name: meta.en_name.clone(),
            year: meta.year.clone(),
            begin_season: meta.begin_season,
        }
    }
}

/// 冠词粘连规则：中文名末尾直接接 `the`/`an`/`a`（不区分大小写），前一个字符是汉字。
fn joined_title_article(cn_name: &str) -> Option<(usize, &str)> {
    // Python `$` 允许匹配在末尾换行之前
    let body = cn_name.strip_suffix('\n').unwrap_or(cn_name);
    for article in ["the", "an", "a"] {
        if body.len() < article.len() {
            continue;
        }
        let start = body.len() - article.len();
        if !body.is_char_boundary(start) || !body[start..].eq_ignore_ascii_case(article) {
            continue;
        }
        let previous = body[..start].chars().next_back();
        if previous.is_some_and(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
            return Some((start, &body[start..]));
        }
    }
    None
}

/// `[A-Za-z][A-Za-z'’-]*(?: [A-Za-z][A-Za-z'’-]*)+` 全匹配：至少两个以单个空格分隔的英文词。
fn is_english_title_tail(value: &str) -> bool {
    let words: Vec<&str> = value.split(' ').collect();
    words.len() >= 2
        && words.iter().all(|word| {
            let mut chars = word.chars();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphabetic() || matches!(c, '\'' | '’' | '-'))
        })
}

/// `_prepare_search_names`：`[中文名, 中文名简体, 英文名]`，中文名末尾粘连冠词且英文名为多词英文时，
/// 追加“冠词 + 英文名”、去冠词的中文名及其简体；去空去重保序。
#[must_use]
pub fn prepare_search_names(meta: &MatchMeta, converter: &dyn ChineseConverter) -> Vec<String> {
    let cn_name = meta.cn_name.as_deref().filter(|name| !name.is_empty());
    let en_name = meta.en_name.as_deref().filter(|name| !name.is_empty());
    let mut names: Vec<Option<String>> = vec![
        cn_name.map(str::to_owned),
        cn_name.map(|name| converter.to_hans(name)),
        en_name.map(str::to_owned),
    ];
    if let (Some(cn_name), Some(en_name)) = (cn_name, en_name)
        && is_english_title_tail(en_name)
        && let Some((start, article)) = joined_title_article(cn_name)
    {
        let stripped = &cn_name[..start];
        names.push(Some(format!("{} {en_name}", capitalize(article))));
        names.push(Some(stripped.to_owned()));
        names.push(Some(converter.to_hans(stripped)));
    }
    let mut out: Vec<String> = Vec::new();
    for name in names.into_iter().flatten() {
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// 模块级匹配步骤（Python `_MatchStep`）。
///
/// 布尔字段与 Python 的 `_MatchStep` 逐项对应，保留原结构便于对照。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleMatchStep {
    /// 名称
    pub name: String,
    /// 年份
    pub year: Option<String>,
    /// 媒体类型，`None` 表示混合搜索
    pub mtype: Option<MediaType>,
    /// 季年份
    pub season_year: Option<String>,
    /// 季号
    pub season_number: Option<i64>,
    /// 软年份
    pub soft_year: Option<String>,
    /// 是否传年份
    pub include_year: bool,
    /// 是否传季信息
    pub include_season: bool,
    /// 是否传剧集组季集
    pub include_group_seasons: bool,
    /// 是否为混合搜索
    pub multi: bool,
}

impl ModuleMatchStep {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            year: None,
            mtype: None,
            season_year: None,
            season_number: None,
            soft_year: None,
            include_year: false,
            include_season: false,
            include_group_seasons: false,
            multi: false,
        }
    }

    /// `_match_kwargs`：转为 [`TmdbApi::match_media`] 的请求（未传的字段取 Python 默认值）。
    #[must_use]
    pub fn to_request(&self, group_seasons: &[Value]) -> MatchRequest {
        MatchRequest {
            name: self.name.clone(),
            // Python 未传 mtype 时 match 会因缺少必填参数失败；计划中只有混合搜索步骤不带类型
            mtype: self.mtype.unwrap_or(MediaType::Unknown),
            year: if self.include_year {
                self.year.clone()
            } else {
                None
            },
            season_year: if self.include_season {
                self.season_year.clone()
            } else {
                None
            },
            season_number: if self.include_season {
                self.season_number
            } else {
                None
            },
            group_seasons: if self.include_group_seasons {
                group_seasons.to_vec()
            } else {
                Vec::new()
            },
            soft_year: self.soft_year.clone(),
        }
    }
}

/// `TheMovieDbModule._build_match_plan`：类型未知且无年份时只走混合搜索；剧集先按季与年份、
/// 再按软年份；其余依次电影、剧集、混合搜索。
#[must_use]
pub fn build_module_match_plan(name: &str, meta: &MatchMeta) -> Vec<ModuleMatchStep> {
    let year = meta.year.clone();
    if meta.media_type == MediaType::Unknown && year.as_deref().is_none_or(str::is_empty) {
        return vec![ModuleMatchStep {
            multi: true,
            ..ModuleMatchStep::new(name)
        }];
    }
    if meta.media_type == MediaType::Tv {
        return vec![
            ModuleMatchStep {
                year: year.clone(),
                mtype: Some(MediaType::Tv),
                season_year: year.clone(),
                season_number: meta.begin_season,
                include_year: true,
                include_season: true,
                include_group_seasons: true,
                ..ModuleMatchStep::new(name)
            },
            ModuleMatchStep {
                mtype: Some(MediaType::Tv),
                soft_year: year,
                ..ModuleMatchStep::new(name)
            },
        ];
    }
    vec![
        ModuleMatchStep {
            year: year.clone(),
            mtype: Some(MediaType::Movie),
            include_year: true,
            ..ModuleMatchStep::new(name)
        },
        ModuleMatchStep {
            year,
            mtype: Some(MediaType::Tv),
            include_year: true,
            include_group_seasons: true,
            ..ModuleMatchStep::new(name)
        },
        ModuleMatchStep {
            multi: true,
            ..ModuleMatchStep::new(name)
        },
    ]
}

fn result_year(info: &Record) -> &str {
    let first_air = str_or(info, "first_air_date", "");
    let date = if first_air.is_empty() {
        str_or(info, "release_date", "")
    } else {
        first_air
    };
    prefix_chars(date, 4)
}

/// `_disambiguate_by_meta`：标题互相包含加 2 分，年份相同加 1 分；同分时参考元数据类型。
#[must_use]
pub fn disambiguate_by_meta(
    info_tv: &Record,
    info_movie: &Record,
    meta: Option<&MatchMeta>,
) -> Option<Record> {
    let meta = meta?;
    let score = |info: &Record| {
        let mut titles: Vec<&str> = ["title", "name", "original_title", "original_name"]
            .iter()
            .filter_map(|key| get_str(info, key).filter(|value| !value.is_empty()))
            .collect();
        if let Some(Value::Array(names)) = info.get("names") {
            titles.extend(names.iter().filter_map(Value::as_str));
        }
        let mut score = 0;
        let meta_names = [meta.cn_name.as_deref(), meta.en_name.as_deref()];
        for meta_name in meta_names
            .into_iter()
            .flatten()
            .filter(|name| !name.is_empty())
        {
            if titles
                .iter()
                .any(|title| title.contains(meta_name) || meta_name.contains(title))
            {
                score += 2;
                break;
            }
        }
        if let Some(year) = meta.year.as_deref().filter(|year| !year.is_empty()) {
            let release = str_or(info, "release_date", "");
            let date = if release.is_empty() {
                str_or(info, "first_air_date", "")
            } else {
                release
            };
            if !date.is_empty() && prefix_chars(date, 4) == year {
                score += 1;
            }
        }
        score
    };
    let (score_tv, score_movie) = (score(info_tv), score(info_movie));
    if score_tv > score_movie {
        return Some(info_tv.clone());
    }
    if score_movie > score_tv {
        return Some(info_movie.clone());
    }
    match meta.media_type {
        MediaType::Tv => Some(info_tv.clone()),
        MediaType::Movie => Some(info_movie.clone()),
        _ => None,
    }
}

impl TmdbApi {
    /// `_async_search_by_name`：按模块计划依次匹配；软年份步骤命中年份不符的结果时暂存，
    /// 全部步骤都没有更好结果才返回暂存结果。全部确认无结果且无网络错误时返回 `{}`，否则 `None`。
    pub async fn search_by_name(
        &self,
        name: &str,
        meta: &MatchMeta,
        group_seasons: &[Value],
    ) -> Result<Option<Record>, TmdbError> {
        let mut deferred: Option<Record> = None;
        let mut had_confirmed_empty = false;
        let mut had_network_error = false;
        let meta_year = meta.year.as_deref().filter(|year| !year.is_empty());
        for step in build_module_match_plan(name, meta) {
            let info = if step.multi {
                self.match_multi(&step.name).await
            } else {
                self.match_media(&step.to_request(group_seasons)).await?
            };
            let info = match info {
                None => {
                    had_network_error = true;
                    continue;
                }
                Some(info) if info.is_empty() => {
                    had_confirmed_empty = true;
                    continue;
                }
                Some(info) => info,
            };
            if step.soft_year.is_some()
                && let Some(meta_year) = meta_year
            {
                let year = result_year(&info);
                if !year.is_empty() && year != meta_year {
                    if deferred.is_none() {
                        deferred = Some(info);
                    }
                    continue;
                }
            }
            return Ok(Some(info));
        }
        if let Some(info) = deferred {
            tracing::warn!(
                "{name} TMDB回退匹配年份不符：元数据年份={}，返回 {} 年条目 tmdbid={}，请核对是否为同名作品",
                meta_year.unwrap_or(""),
                result_year(&info),
                info.get("id").map(ToString::to_string).unwrap_or_default()
            );
            return Ok(Some(info));
        }
        Ok((had_confirmed_empty && !had_network_error).then(Record::new))
    }

    /// `async_match_tmdbinfo`：有 `IMDb` 标识时先精确查找，未命中且有名称时按名称匹配（类型默认电影，
    /// 年份同时作为季年份），命中结果没有 `genres` 时补查详情。
    pub async fn match_tmdbinfo(
        &self,
        name: &str,
        mtype: Option<MediaType>,
        year: Option<&str>,
        season: Option<i64>,
        imdbid: Option<&str>,
    ) -> Result<Option<Record>, TmdbError> {
        if let Some(imdbid) = imdbid.filter(|id| !id.is_empty()) {
            let info = self.match_by_imdb_id(Some(imdbid), mtype, season).await;
            if info.as_ref().is_some_and(|info| !info.is_empty()) || name.is_empty() {
                return Ok(info);
            }
        }
        if name.is_empty() {
            return Ok(None);
        }
        let request = MatchRequest {
            year: year.map(str::to_owned),
            season_year: year.map(str::to_owned),
            season_number: season,
            ..MatchRequest::new(name, mtype.unwrap_or(MediaType::Movie))
        };
        let info = self.match_media(&request).await?;
        if let Some(found) = info.as_ref().filter(|info| !info.is_empty())
            && !crate::text::truthy(found.get("genres"))
            && let (Some(media_type), Some(tmdbid)) = (
                media_type_of(found.get("media_type")),
                found.get("id").and_then(Value::as_i64),
            )
        {
            return self.get_info(Some(media_type), tmdbid, false).await;
        }
        Ok(info)
    }

    /// `_async_get_info_by_tmdbid`：指定类型时直接查询（连接失败返回错误）；类型未知时分别查剧集与电影，
    /// 都存在时用元数据消歧，都没有确定结果且至少一路连接失败时返回连接错误。
    pub async fn get_info_by_tmdbid(
        &self,
        tmdbid: i64,
        mtype: Option<MediaType>,
        meta: Option<&MatchMeta>,
    ) -> Result<Option<Record>, TmdbError> {
        if mtype.is_some() {
            return self.get_info(mtype, tmdbid, true).await;
        }
        let (info_tv, tv_error) = self.safe_get_info(MediaType::Tv, tmdbid).await?;
        let (info_movie, movie_error) = self.safe_get_info(MediaType::Movie, tmdbid).await?;
        let tv_found = info_tv.as_ref().is_some_and(|info| !info.is_empty());
        let movie_found = info_movie.as_ref().is_some_and(|info| !info.is_empty());
        if tv_found && movie_found {
            let (Some(info_tv), Some(info_movie)) = (info_tv, info_movie) else {
                return Ok(None);
            };
            let result = disambiguate_by_meta(&info_tv, &info_movie, meta);
            if result.is_none() {
                tracing::warn!("无法判断tmdb_id:{tmdbid} 是电影还是电视剧");
            }
            return Ok(result);
        }
        if tv_found {
            return Ok(info_tv);
        }
        if movie_found {
            return Ok(info_movie);
        }
        if tv_error || movie_error {
            return Err(TmdbError::Connection(format!(
                "连接TheMovieDb失败，无法确认tmdb_id:{tmdbid} 的媒体类型"
            )));
        }
        Ok(None)
    }

    async fn safe_get_info(
        &self,
        mtype: MediaType,
        tmdbid: i64,
    ) -> Result<(Option<Record>, bool), TmdbError> {
        match self.get_info(Some(mtype), tmdbid, true).await {
            Ok(info) => Ok((info, false)),
            Err(err) if err.is_connection() => Ok((None, true)),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zh::IdentityConverter;

    #[test]
    fn article_split() {
        let meta = MatchMeta {
            media_type: MediaType::Movie,
            cn_name: Some("蝙蝠侠the".into()),
            en_name: Some("Dark Knight".into()),
            ..MatchMeta::default()
        };
        assert_eq!(
            prepare_search_names(&meta, &IdentityConverter),
            vec!["蝙蝠侠the", "Dark Knight", "The Dark Knight", "蝙蝠侠"]
        );
        assert_eq!(joined_title_article("theory"), None);
        assert!(!is_english_title_tail("Batman"));
    }
}
