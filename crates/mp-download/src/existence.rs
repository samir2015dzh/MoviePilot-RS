//! 媒体存在性计算与缺失集投影（工单 #58；Python `app/chain/download/existence.py`）。
//!
//! [`get_no_exists_info`] 查询媒体库：电影只判断是否存在；电视剧按季算出缺失集（总集数覆盖、末集号口径、
//! 整季缺失的显式目标集），写入以 `{来源}:{编号}` 为键的缺集字典。
//!
//! # 端口
//!
//! 宿主实现 [`ExistenceSource`]：已启用的媒体服务器名称、媒体服务器条目缓存查询（生产实现
//! [`MediaServerItemCache`] 读 `mediaserveritem` 表）、各媒体服务器模块的 `media_exists`（Emby 与本地媒体库
//! 检查的分派）、按来源与编号重新识别（剧集组）。生产实现见 `mp-library` 的 `LibraryExistence`（#76）。
//!
//! # 与 Python 的差异
//!
//! - 条目缓存查询的数据库错误返回 [`ExistenceError::Cache`]（Python 抛出异常，同样中断查询）。
//! - 缺集列表按升序记账（Python 用集合差，顺序取决于散列；小集号时同为升序）。

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use serde_json::Value;
use sqlx::PgPool;
use tracing::{debug, error, info};

use crate::batch::selection::{NoExists, NotExistMediaInfo};
use crate::records::build_media_key;
use crate::submission::BoxFuture;
use crate::submission::context::media_title_year;

/// 剧集查询失败且要求区分失败与未找到时的错误（Python `MediaServerQueryError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MediaServerQueryError(pub String);

/// 缺集计算的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExistenceError {
    /// 剧集查询失败（`raise_on_query_failure` 时）。
    #[error(transparent)]
    Query(#[from] MediaServerQueryError),
    /// 媒体服务器条目缓存查询失败。
    #[error("查询媒体服务器条目缓存失败：{0}")]
    Cache(String),
    /// 缺集未知：识别失败，或媒体信息没有目标季（[`NoExistsOptions::strict`] 时）。
    #[error("无法确定缺集：{0}")]
    Unknown(String),
}

/// 媒体服务器条目缓存的查询条件（Python `media_server_repository.get_item_id(**query)`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemQuery {
    /// 媒体服务器名称；`None` 表示不限定。
    pub server: Option<String>,
    /// 媒体类型文本（`电影`/`电视剧`，缺集计算没有类型时为空串）；按身份查询时与条目类型按原值比较，`None` 只匹配
    /// 没有类型的条目，按标题查询时空值不限定类型。
    pub mtype: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 年份文本。
    pub year: Option<String>,
    /// 规范来源。
    pub media_source: Option<String>,
    /// 来源编号。
    pub media_id: Option<String>,
    /// 要求缓存条目包含的季号（只有电视剧查询带）。
    pub season: Option<i64>,
}

/// 媒体服务器确认存在的媒体（Python `ExistMediaInfo` 中缺集计算用到的部分）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExistingMedia {
    /// 已入库的季与集（保持服务器返回顺序）。
    pub seasons: IndexMap<i64, Vec<i64>>,
}

/// 缺集计算的宿主端口。
pub trait ExistenceSource: Send + Sync {
    /// 已启用的媒体服务器配置名称（`get_mediaserver_configs()` 中名称非空的项）。
    fn server_names(&self) -> Vec<String>;

    /// 媒体服务器条目缓存中匹配条目的 `item_id`。
    fn get_item_id<'a>(
        &'a self,
        query: &'a ItemQuery,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;

    /// `ChainBase.media_exists(mediainfo, itemid, server, query=MEDIA_SERVER_EXISTENCE_QUERY,
    /// raise_on_query_failure=...)`：分派到各媒体服务器模块与本地媒体库检查。
    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        itemid: Option<&'a str>,
        server: Option<&'a str>,
        raise_on_query_failure: bool,
    ) -> BoxFuture<'a, Result<Option<ExistingMedia>, MediaServerQueryError>>;

    /// `MediaChain().recognize_media(mtype, media_source, media_id, episode_group)`。
    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Option<MediaInfo>>;
}

/// [`get_no_exists_info`] 的选项。
#[derive(Debug, Clone, Default)]
pub struct NoExistsOptions {
    /// 电视剧每季的总集数；非正数视为未指定。
    pub totals: BTreeMap<i64, i64>,
    /// 指定的总集数为季内末集号；早于季首时沿用原有集数口径。
    pub totals_are_episode_numbers: bool,
    /// 剧集查询失败时返回错误而不是写出整季缺失。
    pub raise_on_query_failure: bool,
    /// 剧集识别失败或媒体信息没有目标季时返回 [`ExistenceError::Unknown`]。Python 前者返回空缺集，后者因没有可
    /// 比较的季而判定为已存在；据此完成订阅会误删，完成判断须打开本项。
    pub strict: bool,
}

fn json_text(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => Some(mp_media::text::py_str(other)),
    }
}

/// `MediaInfo.seasons`：`{季号: [集号]}`，保持插入顺序，跳过无法解析的键与集号。
fn media_seasons(media: &MediaInfo) -> IndexMap<i64, Vec<i64>> {
    let mut seasons = IndexMap::new();
    if let Some(Value::Object(map)) = media.get("seasons") {
        for (key, value) in map {
            let Ok(season) = key.trim().parse::<i64>() else {
                continue;
            };
            let episodes = match value {
                Value::Array(items) => items.iter().filter_map(Value::as_i64).collect(),
                _ => Vec::new(),
            };
            seasons.insert(season, episodes);
        }
    }
    seasons
}

fn media_season(media: &MediaInfo) -> Option<i64> {
    media.season().and_then(|value| match value {
        Value::Number(n) => n.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    })
}

fn item_query(media: &MediaInfo, identity: Option<&(String, String)>, tv: bool) -> ItemQuery {
    ItemQuery {
        server: None,
        mtype: Some(
            media
                .media_type()
                .map(|kind| kind.as_str().to_owned())
                .unwrap_or_default(),
        ),
        title: json_text(media.title()),
        year: json_text(media.year()),
        media_source: identity.map(|(source, _)| source.clone()),
        media_id: identity.map(|(_, id)| id.clone()),
        season: if tv { media_season(media) } else { None },
    }
}

/// `_whole_season_missing`：一季完全未入库时的缺集列表；空列表表示按整季处理。
#[must_use]
pub fn whole_season_missing(episodes: &[i64], total: i64, episode_end: i64) -> Vec<i64> {
    let (Some(&first), Some(&last)) = (episodes.iter().min(), episodes.iter().max()) else {
        return Vec::new();
    };
    if episode_end != 0 {
        if episode_end < last || (first != 1 && episode_end == last) {
            return (first..=episode_end).collect();
        }
        return Vec::new();
    }
    let len = i64::try_from(episodes.len()).unwrap_or(i64::MAX);
    if total >= len {
        return Vec::new();
    }
    let mut sorted = episodes.to_vec();
    sorted.sort_unstable();
    sorted.truncate(usize::try_from(total).unwrap_or(0));
    match sorted.last() {
        Some(&end) if end == total => sorted,
        _ => Vec::new(),
    }
}

/// `_media_exists_with_server_cache`：按媒体服务器隔离缓存条目，并合并各服务器已确认存在的剧集。
async fn media_exists_with_server_cache(
    source: &dyn ExistenceSource,
    media: &MediaInfo,
    query: &ItemQuery,
    raise_on_query_failure: bool,
) -> Result<Option<ExistingMedia>, ExistenceError> {
    let servers: Vec<String> = source
        .server_names()
        .into_iter()
        .filter(|name| !name.is_empty())
        .collect();
    if servers.is_empty() {
        let itemid = source
            .get_item_id(query)
            .await
            .map_err(ExistenceError::Cache)?;
        return Ok(source
            .media_exists(media, itemid.as_deref(), None, raise_on_query_failure)
            .await?);
    }
    let is_tv = media.media_type() == Some(MediaType::Tv);
    let mut combined = false;
    let mut seasons: IndexMap<i64, BTreeSet<i64>> = IndexMap::new();
    let mut failed: Vec<String> = Vec::new();
    for server in &servers {
        let scoped = ItemQuery {
            server: Some(server.clone()),
            ..query.clone()
        };
        let itemid = source
            .get_item_id(&scoped)
            .await
            .map_err(ExistenceError::Cache)?;
        let Ok(exists) = source
            .media_exists(
                media,
                itemid.as_deref(),
                Some(server),
                raise_on_query_failure,
            )
            .await
        else {
            // 收集失败并继续查询其余服务器；严格口径不能据部分结果推断缺集。
            failed.push(server.clone());
            continue;
        };
        if let Some(exists) = exists {
            if !is_tv {
                return Ok(Some(exists));
            }
            combined = true;
            for (season, episodes) in exists.seasons {
                seasons.entry(season).or_default().extend(episodes);
            }
        }
    }
    if !failed.is_empty() && raise_on_query_failure {
        return Err(MediaServerQueryError(format!(
            "媒体库查询失败，未能确认 {} 是否已入库：{}",
            media_title_year(media),
            failed.join(", ")
        ))
        .into());
    }
    Ok(combined.then(|| ExistingMedia {
        seasons: seasons
            .into_iter()
            .map(|(season, episodes)| (season, episodes.into_iter().collect()))
            .collect(),
    }))
}

/// 一季的缺集、起始集与有效总集数；已全部入库时为 `None`。
fn season_lack(
    season: i64,
    episodes: &[i64],
    exist: Option<&Vec<i64>>,
    options: &NoExistsOptions,
) -> Option<(Vec<i64>, i64, i64)> {
    let mut first = episodes.iter().copied().min().unwrap_or_default();
    let total_override = options.totals.get(&season).copied().unwrap_or(0).max(0);
    let season_total = if total_override != 0 {
        total_override
    } else {
        i64::try_from(episodes.len()).unwrap_or(i64::MAX)
    };
    let episode_end = if options.totals_are_episode_numbers && total_override >= first {
        total_override
    } else {
        0
    };
    let lack = match exist.filter(|items| !items.is_empty()) {
        Some(exist) => {
            let exist: BTreeSet<i64> = exist.iter().copied().collect();
            let target: BTreeSet<i64> = if total_override != 0 {
                let end = if episode_end != 0 {
                    episode_end
                } else {
                    first + season_total - 1
                };
                (first..=end).collect()
            } else {
                episodes.iter().copied().collect()
            };
            let lack: Vec<i64> = target.difference(&exist).copied().collect();
            first = *lack.first()?;
            lack
        }
        None => whole_season_missing(episodes, season_total, episode_end),
    };
    Some((lack, first, season_total))
}

/// `_target_season_episodes_unknown`：识别结果里没有季集信息，或者缺少元数据指定季的分集。
///
/// 数据源请求失败、超时或剧集组没有分集时会这样，此时无法判断目标季是否已下载完成，不能当作已全部入库。
fn target_season_episodes_unknown(media: &MediaInfo, meta: &MetaInfo) -> bool {
    let seasons = media_seasons(media);
    if seasons.is_empty() {
        return true;
    }
    if meta.sea().is_empty() {
        return false;
    }
    meta.season_list()
        .iter()
        .any(|season| seasons.get(season).is_none_or(Vec::is_empty))
}

/// `get_no_exists_info`：查询媒体库，电影返回是否存在；电视剧同时返回不存在的季集（叠加在传入的
/// `no_exists` 上）。
///
/// 返回 `(当前媒体是否已存在, 缺集字典)`；与 Python 一样，电影与识别失败时返回空字典，电视剧缺少有效身份时
/// 原样返回传入字典。
///
/// # Errors
///
/// 剧集查询失败且 `raise_on_query_failure` 为真、条目缓存查询失败，或 `strict` 时缺集未知。
pub async fn get_no_exists_info(
    source: &dyn ExistenceSource,
    meta: &MetaInfo,
    media: &MediaInfo,
    no_exists: NoExists,
    options: &NoExistsOptions,
) -> Result<(bool, NoExists), ExistenceError> {
    let identity = media.identity();
    let media_key = identity
        .as_ref()
        .map(|(source, id)| build_media_key(Some(source), Some(id)))
        .unwrap_or_default();
    let media_type = media.media_type();
    if media_type == Some(MediaType::Tv) && media_key.is_empty() {
        error!("电视剧缺集检查需要有效的 media_source 和 media_id");
        return Ok((false, no_exists));
    }
    let mut no_exists = no_exists;

    if media_type == Some(MediaType::Movie) {
        let query = item_query(media, identity.as_ref(), false);
        let exists = media_exists_with_server_cache(source, media, &query, false).await?;
        if exists.is_some() {
            info!("媒体库中已存在电影：{}", media_title_year(media));
            return Ok((true, NoExists::new()));
        }
        return Ok((false, NoExists::new()));
    }

    // 请求中的季信息可能来自默认排序，选择剧集组后必须按该组重新识别。
    let episode_group = json_text(media.get("episode_group")).filter(|g| !g.is_empty());
    let mut media = std::borrow::Cow::Borrowed(media);
    if episode_group.is_some() || target_season_episodes_unknown(&media, meta) {
        let (source_name, media_id) = identity.clone().unwrap_or_default();
        let Some(recognized) = source
            .recognize_media(
                media_type,
                &source_name,
                &media_id,
                episode_group.as_deref(),
            )
            .await
        else {
            error!("媒体信息识别失败！");
            if options.strict {
                return Err(ExistenceError::Unknown("媒体信息识别失败".into()));
            }
            return Ok((false, NoExists::new()));
        };
        if target_season_episodes_unknown(&recognized, meta) {
            error!(
                "媒体信息中没有目标季的季集信息：{}",
                media_title_year(&recognized)
            );
            if options.strict {
                return Err(ExistenceError::Unknown(
                    "媒体信息中没有目标季的季集信息".into(),
                ));
            }
            return Ok((false, NoExists::new()));
        }
        media = std::borrow::Cow::Owned(recognized);
    }
    let restrict = !meta.sea().is_empty();
    let meta_seasons = meta.season_list();
    let seasons = media_seasons(&media);
    if options.strict {
        let known = |season: &i64| seasons.get(season).is_some_and(|items| !items.is_empty());
        if restrict && !meta_seasons.iter().all(known) {
            return Err(ExistenceError::Unknown("媒体信息中没有目标季".into()));
        }
        if !restrict && !seasons.keys().any(known) {
            return Err(ExistenceError::Unknown("媒体信息中没有分集信息".into()));
        }
    }
    let query = item_query(&media, identity.as_ref(), true);
    let exists_tvs =
        media_exists_with_server_cache(source, &media, &query, options.raise_on_query_failure)
            .await?;
    let empty = IndexMap::new();
    let existing = exists_tvs.as_ref().map_or(&empty, |e| &e.seasons);
    for (season, episodes) in seasons {
        if episodes.is_empty() || (restrict && !meta_seasons.contains(&season)) {
            continue;
        }
        let Some((lack, first, season_total)) =
            season_lack(season, &episodes, existing.get(&season), options)
        else {
            continue;
        };
        if media_key.is_empty() {
            continue;
        }
        no_exists.entry(media_key.clone()).or_default().insert(
            season,
            NotExistMediaInfo {
                season: Some(season),
                episodes: lack,
                total_episode: Some(season_total),
                start_episode: Some(first),
                require_complete_coverage: false,
            },
        );
    }
    if exists_tvs.is_some() && !no_exists.is_empty() {
        debug!("媒体库中已存在部分剧集，缺失：{no_exists:?}");
    }
    Ok((exists_tvs.is_some() && no_exists.is_empty(), no_exists))
}

/// 条目缓存命中的条目；编号只在所属服务器内唯一，两者取自同一条记录（Python `MediaServerItemRef`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRef {
    /// 媒体服务器配置名称；旧缓存缺少名称时为空串。
    pub server: String,
    /// 条目编号。
    pub item_id: String,
}

/// 媒体服务器条目缓存（Python `MediaServerOper.exists`/`get_item_id`/`async_get_item_ref`，读
/// `mediaserveritem` 表）。
#[derive(Debug, Clone)]
pub struct MediaServerItemCache {
    pool: PgPool,
}

struct ItemRow {
    server: Option<String>,
    item_id: Option<String>,
    media_source: Option<String>,
    media_id: Option<String>,
    seasoninfo: Option<Value>,
}

type RawRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl From<RawRow> for ItemRow {
    fn from((server, item_id, media_source, media_id, seasoninfo): RawRow) -> Self {
        Self {
            server,
            item_id,
            media_source,
            media_id,
            seasoninfo: seasoninfo.and_then(|text| serde_json::from_str(&text).ok()),
        }
    }
}

fn contains_season(row: &ItemRow, season: i64) -> bool {
    matches!(&row.seasoninfo, Some(Value::Object(map)) if map.contains_key(&season.to_string()))
}

/// `_select_cross_source_item`：跨来源候选必须指向同一身份；有季号时优先选包含该季的条目。
fn select_cross_source(rows: Vec<ItemRow>, season: Option<i64>) -> Option<ItemRow> {
    let identities: BTreeSet<(String, String)> = rows
        .iter()
        .filter_map(|row| {
            let source = row.media_source.clone().filter(|s| !s.is_empty())?;
            let id = row.media_id.clone().filter(|s| !s.is_empty())?;
            Some((source, id))
        })
        .collect();
    if identities.len() > 1 {
        return None;
    }
    match season {
        Some(season) => rows.into_iter().find(|row| contains_season(row, season)),
        None => rows.into_iter().next(),
    }
}

fn present(text: Option<&String>) -> Option<&str> {
    text.map(String::as_str).filter(|t| !t.is_empty())
}

type Condition<'a> = (&'static str, Option<&'a str>);

/// 追加值非空的条件。
fn extend_present<'a>(conditions: &mut Vec<Condition<'a>>, optional: &[Condition<'a>]) {
    conditions.extend(
        optional
            .iter()
            .filter(|(_, value)| value.is_some_and(|v| !v.is_empty())),
    );
}

/// 按条件拼出 `mediaserveritem` 查询（条件按字符串绑定，`None` 为 `IS NULL`），`cross_source` 加跨来源回退的
/// 来源条件。
fn item_statement(
    conditions: &[Condition<'_>],
    cross_source: Option<&str>,
    order: bool,
) -> (String, Vec<String>) {
    use std::fmt::Write as _;
    let mut sql =
        "SELECT server, item_id, media_source, media_id, seasoninfo::text FROM mediaserveritem \
         WHERE TRUE"
            .to_owned();
    let mut binds: Vec<String> = Vec::new();
    for (column, value) in conditions {
        let Some(value) = value else {
            let _ = write!(sql, " AND {column} IS NULL");
            continue;
        };
        binds.push((*value).to_owned());
        let _ = write!(sql, " AND {column} = ${}", binds.len());
    }
    if let Some(source) = cross_source {
        binds.push(source.to_owned());
        let _ = write!(
            sql,
            " AND (media_source IS NULL OR media_source != ${})",
            binds.len()
        );
    }
    if order {
        sql.push_str(" ORDER BY id");
    }
    (sql, binds)
}

async fn fetch_items(
    conn: &mut sqlx::PgConnection,
    (sql, binds): (String, Vec<String>),
) -> Result<Vec<ItemRow>, sqlx::Error> {
    let mut statement = sqlx::query_as::<_, RawRow>(sqlx::AssertSqlSafe(sql));
    for value in binds {
        statement = statement.bind(value);
    }
    Ok(statement
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(ItemRow::from)
        .collect())
}

impl MediaServerItemCache {
    /// 由连接池构造。
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// `get_item_id`：匹配条目的编号，规则见 [`Self::get_item_ref`]。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn get_item_id(&self, query: &ItemQuery) -> Result<Option<String>, sqlx::Error> {
        Ok(self.get_item_ref(query).await?.map(|item| item.item_id))
    }

    /// `get_item_ref`：来源身份优先，未命中时按标题与年份跨来源回退；没有身份时按标题查询；带季号时要求条目
    /// 包含该季。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn get_item_ref(&self, query: &ItemQuery) -> Result<Option<ItemRef>, sqlx::Error> {
        let mut conn = self.pool.acquire().await?;
        let title = present(query.title.as_ref());
        let year = present(query.year.as_ref());
        let mtype = ("item_type", query.mtype.as_deref());
        let server = ("server", present(query.server.as_ref()));
        let item = if let (Some(source), Some(id)) = (
            present(query.media_source.as_ref()),
            present(query.media_id.as_ref()),
        ) {
            let mut conditions = vec![
                ("media_source", Some(source)),
                ("media_id", Some(id)),
                mtype,
            ];
            extend_present(&mut conditions, &[server]);
            let exact = fetch_items(&mut conn, item_statement(&conditions, None, false))
                .await?
                .into_iter()
                .next();
            if exact.is_none() && title.is_some() && year.is_some() {
                // 媒体库只保存一个主来源，非主来源卡片需要标题和年份兜底。
                let mut conditions = vec![("title", title), ("year", year)];
                extend_present(&mut conditions, &[mtype, server]);
                let rows =
                    fetch_items(&mut conn, item_statement(&conditions, Some(source), true)).await?;
                select_cross_source(rows, query.season)
            } else {
                exact
            }
        } else if title.is_some() {
            let mut conditions = vec![("title", title)];
            extend_present(&mut conditions, &[mtype, ("year", year), server]);
            fetch_items(&mut conn, item_statement(&conditions, None, false))
                .await?
                .into_iter()
                .next()
        } else {
            None
        };
        Ok(item
            .filter(|item| {
                query
                    .season
                    .is_none_or(|season| contains_season(item, season))
            })
            .map(|item| ItemRef {
                server: item.server.unwrap_or_default(),
                item_id: item.item_id.unwrap_or_else(|| "None".to_owned()),
            }))
    }
}

#[cfg(test)]
mod tests {
    use mp_meta::{ParseOptions, ParseOptionsInput, parse_metainfo};
    use mp_recognize::MediaInfo;
    use serde_json::json;

    use super::{target_season_episodes_unknown, whole_season_missing};

    #[test]
    fn target_season_without_episodes_is_unknown() {
        let media = |seasons| {
            MediaInfo::from_dict(
                json!({"type": "电视剧", "title": "Show", "seasons": seasons})
                    .as_object()
                    .unwrap(),
            )
            .unwrap()
        };
        let options = ParseOptions::from_input(ParseOptionsInput::default());
        let season = |title| parse_metainfo(title, None, None, &options);
        let known = media(json!({"1": [1, 2], "2": []}));
        assert!(!target_season_episodes_unknown(&known, &season("Show S01")));
        assert!(target_season_episodes_unknown(&known, &season("Show S02")));
        assert!(target_season_episodes_unknown(&known, &season("Show S03")));
        assert!(target_season_episodes_unknown(
            &known,
            &season("Show S01-S02")
        ));
        assert!(!target_season_episodes_unknown(&known, &season("Show")));
        assert!(target_season_episodes_unknown(
            &media(json!({})),
            &season("Show")
        ));
    }

    #[test]
    fn whole_season_targets() {
        // 末集号裁短本季
        assert_eq!(whole_season_missing(&[1, 2, 3, 4, 5], 3, 3), vec![1, 2, 3]);
        // 末集号覆盖全季：整季
        assert!(whole_season_missing(&[1, 2, 3], 3, 3).is_empty());
        // 累计编号恰好覆盖整季
        assert_eq!(
            whole_season_missing(&[13, 14, 15], 15, 15),
            vec![13, 14, 15]
        );
        // 仅集数，季初连续
        assert_eq!(whole_season_missing(&[1, 2, 3, 4], 2, 0), vec![1, 2]);
        // 仅集数，口径不一致
        assert!(whole_season_missing(&[3, 4, 5, 6], 2, 0).is_empty());
        assert!(whole_season_missing(&[1, 2], 4, 0).is_empty());
    }
}
