//! 订阅与订阅历史快照（Python `SubscriptionSnapshot`、`SubscriptionHistorySnapshot`）和写入字段白名单
//! （`SubscriptionPatch`、`SubscriptionHistoryPatch`）。

use serde_json::{Map, Value};
use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::error::{SubscribeError, SubscribeResult};

/// 列的取值类型（决定读取与绑定方式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Int,
    Float,
    Json,
}

macro_rules! field_type {
    (id) => { i64 };
    (required) => { String };
    (text) => { Option<String> };
    (int) => { Option<i64> };
    (float) => { Option<f64> };
    (json) => { Option<Value> };
}

macro_rules! field_kind {
    (id) => {
        Kind::Int
    };
    (required) => {
        Kind::Text
    };
    (text) => {
        Kind::Text
    };
    (int) => {
        Kind::Int
    };
    (float) => {
        Kind::Float
    };
    (json) => {
        Kind::Json
    };
}

macro_rules! read_field {
    ($row:ident, $column:literal, id) => {
        i64::from($row.try_get::<i32, _>($column)?)
    };
    ($row:ident, $column:literal, required) => {
        $row.try_get::<String, _>($column)?
    };
    ($row:ident, $column:literal, text) => {
        $row.try_get::<Option<String>, _>($column)?
    };
    ($row:ident, $column:literal, int) => {
        $row.try_get::<Option<i32>, _>($column)?.map(i64::from)
    };
    ($row:ident, $column:literal, float) => {
        $row.try_get::<Option<f64>, _>($column)?
    };
    ($row:ident, $column:literal, json) => {
        json_column($row, $column)?
    };
}

macro_rules! write_field {
    ($value:expr, id) => {
        Value::from($value)
    };
    ($value:expr, required) => {
        Value::from($value.as_str())
    };
    ($value:expr, text) => {
        Value::from($value.as_deref())
    };
    ($value:expr, int) => {
        Value::from($value)
    };
    ($value:expr, float) => {
        Value::from($value)
    };
    ($value:expr, json) => {
        $value.clone().unwrap_or(Value::Null)
    };
}

macro_rules! record {
    ($(#[$meta:meta])* $name:ident, $fields:ident;
     $($(#[$field_meta:meta])* $field:ident = $column:literal : $kind:ident,)*) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Default)]
        pub struct $name {
            $($(#[$field_meta])* pub $field: field_type!($kind),)*
        }

        /// 快照的列与类型，按快照字段顺序。
        pub(crate) const $fields: &[(&str, Kind)] = &[$(($column, field_kind!($kind)),)*];

        impl $name {
            /// 从含全部快照列的行读取。
            pub(crate) fn from_row(row: &PgRow) -> SubscribeResult<Self> {
                Ok(Self { $($field: read_field!(row, $column, $kind),)* })
            }

            /// 事件与响应用的完整字典，键顺序同 Python `to_dict()`。
            #[must_use]
            pub fn to_dict(&self) -> Map<String, Value> {
                let mut map = Map::new();
                $(map.insert($column.to_owned(), write_field!(self.$field, $kind));)*
                map
            }
        }
    };
}

/// JSON 列以文本读出再解析；SQL `NULL` 与 JSON `null` 都是 `None`。
fn json_column(row: &PgRow, column: &str) -> SubscribeResult<Option<Value>> {
    let Some(text) = row.try_get::<Option<String>, _>(column)? else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| SubscribeError::Json(format!("{column}: {e}")))?;
    Ok((!value.is_null()).then_some(value))
}

record! {
    /// 活动订阅的完整快照。
    SubscriptionSnapshot, SUBSCRIPTION_COLUMNS;
    /// 主键。
    id = "id": id,
    /// 名称。
    name = "name": required,
    /// 年份。
    year = "year": text,
    /// 媒体类型（`电影`、`电视剧`）。
    media_type = "type": text,
    /// 搜索关键字。
    keyword = "keyword": text,
    /// 定时搜索间隔（小时）。
    search_interval = "search_interval": int,
    /// 媒体来源。
    media_source = "media_source": text,
    /// 来源原生标识。
    media_id = "media_id": text,
    /// 季号。
    season = "season": int,
    /// 海报。
    poster = "poster": text,
    /// 背景图。
    backdrop = "backdrop": text,
    /// 评分。
    vote = "vote": float,
    /// 简介。
    description = "description": text,
    /// 过滤规则。
    filter = "filter": text,
    /// 包含。
    include = "include": text,
    /// 排除。
    exclude = "exclude": text,
    /// 质量。
    quality = "quality": text,
    /// 分辨率。
    resolution = "resolution": text,
    /// 特效。
    effect = "effect": text,
    /// 总集数。
    total_episode = "total_episode": int,
    /// 开始集数。
    start_episode = "start_episode": int,
    /// 缺失集数。
    lack_episode = "lack_episode": int,
    /// 已下载集号（旧数据可能是 JSON 字符串）。
    note = "note": json,
    /// 状态：`N` 新建、`R` 订阅中、`P` 待定、`S` 暂停。
    state = "state": required,
    /// 最后更新时间。
    last_update = "last_update": text,
    /// 最近一次主动搜索开始时间。
    last_search = "last_search": text,
    /// 创建时间（历史为完成时间）。
    date = "date": text,
    /// 订阅用户。
    username = "username": text,
    /// 订阅站点。
    sites = "sites": json,
    /// 下载器。
    downloader = "downloader": text,
    /// 是否洗版。
    best_version = "best_version": int,
    /// 是否只洗全集整包。
    best_version_full = "best_version_full": int,
    /// 当前优先级。
    current_priority = "current_priority": int,
    /// 按集洗版优先级。
    episode_priority = "episode_priority": json,
    /// 保存路径。
    save_path = "save_path": text,
    /// 是否按 `imdb` 标识搜索。
    search_imdbid = "search_imdbid": int,
    /// 是否手动修改过总集数。
    manual_total_episode = "manual_total_episode": int,
    /// 自定义识别词。
    custom_words = "custom_words": text,
    /// 分类稳定标识。
    media_category_id = "media_category_id": text,
    /// 分类路径快照。
    media_category = "media_category": text,
    /// 过滤规则组。
    filter_groups = "filter_groups": json,
    /// 剧集组。
    episode_group = "episode_group": text,
    /// 活动归属键。
    activity_key = "activity_key": text,
}

record! {
    /// 已完成订阅的历史快照。
    SubscriptionHistorySnapshot, HISTORY_COLUMNS;
    /// 主键。
    id = "id": id,
    /// 名称。
    name = "name": required,
    /// 年份。
    year = "year": text,
    /// 媒体类型（`电影`、`电视剧`）。
    media_type = "type": text,
    /// 搜索关键字。
    keyword = "keyword": text,
    /// 定时搜索间隔（小时）。
    search_interval = "search_interval": int,
    /// 媒体来源。
    media_source = "media_source": text,
    /// 来源原生标识。
    media_id = "media_id": text,
    /// 季号。
    season = "season": int,
    /// 海报。
    poster = "poster": text,
    /// 背景图。
    backdrop = "backdrop": text,
    /// 评分。
    vote = "vote": float,
    /// 简介。
    description = "description": text,
    /// 过滤规则。
    filter = "filter": text,
    /// 包含。
    include = "include": text,
    /// 排除。
    exclude = "exclude": text,
    /// 质量。
    quality = "quality": text,
    /// 分辨率。
    resolution = "resolution": text,
    /// 特效。
    effect = "effect": text,
    /// 总集数。
    total_episode = "total_episode": int,
    /// 开始集数。
    start_episode = "start_episode": int,
    /// 创建时间（历史为完成时间）。
    date = "date": text,
    /// 订阅用户。
    username = "username": text,
    /// 订阅站点。
    sites = "sites": json,
    /// 是否洗版。
    best_version = "best_version": int,
    /// 是否只洗全集整包。
    best_version_full = "best_version_full": int,
    /// 当前优先级。
    current_priority = "current_priority": int,
    /// 按集洗版优先级。
    episode_priority = "episode_priority": json,
    /// 保存路径。
    save_path = "save_path": text,
    /// 是否按 `imdb` 标识搜索。
    search_imdbid = "search_imdbid": int,
    /// 自定义识别词。
    custom_words = "custom_words": text,
    /// 分类稳定标识。
    media_category_id = "media_category_id": text,
    /// 分类路径快照。
    media_category = "media_category": text,
    /// 命中的分类规则。
    classification_rule_id = "classification_rule_id": text,
    /// 执行时分类策略版本。
    classification_policy_revision = "classification_policy_revision": int,
    /// 最终分类来源。
    classification_source = "classification_source": text,
    /// 过滤规则组。
    filter_groups = "filter_groups": json,
    /// 剧集组。
    episode_group = "episode_group": text,
    /// 活动归属键。
    activity_key = "activity_key": text,
}

/// `SELECT` 列表：JSON 列转成文本，保留原文数字与键顺序。
pub(crate) fn select_list(columns: &[(&str, Kind)]) -> String {
    columns
        .iter()
        .map(|(name, kind)| match kind {
            Kind::Json => format!("{name}::text AS {name}"),
            _ => (*name).to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 活动订阅可写字段的类型；白名单为快照字段去掉主键与活动归属键（Python `_SUBSCRIPTION_FIELDS`）。
pub(crate) fn subscription_field(name: &str) -> Option<Kind> {
    writable(SUBSCRIPTION_COLUMNS, name, &["id", "activity_key"])
}

/// 历史可写字段的类型（Python `_SUBSCRIPTION_HISTORY_FIELDS`）。
pub(crate) fn history_field(name: &str) -> Option<Kind> {
    writable(HISTORY_COLUMNS, name, &["id"])
}

fn writable(columns: &[(&str, Kind)], name: &str, excluded: &[&str]) -> Option<Kind> {
    if excluded.contains(&name) {
        return None;
    }
    columns.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
}

fn reject_unknown(
    values: &Map<String, Value>,
    known: fn(&str) -> Option<Kind>,
    label: &str,
) -> SubscribeResult<()> {
    let mut unknown: Vec<&str> = values
        .keys()
        .map(String::as_str)
        .filter(|k| known(k).is_none())
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    Err(SubscribeError::Invalid(format!(
        "{label}包含未知字段: {}",
        unknown.join(", ")
    )))
}

/// 一次订阅新增或修改允许写入的字段（Python `SubscriptionPatch`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SubscriptionPatch(Map<String, Value>);

impl SubscriptionPatch {
    /// 校验字段白名单。
    ///
    /// # Errors
    ///
    /// 含订阅表外的字段。
    pub fn new(values: Map<String, Value>) -> SubscribeResult<Self> {
        reject_unknown(&values, subscription_field, "订阅写入")?;
        Ok(Self(values))
    }

    /// 字段与值。
    #[must_use]
    pub const fn values(&self) -> &Map<String, Value> {
        &self.0
    }
}

/// 完成订阅时允许写入历史表的字段（Python `SubscriptionHistoryPatch`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SubscriptionHistoryPatch(Map<String, Value>);

impl SubscriptionHistoryPatch {
    /// 校验字段白名单。
    ///
    /// # Errors
    ///
    /// 含历史表外的字段。
    pub fn new(values: Map<String, Value>) -> SubscribeResult<Self> {
        reject_unknown(&values, history_field, "订阅历史写入")?;
        Ok(Self(values))
    }

    /// 从完整订阅快照只投影历史表拥有的列。
    #[must_use]
    pub fn from_subscription(info: &Map<String, Value>) -> Self {
        Self(
            info.iter()
                .filter(|(k, _)| history_field(k).is_some())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }

    /// 字段与值。
    #[must_use]
    pub const fn values(&self) -> &Map<String, Value> {
        &self.0
    }
}

/// 订阅去重与来源定位使用的媒体身份（Python `SubscriptionIdentity`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SubscriptionIdentity {
    /// 规范媒体来源。
    pub media_source: String,
    /// 来源原生标识。
    pub media_id: String,
    /// 媒体类型。
    pub media_type: Option<String>,
    /// 季号；不按季区分时为 `None`。
    pub season: Option<i64>,
    /// 剧集组。
    pub episode_group: Option<String>,
}
