//! 媒体服务器统一模型（`app/schemas/mediaserver.py`、`app/schemas/dashboard.py` 的 `Statistic`、
//! `app/schemas/types.py` 的 `MediaSource`/`MediaType`）。
//!
//! 序列化结果与 pydantic `model_dump(mode="json")` 一致：字段顺序相同，未设置的可选字段为 `null`。

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::pyval::{PyErr, PyResult, lax_str, type_name};

/// 媒体主身份的数据来源（`MediaSource`，只含内置来源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MediaSource {
    /// TMDB
    Tmdb,
    /// 豆瓣
    Douban,
    /// Bangumi
    Bangumi,
    /// `AniList`
    AniList,
    /// `IMDb`
    Imdb,
    /// TVDB
    Tvdb,
}

impl MediaSource {
    /// 规范值（`MediaSource.value`）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "themoviedb",
            Self::Douban => "douban",
            Self::Bangumi => "bangumi",
            Self::AniList => "anilist",
            Self::Imdb => "imdb",
            Self::Tvdb => "tvdb",
        }
    }

    /// `normalize_media_source`：内置别名或规范值（去空白、不区分大小写）；无法识别时为 `None`。
    #[must_use]
    pub fn normalize(source: &str) -> Option<Self> {
        match source.trim().to_lowercase().as_str() {
            "tmdb" | "themoviedb" => Some(Self::Tmdb),
            "douban" => Some(Self::Douban),
            "bangumi" => Some(Self::Bangumi),
            "anilist" => Some(Self::AniList),
            "imdb" => Some(Self::Imdb),
            "tvdb" => Some(Self::Tvdb),
            _ => None,
        }
    }
}

impl fmt::Display for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for MediaSource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// 媒体条目的业务类型（`MediaType`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaType {
    /// 电影
    Movie,
    /// 电视剧
    Tv,
    /// 系列
    Collection,
    /// 未知
    Unknown,
}

impl MediaType {
    /// 中文取值（`MediaType.value`）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "电影",
            Self::Tv => "电视剧",
            Self::Collection => "系列",
            Self::Unknown => "未知",
        }
    }

    /// 按中文取值解析（`MediaType(value)`）。
    #[must_use]
    pub fn from_value(value: &str) -> Option<Self> {
        match value {
            "电影" => Some(Self::Movie),
            "电视剧" => Some(Self::Tv),
            "系列" => Some(Self::Collection),
            "未知" => Some(Self::Unknown),
            _ => None,
        }
    }
}

impl Serialize for MediaType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// 可选查询内容组（`MediaServerField`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MediaServerField {
    /// 条目所属媒体库或父目录
    Library,
    /// 原始语言标题
    OriginalTitle,
    /// 年份
    Year,
    /// 成对的媒体来源和来源标识
    Identity,
    /// 路径
    Path,
    /// 播放状态
    UserState,
    /// 图片
    Images,
    /// 数量统计
    Counts,
}

impl MediaServerField {
    /// 取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::OriginalTitle => "original_title",
            Self::Year => "year",
            Self::Identity => "identity",
            Self::Path => "path",
            Self::UserState => "user_state",
            Self::Images => "images",
            Self::Counts => "counts",
        }
    }

    /// 按取值解析。
    #[must_use]
    pub fn from_value(value: &str) -> Option<Self> {
        [
            Self::Library,
            Self::OriginalTitle,
            Self::Year,
            Self::Identity,
            Self::Path,
            Self::UserState,
            Self::Images,
            Self::Counts,
        ]
        .into_iter()
        .find(|f| f.as_str() == value)
    }
}

/// 查询投影（`MediaServerQueryOptions`）：`fields` 为 `None` 时保留原有请求与返回内容。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaServerQueryOptions {
    /// 所需内容组；`None` 保留原有内容，空集合只取操作必需的基础信息
    pub fields: Option<BTreeSet<MediaServerField>>,
}

impl MediaServerQueryOptions {
    /// 只取指定内容组。
    #[must_use]
    pub fn with_only(fields: impl IntoIterator<Item = MediaServerField>) -> Self {
        Self {
            fields: Some(fields.into_iter().collect()),
        }
    }

    /// 是否需要某个内容组（未指定投影时总是需要）。
    #[must_use]
    pub fn includes(&self, field: MediaServerField) -> bool {
        self.fields.as_ref().is_none_or(|f| f.contains(&field))
    }

    /// 补充内容组（`with_fields`）；未指定投影时原样返回。
    #[must_use]
    pub fn with_fields(&self, extra: &[MediaServerField]) -> Self {
        match &self.fields {
            None => self.clone(),
            Some(fields) => Self {
                fields: Some(
                    fields
                        .iter()
                        .copied()
                        .chain(extra.iter().copied())
                        .collect(),
                ),
            },
        }
    }
}

/// `Union[str, int]` 字段（pydantic smart 模式：文本保持文本，整数、`bool` 与整值浮点转为整数）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StrOrInt {
    /// 文本
    Str(String),
    /// 整数
    Int(i64),
}

impl StrOrInt {
    /// 按 pydantic 规则校验。
    pub fn validate(value: &Value) -> PyResult<Option<Self>> {
        match value {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(Self::Str(s.clone()))),
            Value::Bool(b) => Ok(Some(Self::Int(i64::from(*b)))),
            Value::Number(_) => crate::pyval::lax_int(value).map(|v| v.map(Self::Int)),
            other => Err(PyErr::validation(format!(
                "Input should be a valid string or integer, got {}",
                type_name(other)
            ))),
        }
    }

    /// 转为 JSON 值。
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Str(s) => Value::String(s.clone()),
            Self::Int(i) => Value::from(*i),
        }
    }
}

impl fmt::Display for StrOrInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(s) => f.write_str(s),
            Self::Int(i) => write!(f, "{i}"),
        }
    }
}

impl From<&str> for StrOrInt {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<i64> for StrOrInt {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl Serialize for StrOrInt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Str(s) => serializer.serialize_str(s),
            Self::Int(i) => serializer.serialize_i64(*i),
        }
    }
}

/// `Union[str, List[str]]` 字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum StrOrList {
    /// 文本
    Str(String),
    /// 文本列表
    List(Vec<String>),
}

impl StrOrList {
    /// 按 pydantic 规则校验。
    pub fn validate(value: &Value) -> PyResult<Option<Self>> {
        match value {
            Value::Array(_) => Ok(crate::pyval::lax_str_list(value)?.map(Self::List)),
            other => Ok(lax_str(other)?.map(Self::Str)),
        }
    }
}

/// 当前用户在媒体服务器中的条目状态（`MediaServerItemUserState`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MediaServerItemUserState {
    /// 已播放
    pub played: Option<bool>,
    /// 继续播放
    pub resume: Option<bool>,
    /// 上次播放时间（`%Y-%m-%d %H:%M:%S`）
    pub last_played_date: Option<String>,
    /// 播放次数
    pub play_count: Option<i64>,
    /// 播放进度百分比
    pub percentage: Option<f64>,
}

/// 媒体服务器媒体信息（`MediaServerItem`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MediaServerItem {
    /// 记录标识
    pub id: Option<StrOrInt>,
    /// 服务器
    pub server: Option<String>,
    /// 媒体库 ID
    pub library: Option<StrOrInt>,
    /// 媒体服务器 ID
    pub server_id: Option<String>,
    /// 媒体服务器类型
    pub server_type: Option<String>,
    /// 媒体项目 ID
    pub item_id: Option<String>,
    /// 类型
    pub item_type: Option<String>,
    /// 标题
    pub title: Option<String>,
    /// 原标题
    pub original_title: Option<String>,
    /// 年份
    pub year: Option<StrOrInt>,
    /// 媒体数据源
    pub media_source: Option<MediaSource>,
    /// 数据源原生 ID
    pub media_id: Option<String>,
    /// 路径
    pub path: Option<String>,
    /// 季集
    pub seasoninfo: Option<Value>,
    /// 备注
    pub note: Option<Value>,
    /// 同步时间
    pub lst_mod_date: Option<String>,
    /// 当前用户状态
    pub user_state: Option<MediaServerItemUserState>,
}

/// 媒体库信息（`MediaServerLibrary`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MediaServerLibrary {
    /// 服务器
    pub server: Option<String>,
    /// 记录标识
    pub id: Option<StrOrInt>,
    /// 媒体服务器项目 ID
    pub item_id: Option<StrOrInt>,
    /// 媒体服务器 ID
    pub server_id: Option<String>,
    /// 媒体服务器类型
    pub server_type: Option<String>,
    /// 名称
    pub name: Option<String>,
    /// 路径
    pub path: Option<StrOrList>,
    /// 类型
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// 媒体库内媒体数量
    pub item_count: Option<i64>,
    /// 封面图
    pub image: Option<String>,
    /// 封面图列表
    pub image_list: Option<Vec<String>>,
}

/// 可播放项目信息（`MediaServerPlayItem`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MediaServerPlayItem {
    /// 记录标识
    pub id: Option<StrOrInt>,
    /// 媒体项目 ID
    pub item_id: Option<StrOrInt>,
    /// 媒体服务器配置名称
    pub server: Option<String>,
    /// 媒体服务器 ID
    pub server_id: Option<String>,
    /// 标题
    pub title: Option<String>,
    /// 副标题
    pub subtitle: Option<String>,
    /// 发行年份
    pub year: Option<StrOrInt>,
    /// 类型标识
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// 条目范围（Movie、Series……）
    pub item_type: Option<String>,
    /// 是否已看完
    pub played: Option<bool>,
    /// 未看集数
    pub unplayed_count: Option<i64>,
    /// 图片
    pub image: Option<String>,
    /// 播放进度百分比
    pub percent: Option<f64>,
    /// 背景图标签（缺省为空列表）
    #[serde(rename = "BackdropImageTags")]
    pub backdrop_image_tags: Option<Vec<String>>,
    /// 媒体服务器类型
    pub server_type: Option<String>,
}

/// 剧集季信息（`MediaServerSeasonInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MediaServerSeasonInfo {
    /// 季号
    pub season: Option<i64>,
    /// 集号
    pub episodes: Option<Vec<i64>>,
}

/// 媒体库数量统计（`Statistic`，缺省全为 0）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Statistic {
    /// 电影数量
    pub movie_count: Option<i64>,
    /// 电视剧数量
    pub tv_count: Option<i64>,
    /// 集数量
    pub episode_count: Option<i64>,
    /// 用户数量
    pub user_count: Option<i64>,
    /// 本月新增电影数量
    pub movie_count_month: Option<i64>,
    /// 本月新增电视剧数量
    pub tv_count_month: Option<i64>,
    /// 本月新增剧集数量
    pub episode_count_month: Option<i64>,
}

impl Default for Statistic {
    fn default() -> Self {
        Self {
            movie_count: Some(0),
            tv_count: Some(0),
            episode_count: Some(0),
            user_count: Some(0),
            movie_count_month: Some(0),
            tv_count_month: Some(0),
            episode_count_month: Some(0),
        }
    }
}

/// 按季归组的已入库集号，保持首次出现的顺序（Python `dict[int, list[int]]`）。
pub type SeasonEpisodes = Vec<(i64, Vec<i64>)>;

/// 媒体服务器中存在的媒体（`ExistMediaInfo`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistMediaInfo {
    /// 类型
    pub kind: MediaType,
    /// 各季已存在的集
    pub seasons: SeasonEpisodes,
    /// 媒体服务器类型（`emby`）
    pub server_type: String,
    /// 媒体服务器名称
    pub server: Option<String>,
    /// 媒体 ID
    pub itemid: Option<String>,
}

impl Serialize for ExistMediaInfo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(5))?;
        map.serialize_entry("type", &self.kind)?;
        map.serialize_entry("seasons", &seasons_value(&self.seasons))?;
        map.serialize_entry("server_type", &self.server_type)?;
        map.serialize_entry("server", &self.server)?;
        map.serialize_entry("itemid", &self.itemid)?;
        map.end()
    }
}

/// 季集映射转为 JSON 对象（键为季号文本）。
#[must_use]
pub fn seasons_value(seasons: &SeasonEpisodes) -> Value {
    Value::Object(
        seasons
            .iter()
            .map(|(season, episodes)| (season.to_string(), Value::from(episodes.clone())))
            .collect(),
    )
}

/// 媒体库刷新信息（`RefreshMediaItem`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshMediaItem {
    /// 标题
    pub title: Option<String>,
    /// 年份
    pub year: Option<StrOrInt>,
    /// 类型
    pub kind: Option<MediaType>,
    /// 类别
    pub category: Option<String>,
    /// 目录
    pub target_path: Option<PathBuf>,
}

/// Webhook 事件信息（`WebhookEventInfo`）。
///
/// Python 先以 `event`/`channel` 构造模型，再逐个赋值其余字段（pydantic 默认不校验赋值），因此除身份
/// 与图片外的字段都保留 Emby 报文里的原始 JSON 值，序列化时原样输出。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WebhookEventInfo {
    /// 事件名称
    pub event: String,
    /// 消息渠道（`emby`）
    pub channel: Option<String>,
    /// 媒体服务器名称
    pub server_name: Option<String>,
    /// 类型（`TV`/`MOV`）
    pub item_type: Value,
    /// 条目名称
    pub item_name: Value,
    /// 媒体项目 ID
    pub item_id: Value,
    /// 文件路径
    pub item_path: Value,
    /// 季号
    pub season_id: Value,
    /// 集号
    pub episode_id: Value,
    /// 媒体数据源
    pub media_source: Option<MediaSource>,
    /// 数据源原生 ID
    pub media_id: Option<String>,
    /// 简介
    pub overview: Value,
    /// 播放进度百分比
    pub percentage: Value,
    /// 客户端地址
    pub ip: Value,
    /// 设备名称
    pub device_name: Value,
    /// 客户端名称
    pub client: Value,
    /// 用户名
    pub user_name: Value,
    /// 展示图片地址
    pub image_url: Option<String>,
    /// 是否已收藏
    pub item_favorite: Option<bool>,
    /// 保存原因
    pub save_reason: Option<String>,
    /// 是否为虚拟条目
    pub item_isvirtual: Value,
    /// 适用媒体类型
    pub media_type: Value,
    /// 原始事件内容
    pub json_object: Value,
}

impl WebhookEventInfo {
    /// `WebhookEventInfo(event=..., channel=...)`，其余字段为缺省值。
    #[must_use]
    pub fn new(event: String, channel: &str) -> Self {
        Self {
            event,
            channel: Some(channel.to_owned()),
            server_name: None,
            item_type: Value::Null,
            item_name: Value::Null,
            item_id: Value::Null,
            item_path: Value::Null,
            season_id: Value::Null,
            episode_id: Value::Null,
            media_source: None,
            media_id: None,
            overview: Value::Null,
            percentage: Value::Null,
            ip: Value::Null,
            device_name: Value::Null,
            client: Value::Null,
            user_name: Value::Null,
            image_url: None,
            item_favorite: None,
            save_reason: None,
            item_isvirtual: Value::Null,
            media_type: Value::Null,
            json_object: Value::Object(serde_json::Map::new()),
        }
    }

    /// 兼容旧插件的 TMDB 身份（`tmdb_id` 属性）。
    #[must_use]
    pub fn tmdb_id(&self) -> Option<&str> {
        (self.media_source == Some(MediaSource::Tmdb))
            .then_some(self.media_id.as_deref())
            .flatten()
    }
}
