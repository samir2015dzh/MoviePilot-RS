//! 媒体、人物与合集搜索（Python `app/chain/media/search.py`、`app/domain/title.py` 的 `parse_search_keyword`，
//! 以及 TMDB、豆瓣模块的 `search_medias`/`search_persons`/`search_collections`）。
//!
//! 各来源按模块优先级（TMDB、豆瓣）依次搜索并合并；单个来源出错只记日志，不影响另一个来源。插件来源没有搜索模块，
//! 选中时没有结果。

use std::sync::LazyLock;

use mp_media::Record;
use mp_media::text::{py_str, truthy};
use mp_media::tmdb::MatchMeta;
use mp_meta::cn2an::{cn_number_to_i64, i64_to_cn_number};
use mp_meta::{MediaSource, MediaType, MetaInfo, ParseOptions, parse_metainfo};
use regex::Regex;
use serde_json::Value;

use crate::chain::RecognitionChain;
use crate::error::{ModuleError, RecognizeError};
use crate::identity::{DOUBAN, TMDB, normalize_source};
use crate::media_info::MediaInfo;

macro_rules! static_regex {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("搜索词正则"));
    };
}

static_regex!(TV_PREFIX, r"^(电视剧|动漫|\s+电视剧|\s+动漫)");
static_regex!(
    TYPE_PREFIX,
    r"^(电影|电视剧|动漫|\s+电影|\s+电视剧|\s+动漫)"
);
static_regex!(SEASON, r"第\s*([0-9一二三四五六七八九十]+)\s*季");
static_regex!(EPISODE, r"第\s*([0-9一二三四五六七八九十百零]+)\s*集");
static_regex!(YEAR, r"[\s(]+([0-9]{4})[\s)]*");

/// 从搜索文本提取的类型、季、集、年份与去掉类型前缀后的文本。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchKeyword {
    /// 限定的媒体类型
    pub media_type: Option<MediaType>,
    /// 季号
    pub season: Option<i64>,
    /// 集号
    pub episode: Option<i64>,
    /// 年份
    pub year: Option<String>,
    /// 去掉类型前缀的文本
    pub content: String,
}

fn number(text: &str) -> Result<i64, RecognizeError> {
    cn_number_to_i64(text).ok_or_else(|| RecognizeError {
        class: "ValueError",
        message: format!("不符合格式的数据：{text}"),
    })
}

/// `parse_search_keyword`；季集数字无法换算时出错（Python `cn2an` 抛 `ValueError`）。
pub fn parse_search_keyword(text: &str) -> Result<SearchKeyword, RecognizeError> {
    let mut media_type = TV_PREFIX.is_match(text).then_some(MediaType::Tv);
    let content = TYPE_PREFIX.replace(text, "");
    let content = mp_config::py_strip(&content).to_owned();
    let mut season = None;
    let mut episode = None;
    if let Some(found) = SEASON.captures(&content) {
        media_type = Some(MediaType::Tv);
        season = Some(number(&found[1])?);
    }
    if let Some(found) = EPISODE.captures(&content) {
        media_type = Some(MediaType::Tv);
        let value = number(&found[1])?;
        episode = Some(value);
        if value != 0 && season.unwrap_or(0) == 0 {
            season = Some(1);
        }
    }
    Ok(SearchKeyword {
        media_type,
        season,
        episode,
        year: YEAR.captures(&content).map(|found| found[1].to_owned()),
        content,
    })
}

/// 搜索用的元数据（`_build_media_search_request`）。
fn search_meta(title: &str, options: &ParseOptions) -> Result<MetaInfo, RecognizeError> {
    let keyword = parse_search_keyword(title)?;
    let content = if keyword.content.is_empty() {
        title
    } else {
        &keyword.content
    };
    let mut meta = parse_metainfo(content, None, None, options);
    if meta.name().is_empty() {
        meta.cn_name = Some(content.to_owned());
    }
    if let Some(media_type) = keyword.media_type {
        meta.media_type = media_type;
    }
    if let Some(season) = keyword.season.filter(|season| *season != 0) {
        meta.begin_season = Some(season);
    }
    if let Some(episode) = keyword.episode.filter(|episode| *episode != 0) {
        meta.begin_episode = Some(episode);
    }
    if keyword.year.is_some() {
        meta.year = keyword.year;
    }
    Ok(meta)
}

/// 搜索来源：请求指定的优先，其次是部署配置 `SEARCH_SOURCE`，都没有时全部启用。
#[derive(Debug, Clone, Copy)]
pub struct SearchSources<'a> {
    /// 请求指定的规范来源
    pub requested: &'a [String],
    /// `SEARCH_SOURCE`（逗号分隔）
    pub configured: &'a str,
}

impl SearchSources<'_> {
    fn requested(&self, source: &str) -> bool {
        self.requested.iter().any(|item| item == source)
    }

    /// 来源是否启用。
    #[must_use]
    pub fn enabled(&self, source: &str) -> bool {
        if !self.requested.is_empty() {
            return self.requested(source);
        }
        self.configured.is_empty()
            || self
                .configured
                .split(',')
                .any(|item| normalize_source(item).as_deref() == Some(source))
    }
}

/// 一个来源搜到的人物（未经响应模型校验）。
#[derive(Debug, Clone, PartialEq)]
pub struct PersonGroup {
    /// 模块标识（Python 类名）
    pub module: &'static str,
    /// 人物；TMDB 的条目没有 `source`，由本模块补上
    pub persons: Vec<Record>,
}

fn log_module_error(module: &str, method: &str, error: &ModuleError) {
    tracing::error!("运行模块 {module}.{method} 出错：{error}");
}

/// 合并一个模块的结果；出错时只记日志。
fn merge<T>(out: &mut Vec<T>, module: &str, method: &str, result: Result<Vec<T>, ModuleError>) {
    match result {
        Ok(items) => out.extend(items),
        Err(error) => log_module_error(module, method, &error),
    }
}

/// 发布或首播日期，两者都没有时排在最后。
fn release_date(item: &Record) -> String {
    ["release_date", "first_air_date"]
        .iter()
        .filter_map(|key| item.get(*key))
        .find(|value| truthy(Some(value)))
        .map_or_else(|| "0000-00-00".to_owned(), py_str)
}

impl RecognitionChain {
    /// 按标题搜索影视（`async_search`）。
    ///
    /// # Errors
    ///
    /// 搜索词里的季集数字无法换算。
    pub async fn search_medias(
        &self,
        title: &str,
        sources: SearchSources<'_>,
    ) -> Result<Vec<MediaInfo>, RecognizeError> {
        let meta = search_meta(title, self.parse_options())?;
        tracing::info!("开始搜索媒体信息：{}", meta.name());
        let mut medias = Vec::new();
        if sources.enabled(TMDB) {
            merge(
                &mut medias,
                "TheMovieDbModule",
                "async_search_medias",
                self.search_tmdb_medias(&meta).await,
            );
        }
        if sources.enabled(DOUBAN) {
            merge(
                &mut medias,
                "DoubanModule",
                "async_search_medias",
                self.search_douban_medias(&meta).await,
            );
        }
        if medias.is_empty() {
            tracing::warn!("{} 没有找到对应的媒体信息！", meta.name());
        } else {
            tracing::info!("{title} 搜索到 {} 条相关媒体信息", medias.len());
        }
        Ok(medias)
    }

    async fn search_tmdb_medias(&self, meta: &MetaInfo) -> Result<Vec<MediaInfo>, ModuleError> {
        let name = meta.name();
        let Some(tmdb) = self.tmdb().filter(|_| !name.is_empty()) else {
            return Ok(Vec::new());
        };
        let year = meta.year.as_deref();
        let unknown = meta.media_type == MediaType::Unknown;
        let results = if unknown && year.is_none_or(str::is_empty) {
            tmdb.api().search_multiis(&name).await?
        } else {
            let mut results = Vec::new();
            if unknown || meta.media_type == MediaType::Movie {
                results.extend(tmdb.api().search_movies(&name, year).await?);
            }
            if meta.media_type != MediaType::Movie {
                results.extend(tmdb.api().search_tvs(&name, year).await?);
            }
            if unknown {
                results.sort_by_cached_key(|item| std::cmp::Reverse(release_date(item)));
            }
            results
        };
        let mut medias: Vec<MediaInfo> = results
            .iter()
            .map(|info| MediaInfo::from_tmdb(info, tmdb.projection()))
            .collect();
        if let Some(season) = meta.begin_season {
            let suffix = format!(" 第{}季", i64_to_cn_number(season));
            for media in &mut medias {
                apply_season(media, season, &suffix);
            }
        }
        Ok(medias)
    }

    async fn search_douban_medias(&self, meta: &MetaInfo) -> Result<Vec<MediaInfo>, ModuleError> {
        let Some(douban) = self.douban() else {
            return Ok(Vec::new());
        };
        let found = douban
            .module()
            .search_medias(&MatchMeta::from(meta), Some(&[MediaSource::Douban]))
            .await?
            .unwrap_or_default();
        let mut medias = Vec::with_capacity(found.len());
        for item in found {
            let mut media = MediaInfo::from_douban(&item.info, douban.projection())?;
            if let (Some(season), Some(suffix)) = (item.season, &item.season_suffix) {
                apply_season(&mut media, season, suffix);
            }
            medias.push(media);
        }
        Ok(medias)
    }

    /// 按名称搜索人物，按来源分组（`async_search_persons`）；调用方逐组校验，一组无效只丢弃这一组。
    pub async fn search_persons(&self, name: &str, sources: SearchSources<'_>) -> Vec<PersonGroup> {
        let mut groups = Vec::new();
        if sources.enabled(TMDB)
            && let Some(tmdb) = self.tmdb()
        {
            let found = tmdb.api().search_persons(name).await;
            let mut persons = Vec::new();
            let found = found.map_err(ModuleError::from).map(|items| {
                items
                    .into_iter()
                    .filter_map(|item| match item {
                        Value::Object(mut person) => {
                            person.insert("source".to_owned(), Value::from(TMDB));
                            Some(person)
                        }
                        _ => None,
                    })
                    .collect()
            });
            merge(
                &mut persons,
                "TheMovieDbModule",
                "async_search_persons",
                found,
            );
            groups.push(PersonGroup {
                module: "TheMovieDbModule",
                persons,
            });
        }
        if sources.enabled(DOUBAN)
            && let Some(douban) = self.douban()
        {
            let found = douban
                .module()
                .search_persons(name, Some(&[MediaSource::Douban]))
                .await;
            let mut persons = Vec::new();
            merge(
                &mut persons,
                "DoubanModule",
                "async_search_persons",
                found
                    .map(Option::unwrap_or_default)
                    .map_err(ModuleError::from),
            );
            groups.push(PersonGroup {
                module: "DoubanModule",
                persons,
            });
        }
        groups
    }

    /// 按名称搜索合集（`async_search_collections`）；只有 TMDB 提供，请求没有指定来源时不看 `SEARCH_SOURCE`。
    pub async fn search_collections(
        &self,
        name: &str,
        sources: SearchSources<'_>,
    ) -> Vec<MediaInfo> {
        let Some(tmdb) = self
            .tmdb()
            .filter(|_| sources.requested.is_empty() || sources.requested(TMDB))
        else {
            return Vec::new();
        };
        match tmdb.api().search_collections(name).await {
            Ok(items) => items
                .iter()
                .map(|info| MediaInfo::from_tmdb(info, tmdb.projection()))
                .collect(),
            Err(error) => {
                log_module_error(
                    "TheMovieDbModule",
                    "async_search_collections",
                    &ModuleError::from(error),
                );
                Vec::new()
            }
        }
    }

    /// TMDB 剧集的季列表（`async_tmdb_seasons`）；没有季号的条目跳过，查不到时为空。
    pub async fn tmdb_seasons(&self, tmdb_id: i64) -> Vec<Record> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let info = match tmdb
            .api()
            .get_info(Some(MediaType::Tv), tmdb_id, false)
            .await
        {
            Ok(info) => info.unwrap_or_default(),
            Err(error) => {
                log_module_error(
                    "TheMovieDbModule",
                    "async_tmdb_seasons",
                    &ModuleError::from(error),
                );
                return Vec::new();
            }
        };
        let seasons = info.get("seasons").and_then(Value::as_array);
        seasons
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter(|season| season.get("season_number").is_some_and(|n| !n.is_null()))
            .cloned()
            .collect()
    }

    /// TMDB 剧集组各组的集信息（`async_tmdb_group_seasons` 的原始数据）；查不到时为空。
    pub async fn tmdb_group_seasons(&self, group_id: &str) -> Vec<Value> {
        match self.tmdb() {
            Some(tmdb) => tmdb.api().get_tv_group_seasons(group_id).await,
            None => Vec::new(),
        }
    }
}

/// 搜索词带季号时，把季号写进电视剧的标题与季字段。
fn apply_season(media: &mut MediaInfo, season: i64, suffix: &str) {
    if media.media_type() == Some(MediaType::Tv) {
        let title = media.title().map_or_else(|| "None".to_owned(), py_str);
        media.set("title", Value::from(format!("{title}{suffix}")));
        media.set("season", Value::from(season));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyword(
        text: &str,
    ) -> (
        Option<MediaType>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        String,
    ) {
        let k = parse_search_keyword(text).unwrap();
        (k.media_type, k.season, k.episode, k.year, k.content)
    }

    #[test]
    fn keywords() {
        assert_eq!(
            keyword(" 电视剧 沙丘 第二季 (2021)"),
            (
                Some(MediaType::Tv),
                Some(2),
                None,
                Some("2021".into()),
                "沙丘 第二季 (2021)".into()
            )
        );
        assert_eq!(
            keyword("沙丘 第0季 第 3 集"),
            (
                Some(MediaType::Tv),
                Some(1),
                Some(3),
                None,
                "沙丘 第0季 第 3 集".into()
            )
        );
        assert_eq!(keyword("电影沙丘"), (None, None, None, None, "沙丘".into()));
        assert_eq!(keyword(""), (None, None, None, None, String::new()));
    }

    #[test]
    fn sources() {
        let requested = ["douban".to_owned()];
        let pick = |requested, configured| {
            let sources = SearchSources {
                requested,
                configured,
            };
            (sources.enabled(TMDB), sources.enabled(DOUBAN))
        };
        assert_eq!(pick(&requested, "themoviedb"), (false, true));
        assert_eq!(pick(&[], " TMDB ,x"), (true, false));
        assert_eq!(pick(&[], ""), (true, true));
        assert_eq!(pick(&[], "bangumi"), (false, false));
    }
}
