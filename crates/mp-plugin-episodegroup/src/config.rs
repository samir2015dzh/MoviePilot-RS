//! 插件配置：键、默认值与宽松读法同 Python `init_plugin`。

use std::time::Duration;

use mp_config::{parse_py_float, parse_py_int, py_strip};
use mp_downloader::pyfmt::{py_str, truthy};
use serde_json::{Map, Value};

/// 默认的入库延迟（秒）。
pub const DEFAULT_DELAY: u64 = 120;
/// 默认的合并窗口上限（分钟）。
pub const DEFAULT_MAX_MINUTES: u64 = 10;
/// 延迟与窗口上限最多取这么久，写得再大也没有意义。
const LONGEST: u64 = 30 * 24 * 3600;

/// 分集图写到哪里。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageMode {
    /// 只写 Emby；不认识的取值也是这一种。
    Server,
    /// 先写媒体目录，写不成再写 Emby。
    Auto,
    /// 只写媒体目录。
    LocalOnly,
}

/// 解析后的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // 逐项对应配置页上的开关
pub struct Config {
    /// 启用插件。
    pub enabled: bool,
    /// 发送通知。
    pub notify: bool,
    /// 季集匹配时自动刮削。
    pub autorun: bool,
    /// 锁定的剧集也刮削。
    pub ignore_lock: bool,
    /// 白名单里的剧名；为空时不限。
    pub allowlist: Vec<String>,
    /// 最后一次入库之后等多久；0 表示不等。
    pub delay: Duration,
    /// 从第一次入库算起最多等多久。
    pub max_wait: Duration,
    /// 分集图写到哪里。
    pub image_mode: ImageMode,
    /// 媒体目录所在的存储。
    pub storage: String,
    /// 媒体目录里已有同名图片时覆盖。
    pub overwrite: bool,
    /// Emby 路径前缀与本机路径前缀，长的在前。
    pub mappings: Vec<(String, String)>,
}

/// `int(float(value))`；不能转换时为 `None`。
fn whole(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Bool(on) => f64::from(u8::from(*on)),
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => parse_py_float(text)?,
        _ => return None,
    };
    number.is_finite().then(|| number.trunc())
}

fn seconds(number: f64) -> u64 {
    // 截到 0 与上限之间，换算不会丢失。
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let clamped = number.clamp(0.0, LONGEST as f64) as u64;
    clamped
}

/// Python `__parse_delay`：没有填写时 120 秒，填 0 表示不等。
fn delay(value: Option<&Value>) -> u64 {
    match value {
        None | Some(Value::Null) => DEFAULT_DELAY,
        Some(value) => whole(value).map_or(DEFAULT_DELAY, seconds),
    }
}

/// `max(1, int(value or 10))`，写错时 10。
fn max_minutes(value: Option<&Value>) -> u64 {
    let Some(value) = value.filter(|value| truthy(value)) else {
        return DEFAULT_MAX_MINUTES;
    };
    let number = match value {
        // `int("10.5")` 会失败，与 `int(10.5)` 不同。
        Value::String(text) => parse_py_int(text).map(|number| {
            let number = number.clamp(0, i128::from(LONGEST));
            u64::try_from(number).unwrap_or_default()
        }),
        value => whole(value).map(seconds),
    };
    number.unwrap_or(DEFAULT_MAX_MINUTES).max(1)
}

/// Python `_parse_local_image_mappings`：每行 `Emby 前缀=本机前缀`，写错的行跳过，长的在前。
fn mappings(text: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let Some((source, target)) = line.split_once('=') else {
            continue;
        };
        let clean = |side: &str| py_strip(side).trim_end_matches('/').to_owned();
        let pair = (clean(source), clean(target));
        if !pair.0.is_empty() && !pair.1.is_empty() && !found.contains(&pair) {
            found.push(pair);
        }
    }
    found.sort_by_key(|(source, _)| std::cmp::Reverse(source.chars().count()));
    found
}

impl Config {
    /// 读取保存的配置；任何取值都能构造，读不懂的项用默认值。
    #[must_use]
    pub fn from_map(map: &Map<String, Value>) -> Self {
        let on = |key: &str, default: bool| map.get(key).map_or(default, truthy);
        let text = |key: &str, default: &str| {
            map.get(key)
                .filter(|value| truthy(value))
                .map_or_else(|| default.to_owned(), py_str)
        };
        let mut allowlist: Vec<String> = Vec::new();
        for name in map
            .get("allowlist")
            .map(py_str)
            .unwrap_or_default()
            .split(',')
        {
            let name = py_strip(name);
            if !name.is_empty() && !allowlist.iter().any(|known| known == name) {
                allowlist.push(name.to_owned());
            }
        }
        // 没有保存过配置时（空字典）原插件不去抖，但那时也没有启用。
        let delay = delay(map.get("delay"));
        let longest = (max_minutes(map.get("debounce_max")).saturating_mul(60)).max(delay * 2);
        Self {
            enabled: on("enabled", false),
            notify: on("notify", true),
            autorun: on("autorun", true),
            ignore_lock: on("ignorelock", false),
            allowlist,
            delay: Duration::from_secs(delay),
            max_wait: Duration::from_secs(longest.min(LONGEST * 2)),
            image_mode: match text("local_image_mode", "off").as_str() {
                "auto" => ImageMode::Auto,
                "local_only" => ImageMode::LocalOnly,
                _ => ImageMode::Server,
            },
            storage: text("local_image_storage", "local"),
            overwrite: on("local_image_overwrite", false),
            mappings: mappings(&text("local_image_mapping", "")),
        }
    }
}
