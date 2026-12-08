//! 过滤规则、规则组、种子快照与媒体快照数据模型。
//!
//! 时间计算使用 `jiff`（替代 `chrono`），支持注入当前时间实现确定性测试。

use std::collections::{HashMap, HashSet};

use jiff::ZonedDateTime;
use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};

/// 过滤规则组定义（对应 Python `FilterRuleGroup`）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FilterGroup {
    /// 规则组名称。
    pub name: String,
    /// 规则表达式串（以 `>` 分隔优先级层级）。
    pub rule_string: String,
    /// 适用的主媒体类型（如 `"电影"`、`"电视剧"`）；`None` 或空串表示不限。
    pub media_type: Option<String>,
    /// 适用的二级分类名称；`None` 或空串表示不限。
    pub category: Option<String>,
    /// 按 `>` 拆分并去除首尾空白后的优先级层级（保留原始层序以支持延迟解析与空层报错）。
    #[serde(skip)]
    pub(crate) levels: Vec<String>,
}

impl FilterGroup {
    /// 从组名和优先级规则字符串构造过滤组；`rule_string` 为空时返回 `None`。
    #[must_use]
    pub fn new(name: impl Into<String>, rule_string: impl Into<String>) -> Option<Self> {
        let rule_string = rule_string.into();
        if rule_string.trim().is_empty() {
            return None;
        }
        let levels = rule_string
            .split('>')
            .map(str::trim)
            .map(str::to_string)
            .collect::<Vec<_>>();
        Some(Self {
            name: name.into(),
            rule_string,
            media_type: None,
            category: None,
            levels,
        })
    }

    /// 附加媒体类型与二级分类作用范围限制。
    #[must_use]
    pub fn with_scope(mut self, media_type: Option<String>, category: Option<String>) -> Self {
        self.media_type = media_type.filter(|value| !value.is_empty());
        self.category = category.filter(|value| !value.is_empty());
        self
    }

    /// 返回按 `>` 拆分后的层级切片。
    #[must_use]
    pub fn levels(&self) -> &[String] {
        &self.levels
    }
}

/// 按媒体类型、生效分类和指定规则组名称顺序筛选适用规则组（对应 Python `RuleHelper.get_rule_group_by_media`）。
///
/// - `group_names` 为 `Some(names)` 且非空时，按 `names` 去重保序筛选；
/// - 规则组未设 `media_type` 时始终适用；
/// - 设了 `media_type` 时需与当前媒体类型一致，若同时设了 `category` 还需与媒体分类一致。
#[must_use]
pub fn select_rule_groups_by_media(
    configured: &[FilterGroup],
    media_type: Option<&str>,
    media_category: Option<&str>,
    group_names: Option<&[String]>,
) -> Vec<FilterGroup> {
    let candidates: Vec<&FilterGroup> = match group_names.filter(|names| !names.is_empty()) {
        Some(names) => {
            let mut seen = HashSet::new();
            let by_name: HashMap<&str, &FilterGroup> = configured
                .iter()
                .map(|group| (group.name.as_str(), group))
                .collect();
            names
                .iter()
                .filter(|name| seen.insert(name.as_str()))
                .filter_map(|name| by_name.get(name.as_str()).copied())
                .collect()
        }
        None => configured.iter().collect(),
    };

    candidates
        .into_iter()
        .filter(|group| {
            let Some(group_type) = group
                .media_type
                .as_deref()
                .filter(|value| !value.is_empty())
            else {
                return true;
            };
            let Some(actual_type) = media_type.filter(|value| !value.is_empty()) else {
                return false;
            };
            if group_type != actual_type {
                return false;
            }
            match group.category.as_deref().filter(|value| !value.is_empty()) {
                None => true,
                Some(group_cat) => media_category == Some(group_cat),
            }
        })
        .cloned()
        .collect()
}

/// 单条过滤规则的结构化规范（兼容内置规则与用户自定义规则）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleSpec {
    /// TMDB 媒体条件映射（字段名 -> 逗号分隔候选值）；命中时短路通过整条规则。
    #[serde(default)]
    pub tmdb: HashMap<String, String>,
    /// 正则包含列表（非空时至少命中一项）。
    #[serde(default)]
    pub includes: Vec<String>,
    /// 正则排除列表（任一项命中即拒绝）。
    #[serde(default)]
    pub excludes: Vec<String>,
    /// 单集/资源大小范围（单位 MiB，格式 `a-b`、`>a`、`<a`）。
    pub size_range: Option<String>,
    /// 最小做种人数阈值。
    pub seeders: Option<i64>,
    /// 下载流量倍率（严格相等，如 `0.0` 表示免费、`0.5` 表示 50%）。
    pub download_factor: Option<f64>,
    /// 发布时长规则（单位分钟，单值 `min` 或区间 `min-max`）。
    pub publish_time: Option<String>,
    /// 指定参与文本匹配的种子字段名（如 `labels`、`site_name`、`title`）；空时匹配默认内容。
    #[serde(default)]
    pub match_fields: Vec<String>,
}

/// 聚合全部可用规则（内置 + 自定义覆盖）的只读规则集。
#[derive(Clone, Debug, Default)]
pub struct RuleMatcher {
    rules: HashMap<String, RuleSpec>,
    match_fields: HashSet<String>,
}

impl RuleMatcher {
    /// 从规则表构建匹配器。
    #[must_use]
    pub fn new(rules: HashMap<String, RuleSpec>) -> Self {
        let mut match_fields = HashSet::new();
        for rule in rules.values() {
            for field in &rule.match_fields {
                match_fields.insert(field.clone());
            }
        }
        Self {
            rules,
            match_fields,
        }
    }

    /// 返回规则集中所有显式声明的种子匹配字段集合。
    #[must_use]
    pub fn match_fields(&self) -> &HashSet<String> {
        &self.match_fields
    }

    /// 按规则 ID 查询规范。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&RuleSpec> {
        self.rules.get(name)
    }

    /// 返回所有已注册规则 ID 集合（供 [`crate::expression::describe_rule_string_error`] 使用）。
    #[must_use]
    pub fn rule_ids(&self) -> HashSet<String> {
        self.rules.keys().cloned().collect()
    }
}

/// 供纯函数过滤引擎消费的种子只读快照。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TorrentSnapshot {
    /// 站点名称。
    pub site_name: Option<String>,
    /// 站点排序优先级（数值越小优先级越高，默认 `0`）。
    #[serde(default)]
    pub site_order: i64,
    /// 种子主标题。
    pub title: Option<String>,
    /// 种子副标题 / 描述。
    pub description: Option<String>,
    /// 种子标签列表。
    #[serde(default)]
    pub labels: Vec<String>,
    /// 扩展自定义字段值（供 `match_fields` 查非内置字段时使用）。
    #[serde(default)]
    pub extra_fields: HashMap<String, Vec<String>>,
    /// 种子字节大小。
    pub size: f64,
    /// 当前做种人数。
    pub seeders: i64,
    /// 过滤规则组匹配得到的优先级分值（首层 100，逐层减 1，默认 `0`）。
    #[serde(default)]
    pub pri_order: i64,
    /// 上传流量倍率。
    pub uploadvolumefactor: Option<f64>,
    /// 下载流量倍率（`0.0` 表示免费）。
    pub downloadvolumefactor: Option<f64>,
    /// 发布时间字符串（`YYYY-MM-DD HH:MM:SS`）。
    pub pubdate: Option<String>,
    /// 显式预计算的距今发布分钟数；若为 `Some` 则优先使用而不依赖系统时钟。
    pub pub_minutes: Option<f64>,
}

impl TorrentSnapshot {
    /// 将上传与下载流量倍率映射为站点促销标签（对齐 Python `TorrentInfo.get_free_string`）。
    #[must_use]
    pub fn get_free_string(
        upload_volume_factor: Option<f64>,
        download_volume_factor: Option<f64>,
    ) -> &'static str {
        let (Some(upload), Some(download)) = (upload_volume_factor, download_volume_factor) else {
            return "未知";
        };
        let key = format!("{upload:.2} {download:.2}");
        match key.as_str() {
            "1.00 1.00" => "普通",
            "1.00 0.00" => "免费",
            "2.00 1.00" => "2X",
            "4.00 1.00" => "4X",
            "2.00 0.00" => "2X免费",
            "4.00 0.00" => "4X免费",
            "1.00 0.50" => "50%",
            "2.00 0.50" => "2X 50%",
            "1.00 0.70" => "70%",
            "1.00 0.30" => "30%",
            "1.00 0.75" => "75%",
            "1.00 0.25" => "25%",
            _ => "未知",
        }
    }

    /// 返回当前种子的促销标签字符串。
    #[must_use]
    pub fn volume_factor(&self) -> &'static str {
        Self::get_free_string(self.uploadvolumefactor, self.downloadvolumefactor)
    }

    /// 以指定参考本地时间计算种子发布时长（整分钟数，对齐 Python `TorrentInfo.pub_minutes`）。
    ///
    /// 若快照中显式提供了 `pub_minutes` 则直接返回；否则使用 `jiff` 解析 `pubdate`
    /// （`%Y-%m-%d %H:%M:%S`）并与 `now` 做向下取整分钟差；缺失或解析失败时返回 `0.0`。
    #[must_use]
    pub fn pub_minutes_at(&self, now: DateTime) -> f64 {
        if let Some(explicit) = self.pub_minutes {
            return explicit;
        }
        let Some(raw) = self.pubdate.as_deref().filter(|value| !value.is_empty()) else {
            return 0.0;
        };
        let Ok(pub_dt) = DateTime::strptime("%Y-%m-%d %H:%M:%S", raw) else {
            return 0.0;
        };
        // Python 的 datetime.strptime / datetime.now 为无时区墙上时间，每天恒为 86400 秒。
        let (Ok(pub_ts), Ok(now_ts)) = (
            jiff::tz::TimeZone::UTC.to_timestamp(pub_dt),
            jiff::tz::TimeZone::UTC.to_timestamp(now),
        ) else {
            return 0.0;
        };
        let seconds = now_ts.duration_since(pub_ts).as_secs_f64();
        (seconds / 60.0).floor()
    }

    /// 以当前系统本地时间计算发布时长（分钟）。
    #[must_use]
    pub fn pub_minutes_now(&self) -> f64 {
        if let Some(explicit) = self.pub_minutes {
            return explicit;
        }
        self.pub_minutes_at(ZonedDateTime::now().datetime())
    }

    /// 拼接规则过滤默认匹配文本：`"{title} {description} {labels}"`（缺失的 `Option` 按 Python `None` 格式化）。
    #[must_use]
    pub(crate) fn default_content(&self) -> String {
        let title = self.title.as_deref().unwrap_or("None");
        let description = self.description.as_deref().unwrap_or("None");
        format!("{title} {description} {}", self.labels.join(" "))
    }

    /// 拼接订阅附加过滤默认匹配文本：`"{title} {description} {labels} {volume_factor}"`。
    #[must_use]
    pub(crate) fn extra_filter_content(&self) -> String {
        format!("{} {}", self.default_content(), self.volume_factor())
    }

    /// 按字段名读取参与 `match_fields` 匹配的文本列表（与 Python `getattr(torrent, field)` 语义对齐）。
    #[must_use]
    pub(crate) fn field_values(&self, field: &str) -> Vec<String> {
        match field {
            "title" => self
                .title
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| vec![value.to_string()])
                .unwrap_or_default(),
            "description" => self
                .description
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| vec![value.to_string()])
                .unwrap_or_default(),
            "site_name" => self
                .site_name
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| vec![value.to_string()])
                .unwrap_or_default(),
            "labels" => self
                .labels
                .iter()
                .filter(|value| !value.is_empty())
                .cloned()
                .collect(),
            "volume_factor" => vec![self.volume_factor().to_string()],
            other => self
                .extra_fields
                .get(other)
                .map(|values| {
                    values
                        .iter()
                        .filter(|value| !value.is_empty())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// 返回用于追踪日志的站点名显示文本。
    #[must_use]
    pub(crate) fn site_label(&self) -> &str {
        self.site_name.as_deref().unwrap_or("None")
    }

    /// 返回用于追踪日志的标题显示文本。
    #[must_use]
    pub(crate) fn title_label(&self) -> &str {
        self.title.as_deref().unwrap_or("None")
    }
}

/// 供 TMDB 规则匹配的媒体属性只读快照。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaSnapshot {
    /// 是否提供了有效媒体上下文。
    pub available: bool,
    /// 属性名 -> 大写字符串候选值集合。
    values: HashMap<String, Vec<String>>,
}

impl MediaSnapshot {
    /// 空媒体上下文（所有 TMDB 条件均不命中）。
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// 从规范化的大写属性映射构造媒体快照。
    #[must_use]
    pub fn new(available: bool, values: HashMap<String, Vec<String>>) -> Self {
        let normalized = values
            .into_iter()
            .map(|(key, list)| {
                let upper = list
                    .into_iter()
                    .filter(|item| !item.is_empty())
                    .map(|item| item.to_uppercase())
                    .collect();
                (key, upper)
            })
            .collect();
        Self {
            available,
            values: normalized,
        }
    }

    /// 按常用 TMDB 字段（原始语言、类型 ID、制作国家 ISO 3166-1 代码）快捷构造媒体快照。
    #[must_use]
    pub fn from_tmdb_fields(
        original_language: Option<&str>,
        genre_ids: &[i64],
        production_country_codes: &[String],
    ) -> Self {
        let mut values = HashMap::new();
        if let Some(lang) = original_language.filter(|value| !value.is_empty()) {
            values.insert("original_language".to_string(), vec![lang.to_uppercase()]);
        }
        if !genre_ids.is_empty() {
            values.insert(
                "genre_ids".to_string(),
                genre_ids.iter().map(ToString::to_string).collect(),
            );
        }
        if !production_country_codes.is_empty() {
            values.insert(
                "production_countries".to_string(),
                production_country_codes
                    .iter()
                    .filter(|code| !code.is_empty())
                    .map(|code| code.to_uppercase())
                    .collect(),
            );
        }
        Self {
            available: true,
            values,
        }
    }

    /// 判断媒体属性是否命中逗号分隔的任一目标值（忽略大小写）。
    #[must_use]
    pub(crate) fn matches(&self, attr: &str, value: &str) -> bool {
        let Some(info_values) = self.values.get(attr) else {
            return false;
        };
        value
            .split(',')
            .filter(|item| !item.is_empty())
            .map(str::to_uppercase)
            .any(|candidate| info_values.iter().any(|info| info == &candidate))
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::{FilterGroup, TorrentSnapshot, select_rule_groups_by_media};

    #[test]
    fn computes_pub_minutes_with_jiff_floor_semantics() {
        let torrent = TorrentSnapshot {
            pubdate: Some("2026-12-07 10:00:00".to_string()),
            ..TorrentSnapshot::default()
        };
        let now = date(2026, 12, 7).at(10, 30, 45, 0);
        assert!((torrent.pub_minutes_at(now) - 30.0).abs() < f64::EPSILON);

        let future = date(2026, 12, 7).at(9, 59, 30, 0);
        // -30 秒向下取整为 -1.0 分钟，与 Python `(-30) // 60 == -1` 一致。
        assert!((torrent.pub_minutes_at(future) - (-1.0)).abs() < f64::EPSILON);
    }

    #[test]
    fn selects_rule_groups_by_media_type_category_and_name_order() {
        let g_any = FilterGroup::new("any", "4K").unwrap();
        let g_movie = FilterGroup::new("movie", "1080P")
            .unwrap()
            .with_scope(Some("电影".to_string()), None);
        let g_anime = FilterGroup::new("anime", "CNSUB")
            .unwrap()
            .with_scope(Some("电视剧".to_string()), Some("动漫".to_string()));
        let configured = vec![g_any, g_movie, g_anime];

        let order = vec!["anime".to_string(), "any".to_string(), "anime".to_string()];
        let selected =
            select_rule_groups_by_media(&configured, Some("电视剧"), Some("动漫"), Some(&order));
        let names: Vec<&str> = selected.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["anime", "any"]);

        let title_search = select_rule_groups_by_media(&configured, None, None, None);
        assert_eq!(title_search.len(), 1);
        assert_eq!(title_search[0].name, "any");
    }
}
