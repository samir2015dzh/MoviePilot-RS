//! 插件配置：键、默认值与宽松读法同 Python 原插件。

use mp_config::{parse_py_int, py_strip};
use mp_downloader::pyfmt::{py_str, truthy};
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::fields::Field;
use crate::sites::is_valid_domain;
use crate::torrent::split_tags;

/// “[系统默认]”下载器的取值。
pub const DEFAULT_DOWNLOADER: &str = "__default__";
/// 默认的站点标签前缀。
pub const DEFAULT_TAG_PREFIX: &str = "站点/";
/// 默认的非全选标签。
pub const DEFAULT_NOT_ALL_TAG: &str = "非全";
/// 事件删种策略：提前删种。
pub const STRATEGY_EARLY: &str = "EARLY";
/// 事件删种策略：延迟删种，默认。
pub const STRATEGY_DELAYED: &str = "DELAYED";
/// 默认展示的字段。
pub const DEFAULT_FIELDS: [Field; 11] = [
    Field::Name,
    Field::SelectSize,
    Field::Completed,
    Field::State,
    Field::DownloadSpeed,
    Field::UploadSpeed,
    Field::RemainingTime,
    Field::Ratio,
    Field::Tags,
    Field::AddTime,
    Field::Uploaded,
];

/// 一个下载器的四个开关；没有保存过的都是关。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // 逐项对应配置页上的开关
pub struct Task {
    /// 任务开关。
    pub enabled: bool,
    /// 自动标签。
    pub tagging: bool,
    /// 自动做种。
    pub seeding: bool,
    /// 自动删种。
    pub delete: bool,
}

impl Task {
    /// 任务开关打开，而且至少有一项子任务。
    #[must_use]
    pub fn active(self) -> bool {
        self.enabled && (self.tagging || self.seeding || self.delete)
    }
}

/// 一类仪表盘组件的设置。
#[derive(Debug, Clone, PartialEq)]
pub struct Widget {
    /// 启用。
    pub enabled: bool,
    /// 刷新间隔，原样交给网页；没有设置时为 `null`。
    pub refresh: Value,
    /// 目标下载器。
    pub targets: Vec<String>,
}

/// 解析后的配置。
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // 逐项对应配置页上的开关
pub struct Config {
    /// 插件总开关。
    pub enabled: bool,
    /// 执行后发通知。
    pub notify: bool,
    /// 立即运行一次。
    pub run_once: bool,
    /// 监听下载添加事件。
    pub listen_download: bool,
    /// 监听源文件删除与下载任务删除事件。
    pub listen_source_file: bool,
    /// 站点标签优先用站点名称。
    pub site_name_priority: bool,
    /// cron 表达式；空串表示没有定时任务。
    pub cron: String,
    /// 非全选标签；空串表示不处理。
    pub not_all_tag: String,
    /// 站点标签前缀，可以为空。
    pub tag_prefix: String,
    /// 有这些标签的任务不做种、不删种。
    pub exclude_tags: Vec<String>,
    /// 源文件删除后立即删任务，不等数据文件删完。
    pub early: bool,
    /// Tracker 域名与站点域名的映射，按填写次序。
    pub trackers: Vec<(String, String)>,
    /// 活动种子组件。
    pub active_widget: Widget,
    /// 活动种子组件的宽度。
    pub widget_size: Value,
    /// 活动种子组件展示的字段。
    pub fields: Vec<Field>,
    /// 实时速率组件。
    pub speed_widget: Widget,
    /// 原始配置，按下载器名称取开关用。
    raw: Map<String, Value>,
}

/// Python `int(value)`；转不了时为 `None`。
fn to_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(on) => Some(i64::from(*on)),
        #[allow(clippy::cast_possible_truncation)] // `as` 向零取整并夹在范围内
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => parse_py_int(text).and_then(|value| i64::try_from(value).ok()),
        _ => None,
    }
}

/// 修正保存的配置（Python `__fix_config`）：数字统一成整数，去掉不认识的展示字段。
///
/// 转不成整数的项保持原样，由 [`Config::from_map`] 换成默认值；Python 会加载失败。
#[must_use]
pub fn fixed(saved: &Map<String, Value>) -> Map<String, Value> {
    let mut map = saved.clone();
    for key in ["dashboard_widget_size", "dashboard_widget_refresh"] {
        let Some(value) = map.get_mut(key) else {
            continue;
        };
        if !truthy(value) {
            *value = Value::Null;
        } else if let Some(number) = to_int(value) {
            *value = number.into();
        } else {
            warn!("配置项 {key} 不是数字，按没有设置处理");
        }
    }
    if let Some(value) = map.get_mut("dashboard_widget_display_fields") {
        let fields = value.as_array_mut().map(std::mem::take).unwrap_or_default();
        let known = |field: &Value| {
            field
                .as_str()
                .is_some_and(|key| Field::from_key(key).is_some())
        };
        *value = fields.into_iter().filter(known).collect();
    }
    map
}

/// 解析 Tracker 映射：每行一条 `tracker域名:站点域名`，两边都要是域名，重复时后写的为准。
#[must_use]
pub fn parse_tracker_mappings(text: &str) -> Vec<(String, String)> {
    let mut mappings: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let mut parts = py_strip(line).split(':').map(py_strip);
        let (Some(tracker), Some(site)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !is_valid_domain(tracker) || !is_valid_domain(site) {
            continue;
        }
        match mappings.iter_mut().find(|(known, _)| known == tracker) {
            Some(entry) => site.clone_into(&mut entry.1),
            None => mappings.push((tracker.to_owned(), site.to_owned())),
        }
    }
    mappings
}

fn names(value: Option<&Value>, default: &[&str]) -> Vec<String> {
    match value {
        None | Some(Value::Null) => default.iter().map(|name| (*name).to_owned()).collect(),
        Some(Value::Array(items)) => {
            let names = items.iter().filter_map(Value::as_str);
            names.map(str::to_owned).collect()
        }
        Some(_) => Vec::new(),
    }
}

impl Config {
    /// 读取 [`fixed`] 之后的配置；任何取值都能构造，读不懂的项用默认值。
    #[must_use]
    pub fn from_map(raw: &Map<String, Value>) -> Self {
        // 与 Python `__get_config_item` 相同：`null` 视为没有设置，空串与 `false` 是有效的取值。
        let item = |key: &str| raw.get(key).filter(|value| !value.is_null());
        let on = |key: &str| item(key).is_some_and(truthy);
        let text = |key: &str, default: &str| match item(key) {
            None => default.to_owned(),
            Some(value) if truthy(value) => py_str(value),
            Some(_) => String::new(),
        };
        let exclude_tags = match item("exclude_tags") {
            Some(Value::Array(tags)) => tags
                .iter()
                .flat_map(|tag| split_tags(&py_str(tag)))
                .collect(),
            _ => split_tags(&text("exclude_tags", "")),
        };
        let size = item("dashboard_widget_size").and_then(to_int);
        let refresh = |key: &str| item(key).cloned().unwrap_or_default();
        let fields = match item("dashboard_widget_display_fields") {
            None => DEFAULT_FIELDS.to_vec(),
            Some(value) => names(Some(value), &[])
                .iter()
                .filter_map(|key| Field::from_key(key))
                .collect(),
        };
        let targets = |key: &str| names(item(key), &[DEFAULT_DOWNLOADER]);
        Self {
            enabled: on("enable"),
            notify: on("enable_notify"),
            run_once: on("run_once"),
            listen_download: on("listen_download_event"),
            listen_source_file: on("listen_source_file_event"),
            site_name_priority: item("site_name_priority").is_none_or(truthy),
            cron: text("cron", ""),
            not_all_tag: py_strip(&text("not_select_all_tag", DEFAULT_NOT_ALL_TAG)).to_owned(),
            tag_prefix: text("tag_prefix", DEFAULT_TAG_PREFIX),
            exclude_tags,
            early: text("event_delete_torrent_strategy", STRATEGY_DELAYED) == STRATEGY_EARLY,
            trackers: parse_tracker_mappings(&text("tracker_mappings", "")),
            active_widget: Widget {
                enabled: on("enable_dashboard_widget"),
                refresh: item("dashboard_widget_refresh")
                    .and_then(to_int)
                    .map_or(Value::Null, Value::from),
                targets: targets("dashboard_widget_target_downloaders"),
            },
            widget_size: json!(size.unwrap_or(12)),
            fields,
            speed_widget: Widget {
                enabled: on("enable_dashboard_speed_widget"),
                refresh: refresh("dashboard_speed_widget_refresh"),
                targets: targets("dashboard_speed_widget_target_downloaders"),
            },
            raw: raw.clone(),
        }
    }

    /// 一个下载器的开关。
    #[must_use]
    pub fn task(&self, downloader: &str) -> Task {
        let on = |key: &str| {
            let value = self.raw.get(&format!("{downloader}_{key}"));
            !downloader.is_empty() && value.is_some_and(truthy)
        };
        Task {
            enabled: on("enable"),
            tagging: on("enable_tagging"),
            seeding: on("enable_seeding"),
            delete: on("enable_delete"),
        }
    }

    /// 是否有排除标签。
    #[must_use]
    pub fn excludes(&self, tags: &[String]) -> bool {
        tags.iter().any(|tag| self.exclude_tags.contains(tag))
    }
}
