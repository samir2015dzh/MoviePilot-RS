//! 插件配置：键、默认值与宽松读法同 Python `init_plugin`。

use mp_config::{parse_py_int, py_strip};
use mp_downloader::pyfmt::{py_str, truthy};
use serde_json::{Map, Value};

/// “定时任务”选项：按 cron 执行。
pub const INTERVAL_CRON: &str = "计划任务";
/// “定时任务”选项：按固定间隔执行。
pub const INTERVAL_FIXED: &str = "固定间隔";
/// 固定间隔的单位；其他取值都按分钟。
pub const UNIT_HOURS: &str = "小时";
/// 缺省的 cron 表达式。
pub const DEFAULT_CRON: &str = "5 4 * * *";

/// 默认的 Tracker 域名映射，也是配置页的初始文字。
pub const DEFAULT_TRACKER_MAPPINGS: &str = "chdbits.xyz -> ptchdbits.co\n\
    agsvpt.trackers.work -> agsvpt.com\n\
    tracker.cinefiles.info -> audiences.me\n\
    # 格式说明：tracker域名 -> 映射域名\n\
    # 使用 -> 作为分隔符\n\
    # 每行一个映射规则，空行和以#开头的行会被忽略\n\
    # 站点管理中必须存在对应的域名才能生效";

/// 解析后的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // 逐项对应配置页上的开关
pub struct Config {
    /// 启用插件。
    pub enabled: bool,
    /// 立即补全一次。
    pub onlyonce: bool,
    /// 打站点标签。
    pub site_tag: bool,
    /// 打剧名标签。
    pub media_tag: bool,
    /// 没有下载历史时按资源名识别剧名。
    pub recognize: bool,
    /// 设置分类。
    pub category: bool,
    /// 清理没有任务使用的标签。
    pub clean_tags: bool,
    /// 定时方式。
    pub interval: String,
    /// cron 表达式。
    pub interval_cron: String,
    /// 固定间隔的数值。
    pub interval_time: i64,
    /// 固定间隔的单位。
    pub interval_unit: String,
    /// 电影分类名。
    pub category_movie: String,
    /// 电视剧分类名。
    pub category_tv: String,
    /// 动漫分类名。
    pub category_anime: String,
    /// 处理哪些下载器。
    pub downloaders: Vec<String>,
    /// Tracker 地址里的关键字与对应的站点域名，按次序匹配。
    pub trackers: Vec<(String, String)>,
    /// 站点标签前缀。
    pub site_prefix: String,
    /// 剧名标签前缀。
    pub media_prefix: String,
}

impl Default for Config {
    /// 还没有保存过配置时的取值。
    fn default() -> Self {
        Self {
            enabled: false,
            onlyonce: false,
            site_tag: true,
            media_tag: false,
            recognize: false,
            category: false,
            clean_tags: false,
            interval: INTERVAL_CRON.to_owned(),
            interval_cron: DEFAULT_CRON.to_owned(),
            interval_time: 6,
            interval_unit: UNIT_HOURS.to_owned(),
            category_movie: "电影".to_owned(),
            category_tv: "电视".to_owned(),
            category_anime: "动漫".to_owned(),
            downloaders: Vec::new(),
            trackers: parse_tracker_mappings(DEFAULT_TRACKER_MAPPINGS),
            site_prefix: String::new(),
            media_prefix: String::new(),
        }
    }
}

impl Config {
    /// 读取保存的配置；任何取值都能构造，读不懂的项用默认值。
    #[must_use]
    pub fn from_map(map: &Map<String, Value>) -> Self {
        let default = Self::default();
        if map.is_empty() {
            return default;
        }
        let on = |key: &str| map.get(key).is_some_and(truthy);
        let text = |key: &str, default: &str| {
            map.get(key)
                .filter(|value| truthy(value))
                .map_or_else(|| default.to_owned(), py_str)
        };
        let mut trackers = default.trackers;
        for (key, domain) in parse_tracker_mappings(&text("tracker_mappings_str", "")) {
            put(&mut trackers, key, domain);
        }
        let downloaders = match map.get("downloaders") {
            Some(Value::Array(names)) => names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        Self {
            enabled: on("enabled"),
            onlyonce: on("onlyonce"),
            site_tag: on("enabled_tag"),
            media_tag: on("enabled_media_tag"),
            recognize: on("enabled_media_recognize"),
            category: on("enabled_category"),
            clean_tags: on("enabled_del_tags"),
            interval: text("interval", &default.interval),
            interval_cron: text("interval_cron", &default.interval_cron),
            interval_time: map
                .get("interval_time")
                .and_then(to_int)
                .unwrap_or(default.interval_time),
            interval_unit: text("interval_unit", &default.interval_unit),
            category_movie: text("category_movie", &default.category_movie),
            category_tv: text("category_tv", &default.category_tv),
            category_anime: text("category_anime", &default.category_anime),
            downloaders,
            trackers,
            site_prefix: text("site_prefix", ""),
            media_prefix: text("media_prefix", ""),
        }
    }

    /// 站点标签。
    #[must_use]
    pub fn site_tag_of(&self, site: &str) -> String {
        format!("{}{site}", self.site_prefix)
    }

    /// 剧名标签。
    #[must_use]
    pub fn media_tag_of(&self, title: &str) -> String {
        format!("{}{title}", self.media_prefix)
    }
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

/// Python 字典赋值：已有的键原位换值，新键接在后面。
fn put(mappings: &mut Vec<(String, String)>, key: String, domain: String) {
    match mappings.iter_mut().find(|(known, _)| *known == key) {
        Some(entry) => entry.1 = domain,
        None => mappings.push((key, domain)),
    }
}

/// 解析映射规则：每行一条，空行与 `#` 开头的行忽略，分隔符依次尝试 `->`、`→`、`:`、`：`，都没有时按空白切分。
#[must_use]
pub fn parse_tracker_mappings(text: &str) -> Vec<(String, String)> {
    let mut mappings = Vec::new();
    for line in py_strip(text).split('\n') {
        let line = py_strip(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let separated = ["->", "→", ":", "："]
            .into_iter()
            .find_map(|separator| line.split_once(separator));
        let (key, domain) = if let Some((key, domain)) = separated {
            (py_strip(key), py_strip(domain))
        } else {
            let mut words = line.split_whitespace();
            (
                words.next().unwrap_or_default(),
                words.next().unwrap_or_default(),
            )
        };
        if !key.is_empty() && !domain.is_empty() {
            put(&mut mappings, key.to_owned(), domain.to_owned());
        }
    }
    mappings
}
