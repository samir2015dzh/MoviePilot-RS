//! 非 TMDB 来源到 TMDB 的共享关系（Python `app/schemas/mapping.py`、`app/application/server/mapping.py`）。
//!
//! 只描述“原来源身份 → TMDB 身份”的单向关系，不含媒体详情：
//! - [`client`]：中心服务的共享关系客户端（查询与上报）；
//! - [`lookup`]：详情页按需查找的进程内协调；
//! - [`tasks`]：两者的后台任务登记。

pub mod client;
pub mod lookup;
pub mod tasks;

use std::future::Future;
use std::pin::Pin;

use mp_meta::MediaType;
use serde_json::{Map, Value, json};

use crate::identity::{TMDB, normalize_source};

/// 媒体标识的最大字符数。
pub const MAX_ID_LENGTH: usize = 256;
/// 季号上限。
pub const MAX_SEASON: i64 = 10_000;
/// TMDB 标识上限。
pub const MAX_TMDB_ID: i64 = 2_147_483_647;

/// 端口方法返回的异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 关系里的影视类型（`movie`/`tv`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappingKind {
    /// 电影
    Movie,
    /// 电视剧
    Tv,
}

impl MappingKind {
    /// 协议取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }

    /// 解析协议取值（区分大小写，不去空白）。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "movie" => Some(Self::Movie),
            "tv" => Some(Self::Tv),
            _ => None,
        }
    }

    /// 由媒体类型换算；电影、电视剧之外为 `None`。
    #[must_use]
    pub const fn from_media_type(media_type: MediaType) -> Option<Self> {
        match media_type {
            MediaType::Movie => Some(Self::Movie),
            MediaType::Tv => Some(Self::Tv),
            _ => None,
        }
    }

    /// 对应的媒体类型。
    #[must_use]
    pub const fn media_type(self) -> MediaType {
        match self {
            Self::Movie => MediaType::Movie,
            Self::Tv => MediaType::Tv,
        }
    }
}

/// 用原来源身份、可选类型与季号定位已有关系（`MediaMappingQuery`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaMappingQuery {
    media_source: String,
    media_id: String,
    kind: Option<MappingKind>,
    season: Option<i64>,
}

impl MediaMappingQuery {
    /// 校验并构造；来源无效或为 TMDB、标识为空或 `0` 或超长、季号越界时为 `None`。
    #[must_use]
    pub fn new(
        media_source: &str,
        media_id: &str,
        kind: Option<MappingKind>,
        season: Option<i64>,
    ) -> Option<Self> {
        let media_source = normalize_source(media_source).filter(|source| source != TMDB)?;
        let media_id = media_id.trim();
        if media_id.is_empty()
            || media_id == "0"
            || media_id.chars().count() > MAX_ID_LENGTH
            || season.is_some_and(|season| !(0..=MAX_SEASON).contains(&season))
        {
            return None;
        }
        Some(Self {
            media_source,
            media_id: media_id.to_owned(),
            kind,
            season,
        })
    }

    /// 规范来源。
    #[must_use]
    pub fn media_source(&self) -> &str {
        &self.media_source
    }

    /// 来源原生标识。
    #[must_use]
    pub fn media_id(&self) -> &str {
        &self.media_id
    }

    /// 原来源影视类型。
    #[must_use]
    pub const fn kind(&self) -> Option<MappingKind> {
        self.kind
    }

    /// 原来源季号。
    #[must_use]
    pub const fn season(&self) -> Option<i64> {
        self.season
    }

    /// 四个字段的 JSON 文本，用作缓存键：值经过转义，不同字段组合不会碰撞。
    #[must_use]
    pub fn cache_key(&self) -> String {
        json!({
            "media_source": self.media_source,
            "media_id": self.media_id,
            "type": self.kind.map(MappingKind::as_str),
            "season": self.season,
        })
        .to_string()
    }
}

/// 单向转换的原身份及对应的 TMDB 类型、标识与季号（`MediaMapping`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaMapping {
    query: MediaMappingQuery,
    kind: MappingKind,
    tmdb_id: i64,
    tmdb_kind: MappingKind,
    tmdb_season: Option<i64>,
}

impl MediaMapping {
    /// 校验并构造；`query` 没有类型时用 `tmdb_kind`。标识或季号越界、电影带季号时为 `None`。
    #[must_use]
    pub fn new(
        mut query: MediaMappingQuery,
        tmdb_id: i64,
        tmdb_kind: MappingKind,
        tmdb_season: Option<i64>,
    ) -> Option<Self> {
        let kind = query.kind.unwrap_or(tmdb_kind);
        query.kind = Some(kind);
        if !(1..=MAX_TMDB_ID).contains(&tmdb_id)
            || tmdb_season.is_some_and(|season| !(0..=MAX_SEASON).contains(&season))
            || (kind == MappingKind::Movie && query.season.is_some())
            || (tmdb_kind == MappingKind::Movie && tmdb_season.is_some())
        {
            return None;
        }
        Some(Self {
            query,
            kind,
            tmdb_id,
            tmdb_kind,
            tmdb_season,
        })
    }

    /// 校验外部响应里的关系（`MediaMapping.model_validate`）：多余字段、缺字段与类型不符都无效。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        const FIELDS: [&str; 7] = [
            "media_source",
            "media_id",
            "type",
            "season",
            "tmdb_id",
            "tmdb_type",
            "tmdb_season",
        ];
        let object = value.as_object()?;
        if object.keys().any(|key| !FIELDS.contains(&key.as_str())) {
            return None;
        }
        let kind = |name: &str| MappingKind::parse(object.get(name)?.as_str()?);
        let query = MediaMappingQuery::new(
            object.get("media_source")?.as_str()?,
            object.get("media_id")?.as_str()?,
            Some(kind("type")?),
            optional_int(object, "season")?,
        )?;
        Self::new(
            query,
            optional_int(object, "tmdb_id")??,
            kind("tmdb_type")?,
            optional_int(object, "tmdb_season")?,
        )
    }

    /// 原来源身份、类型与季号（类型必有值）。
    #[must_use]
    pub fn query(&self) -> &MediaMappingQuery {
        &self.query
    }

    /// TMDB 标识。
    #[must_use]
    pub const fn tmdb_id(&self) -> i64 {
        self.tmdb_id
    }

    /// TMDB 电影或剧集类型。
    #[must_use]
    pub const fn tmdb_kind(&self) -> MappingKind {
        self.tmdb_kind
    }

    /// TMDB 季号；电影或未知为 `None`。
    #[must_use]
    pub const fn tmdb_season(&self) -> Option<i64> {
        self.tmdb_season
    }

    /// 全部七个字段（响应体与上报内容相同）。
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "media_source": self.query.media_source,
            "media_id": self.query.media_id,
            "type": self.kind.as_str(),
            "season": self.query.season,
            "tmdb_id": self.tmdb_id,
            "tmdb_type": self.tmdb_kind.as_str(),
            "tmdb_season": self.tmdb_season,
        })
    }

    /// 关系是否属于 `query` 询问的条目；中心服务可能返回季号未知的整剧关系。
    #[must_use]
    pub fn matches(&self, query: &MediaMappingQuery) -> bool {
        self.query.media_source == query.media_source
            && self.query.media_id == query.media_id
            && query.kind.is_none_or(|kind| kind == self.kind)
            && (query.season.is_none()
                || self.query.season.is_none()
                || self.query.season == query.season)
    }
}

/// 可空整数字段：缺失或 `null` 为 `Some(None)`，无法转换为 `None`。
#[allow(clippy::option_option)] // 外层表示校验是否通过，内层是字段本身的可空值
fn optional_int(object: &Map<String, Value>, name: &str) -> Option<Option<i64>> {
    match object.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(value) => lax_int(value).map(Some),
    }
}

/// pydantic 宽松整数：整数、整值浮点数、布尔与十进制字符串（可带全 0 的小数部分）。
pub(crate) fn lax_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64().or_else(|| {
            let float = number.as_f64()?;
            #[allow(clippy::cast_possible_truncation)] // 已限定为 i64 范围内的整值
            (float.fract() == 0.0 && float.abs() < 9.2e18).then_some(float as i64)
        }),
        Value::String(text) => {
            let text = text.trim();
            mp_media::text::parse_py_int(text).or_else(|| {
                let (integer, fraction) = text.split_once('.')?;
                (!fraction.is_empty() && fraction.bytes().all(|b| b == b'0'))
                    .then(|| mp_media::text::parse_py_int(integer))?
            })
        }
        _ => None,
    }
}

/// 共享关系端口（`MediaMappingPort`）：生产实现是 [`client::MediaMappingClient`]，测试换成替身。
pub trait MediaMappingPort: Send + Sync + std::fmt::Debug {
    /// 查询已有关系；未启用、未命中或服务故障都为 `None`。
    fn query<'a>(&'a self, query: &'a MediaMappingQuery) -> BoxFuture<'a, Option<MediaMapping>>;

    /// 后台共享一条成功转换得到的关系，不等待结果。
    fn share(&self, mapping: MediaMapping);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(kind: Option<MappingKind>, season: Option<i64>) -> MediaMappingQuery {
        MediaMappingQuery::new("douban", "1", kind, season).unwrap()
    }

    #[test]
    fn query_validation() {
        assert_eq!(
            MediaMappingQuery::new(" IMDB ", " tt1 ", None, None)
                .map(|q| (q.media_source, q.media_id)),
            Some(("imdb".to_owned(), "tt1".to_owned()))
        );
        for (source, id, season) in [
            ("tmdb", "1", None),
            ("1bad", "1", None),
            ("douban", " 0 ", None),
            ("douban", "  ", None),
            ("douban", "1", Some(-1)),
            ("douban", "1", Some(10_001)),
        ] {
            assert_eq!(
                MediaMappingQuery::new(source, id, None, season),
                None,
                "{source}:{id}"
            );
        }
        assert!(MediaMappingQuery::new("douban", &"长".repeat(256), None, None).is_some());
        assert!(MediaMappingQuery::new("douban", &"长".repeat(257), None, None).is_none());
    }

    #[test]
    fn mapping_rejects_movie_seasons() {
        use MappingKind::{Movie, Tv};
        assert!(MediaMapping::new(query(Some(Movie), Some(1)), 1, Movie, None).is_none());
        assert!(MediaMapping::new(query(Some(Tv), Some(1)), 1, Movie, Some(1)).is_none());
        assert!(MediaMapping::new(query(Some(Tv), Some(1)), 0, Tv, Some(1)).is_none());
        let mapping = MediaMapping::new(query(None, None), 5, Movie, None).unwrap();
        assert_eq!(mapping.to_value()["type"], "movie");
        assert_eq!(MediaMapping::from_value(&mapping.to_value()), Some(mapping));
    }

    #[test]
    fn external_values_are_strict_about_fields() {
        let valid = json!({"media_source": "Douban", "media_id": " 1 ", "type": "tv", "season": "2",
            "tmdb_id": 3.0, "tmdb_type": "tv", "tmdb_season": 1});
        let mapping = MediaMapping::from_value(&valid).unwrap();
        assert_eq!((mapping.tmdb_id(), mapping.query().season()), (3, Some(2)));
        for (key, value) in [
            ("extra", json!(1)),
            ("media_source", json!("tmdb")),
            ("media_id", json!(1)),
            ("type", json!(" tv")),
            ("type", json!(null)),
            ("season", json!(1.5)),
            ("tmdb_id", json!(null)),
            ("tmdb_id", json!(2_147_483_648_i64)),
            ("tmdb_type", json!("movie")),
        ] {
            let mut item = valid.clone();
            item[key] = value;
            assert_eq!(MediaMapping::from_value(&item), None, "{item}");
        }
    }

    #[test]
    fn mapping_matches_its_query() {
        let whole = MediaMapping::new(query(Some(MappingKind::Tv), None), 1, MappingKind::Tv, None)
            .unwrap();
        assert!(whole.matches(&query(None, Some(2))));
        assert!(!whole.matches(&query(Some(MappingKind::Movie), None)));
        let season = MediaMapping::new(
            query(Some(MappingKind::Tv), Some(1)),
            1,
            MappingKind::Tv,
            None,
        )
        .unwrap();
        assert!(season.matches(&query(Some(MappingKind::Tv), None)));
        assert!(!season.matches(&query(Some(MappingKind::Tv), Some(2))));
    }
}
