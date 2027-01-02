//! 订阅列表、存在性和跨来源身份查询（Python `app/application/subscription/query.py`）。

use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_media::text::{is_py_space, py_str, truthy};
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{normalize_source_value, resolve_values};
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};

use crate::error::SubscribeResult;
use crate::lookup::{IdentityLookup, IdentityProjector};
use crate::model::{SubscriptionIdentity, SubscriptionSnapshot};
use crate::priority::TV;
use crate::repository::{self, SubscriptionFilter};
use crate::view::public_view;
use crate::{history, model};

/// 公开视图（字段顺序同 Python 响应模型）。
pub type View = Map<String, Value>;

/// 旧来源关键字中的标识字段及其来源（`_LEGACY_ID_FIELDS`）。
const LEGACY_ID_FIELDS: [(&str, &str); 6] = [
    ("tmdbid", "themoviedb"),
    ("doubanid", "douban"),
    ("bangumiid", "bangumi"),
    ("anilistid", "anilist"),
    ("imdbid", "imdb"),
    ("tvdbid", "tvdb"),
];

/// 一次请求内的订阅查询；候选列表与身份投影只在本实例内缓存。
pub struct SubscriptionQuery {
    pool: PgPool,
    lookup: IdentityLookup,
    records: Option<Vec<SubscriptionSnapshot>>,
}

impl std::fmt::Debug for SubscriptionQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionQuery").finish_non_exhaustive()
    }
}

fn views<'a>(
    records: impl IntoIterator<Item = &'a SubscriptionSnapshot>,
) -> SubscribeResult<Vec<View>> {
    records
        .into_iter()
        .map(|record| public_view(&record.to_dict()))
        .collect()
}

fn strip(text: Option<&str>) -> &str {
    text.unwrap_or_default().trim_matches(is_py_space)
}

impl SubscriptionQuery {
    /// 以连接池与身份投影端口构造。
    #[must_use]
    pub fn new(pool: PgPool, projector: Arc<dyn IdentityProjector>) -> Self {
        Self {
            pool,
            lookup: IdentityLookup::new(projector),
            records: None,
        }
    }

    /// 按用户和可选窗口读取公开订阅；`username` 为 `None` 或空串时不限用户。
    ///
    /// # Errors
    ///
    /// 数据库错误或存储值无法投影。
    pub async fn list_public(
        &self,
        username: Option<&str>,
        page: Option<i64>,
        count: Option<i64>,
    ) -> SubscribeResult<Vec<View>> {
        let mut conn = self.pool.acquire().await?;
        let filter = SubscriptionFilter {
            username,
            ..SubscriptionFilter::default()
        };
        views(&repository::list(&mut conn, &filter, page, count).await?)
    }

    /// 与 [`Self::list_public`] 相同范围的总数。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn count_public(&self, username: Option<&str>) -> SubscribeResult<i64> {
        let mut conn = self.pool.acquire().await?;
        let filter = SubscriptionFilter {
            username,
            ..SubscriptionFilter::default()
        };
        repository::count(&mut conn, &filter).await
    }

    /// 按主键读取公开订阅。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn get_public(&self, subscribe_id: i64) -> SubscribeResult<Option<View>> {
        let mut conn = self.pool.acquire().await?;
        repository::get(&mut conn, subscribe_id)
            .await?
            .map(|record| public_view(&record.to_dict()))
            .transpose()
    }

    /// 按媒体身份读取公开订阅。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn list_by_media_identity(
        &self,
        media_source: &str,
        media_id: &str,
    ) -> SubscribeResult<Vec<View>> {
        if let Some(records) = &self.records {
            let media_id = mp_recognize::identity::py_strip(media_id);
            return views(records.iter().filter(|record| {
                !media_source.is_empty()
                    && !media_id.is_empty()
                    && record.media_source.as_deref() == Some(media_source)
                    && record.media_id.as_deref() == Some(media_id)
            }));
        }
        let mut conn = self.pool.acquire().await?;
        views(&repository::list_by_media_identity(&mut conn, media_source, media_id).await?)
    }

    /// 通过共同 TMDB 身份读取其他来源的订阅；投影前先限制用户可见范围，管理员传 `None`。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn list_by_projected_identity(
        &mut self,
        identity: &SubscriptionIdentity,
        username: Option<&str>,
    ) -> SubscribeResult<Vec<View>> {
        self.preload().await?;
        let records = self.records.as_deref().unwrap_or_default();
        views(&self.lookup.find(identity, records, username).await)
    }

    /// 一次读入全部订阅，之后的查询都在内存里比对；连续查询很多条目时先调用。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn preload(&mut self) -> SubscribeResult<()> {
        if self.records.is_none() {
            let mut conn = self.pool.acquire().await?;
            let filter = SubscriptionFilter::default();
            self.records = Some(repository::list(&mut conn, &filter, None, None).await?);
        }
        Ok(())
    }

    /// 按影视类型、标题和年份读取跨来源订阅：年份精确一致的在前，其后是没有年份的。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn list_by_video_metadata(
        &self,
        title: &str,
        year: Option<&str>,
        media_type: MediaType,
        season: Option<i64>,
    ) -> SubscribeResult<Vec<View>> {
        if !matches!(media_type, MediaType::Movie | MediaType::Tv) {
            return Ok(Vec::new());
        }
        let found;
        let mut records: Vec<&SubscriptionSnapshot> = if let Some(records) = &self.records {
            let wanted = |r: &&SubscriptionSnapshot| {
                r.name == title && season.is_none_or(|s| r.season == Some(s))
            };
            records.iter().filter(wanted).collect()
        } else {
            let mut conn = self.pool.acquire().await?;
            found = repository::list_by_title(&mut conn, title, season).await?;
            found.iter().collect()
        };
        records.retain(|r| r.media_type.as_deref() == Some(media_type.as_str()));
        let expected = strip(year);
        let exact = records
            .iter()
            .copied()
            .filter(|r| !expected.is_empty() && strip(r.year.as_deref()) == expected);
        let unknown = records
            .iter()
            .copied()
            .filter(|r| strip(r.year.as_deref()).is_empty());
        views(exact.chain(unknown))
    }

    /// 分页读取公开订阅历史；电视剧的总集数与缺失集数显示为 0，已完成集数按原值派生。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn list_history(
        &self,
        media_type: &str,
        username: Option<&str>,
        page: i64,
        count: i64,
    ) -> SubscribeResult<Vec<View>> {
        let mut conn = self.pool.acquire().await?;
        let username = username.filter(|name| !name.is_empty());
        let records: Vec<model::SubscriptionHistorySnapshot> =
            history::list(&mut conn, media_type, username, page, count).await?;
        records
            .iter()
            .map(|record| {
                let mut view = public_view(&record.to_dict())?;
                if view.get("type").and_then(Value::as_str) == Some(TV) {
                    view.insert("total_episode".into(), 0.into());
                    view.insert("lack_episode".into(), 0.into());
                }
                Ok(view)
            })
            .collect()
    }

    /// 与 [`Self::list_history`] 相同范围的总数。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn count_history(
        &self,
        media_type: &str,
        username: Option<&str>,
    ) -> SubscribeResult<i64> {
        let mut conn = self.pool.acquire().await?;
        let username = username.filter(|name| !name.is_empty());
        history::count(&mut conn, media_type, username).await
    }

    /// 按识别结果的身份、季与剧集组判断订阅是否存在。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn exists(
        &self,
        media: &MediaInfo,
        meta: Option<&MetaInfo>,
    ) -> SubscribeResult<bool> {
        let Some((media_source, media_id)) =
            resolve_values(media.get("media_source"), media.get("media_id"))
        else {
            return Ok(false);
        };
        let text = |field: &str| media.get(field).and_then(Value::as_str).map(str::to_owned);
        let identity = SubscriptionIdentity {
            media_source,
            media_id,
            media_type: text("type"),
            season: meta.and_then(|meta| meta.begin_season),
            episode_group: text("episode_group"),
        };
        let mut conn = self.pool.acquire().await?;
        repository::exists(&mut conn, &identity).await
    }

    /// 从已解析的来源关键字筛出稳定身份并读取订阅；兼容旧的 `tmdbid`、`doubanid` 等字段。
    ///
    /// # Errors
    ///
    /// 同 [`Self::list_public`]。
    pub async fn get_by_source(
        &self,
        keyword: &Map<String, Value>,
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        let Some(identity) = source_identity(keyword) else {
            return Ok(None);
        };
        let mut conn = self.pool.acquire().await?;
        repository::get_by(&mut conn, &identity).await
    }
}

/// 按下载来源反查订阅的自定义识别词（按换行拆分）；`source` 为下载记录里的来源文本。不是订阅来源、订阅已不存在或没有
/// 识别词时为 `None`（Python `SubscribeChain.get_subscribe_by_source` 的整理用法）。
///
/// # Errors
///
/// 数据库错误。
pub async fn custom_words_by_source(
    conn: &mut PgConnection,
    source: &str,
) -> SubscribeResult<Option<Vec<String>>> {
    let keyword = crate::policy::parse_source_keyword(source);
    let Some(identity) = keyword.as_ref().and_then(source_identity) else {
        return Ok(None);
    };
    let words = repository::get_by(conn, &identity)
        .await?
        .and_then(|subscribe| subscribe.custom_words)
        .filter(|words| !words.is_empty());
    Ok(words.map(|words| words.split('\n').map(str::to_owned).collect()))
}

/// 来源标识是否有效（`media_id not in (None, "", 0, "0")`）。
fn valid_id(value: Option<&Value>) -> bool {
    truthy(value) && value.and_then(Value::as_str) != Some("0")
}

/// 从来源关键字解析订阅身份；缺少类型或有效身份时为 `None`。
fn source_identity(keyword: &Map<String, Value>) -> Option<SubscriptionIdentity> {
    let mut source = keyword.get("media_source").cloned();
    let mut media_id = keyword.get("media_id").cloned();
    if !truthy(source.as_ref()) || !valid_id(media_id.as_ref()) {
        let (field, legacy) = LEGACY_ID_FIELDS
            .iter()
            .find(|(field, _)| valid_id(keyword.get(*field)))?;
        source = Some(Value::from(*legacy));
        media_id = Some(Value::from(py_str(&keyword[*field])));
    }
    let media_type = keyword
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())?;
    let media_id = match media_id? {
        Value::String(text) => text,
        Value::Bool(_) => "True".to_owned(),
        Value::Number(number) if !number.is_f64() => number.to_string(),
        _ => return None,
    };
    Some(SubscriptionIdentity {
        media_source: normalize_source_value(source.filter(Value::is_string).as_ref())?,
        media_id,
        media_type: Some(media_type.to_owned()),
        season: keyword.get("season").and_then(Value::as_i64),
        episode_group: keyword
            .get("episode_group")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// 解析已存储的时间文本：带偏移的按该偏移，没有时区的按本地时间；无法解析时为 `None`。
pub(crate) fn parse_stored_time(text: &str, zone: &TimeZone) -> Option<Timestamp> {
    if let Ok(timestamp) = text.parse::<Timestamp>() {
        return Some(timestamp);
    }
    let local: DateTime = text.parse().ok()?;
    zone.to_timestamp(local).ok()
}

/// 按最近一次主动搜索计算定时搜索是否到期；没有搜索记录时以本地创建时间起算
/// （Python `subscription_search_due`）。只有订阅中与待定状态参与定时搜索。
#[must_use]
pub fn subscription_search_due(
    subscribe: &SubscriptionSnapshot,
    default_interval_hours: i64,
    now: Timestamp,
    zone: &TimeZone,
) -> bool {
    if !matches!(subscribe.state.as_str(), "R" | "P") {
        return false;
    }
    let filled = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
    let Some(previous) = filled(&subscribe.last_search).or_else(|| filled(&subscribe.date)) else {
        return true;
    };
    let Some(started) = parse_stored_time(&previous, zone) else {
        return true;
    };
    let hours = subscribe
        .search_interval
        .filter(|hours| *hours != 0)
        .unwrap_or(default_interval_hours);
    started
        .checked_add(jiff::SignedDuration::from_hours(hours))
        .is_ok_and(|due| now >= due)
}
