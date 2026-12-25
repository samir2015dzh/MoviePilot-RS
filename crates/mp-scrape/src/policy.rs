//! 刮削开关（Python `ScrapingOption`、`ScrapingConfig` 与 `ScrapingPolicy`/`ScrapingTarget`/`ScrapingMetadata`）。
//!
//! 系统配置 `ScrapingSwitchs` 是 `{"<目标>_<元数据>": 策略}` 字典，键按第一个下划线拆开后**原样**保存
//! （不改大小写），查询时用枚举名的小写形式，所以只有小写英文键生效；值可以是布尔（旧版开关：真为仅缺失、
//! 假为跳过）、策略值或不区分大小写的策略名。无法识别的字符串报 `ValueError`（整份配置失效，与 Python
//! 构造失败一致），其他类型记错误日志并保留默认的仅缺失。

use indexmap::IndexMap;
use serde_json::Value;

use crate::error::PyError;

macro_rules! name_value_enum {
    ($(#[$meta:meta])* $name:ident, $label:literal, { $($(#[$vmeta:meta])* $variant:ident = ($key:literal, $value:literal)),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            /// 全部成员（声明顺序）。
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// 成员名（Python `member.name`）。
            #[must_use]
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $key,)+
                }
            }

            /// 成员值（Python `member.value`）。
            #[must_use]
            pub fn value(self) -> &'static str {
                match self {
                    $(Self::$variant => $value,)+
                }
            }

            /// `NameValueEnum(text)`：先按值，再按不区分大小写的成员名；失败时报
            /// `ValueError: '<text>' is not a valid <枚举>`。
            pub fn parse(text: &str) -> Result<Self, PyError> {
                if let Some(member) = Self::ALL.iter().find(|m| m.value() == text) {
                    return Ok(*member);
                }
                let lower = text.to_lowercase();
                Self::ALL
                    .iter()
                    .find(|m| m.name().to_lowercase() == lower)
                    .copied()
                    .ok_or_else(|| {
                        PyError::value(format!(
                            "{} is not a valid {}",
                            mp_config::str_repr(text),
                            $label
                        ))
                    })
            }
        }
    };
}

name_value_enum!(
    /// 已有元数据的处理策略。
    ScrapingPolicy, "ScrapingPolicy", {
        /// 仅缺失
        MissingOnly = ("MISSINGONLY", "仅缺失"),
        /// 跳过
        Skip = ("SKIP", "跳过"),
        /// 覆盖
        Overwrite = ("OVERWRITE", "覆盖"),
    }
);

name_value_enum!(
    /// 刮削目标层级。
    ScrapingTarget, "ScrapingTarget", {
        /// 电影
        Movie = ("MOVIE", "电影"),
        /// 电视剧
        Tv = ("TV", "电视剧"),
        /// 季
        Season = ("SEASON", "季"),
        /// 集
        Episode = ("EPISODE", "集"),
    }
);

name_value_enum!(
    /// 元数据与图片类型。
    ScrapingMetadata, "ScrapingMetadata", {
        /// NFO
        Nfo = ("NFO", "NFO"),
        /// 海报
        Poster = ("POSTER", "海报"),
        /// 背景图
        Backdrop = ("BACKDROP", "背景图"),
        /// 标志
        Logo = ("LOGO", "Logo"),
        /// 横幅图
        Banner = ("BANNER", "横幅图"),
        /// 缩略图
        Thumb = ("THUMB", "缩略图"),
        /// 光盘图
        Disc = ("DISC", "光盘图"),
        /// 透明艺术图
        Clearart = ("CLEARART", "透明艺术图"),
        /// 横版缩略图
        Landscape = ("LANDSCAPE", "横版缩略图"),
    }
);

/// 一项刮削开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrapingOption {
    /// 目标
    pub target: ScrapingTarget,
    /// 元数据
    pub metadata: ScrapingMetadata,
    /// 策略
    pub policy: ScrapingPolicy,
}

impl ScrapingOption {
    /// `ScrapingOption(type, metadata, value)`：目标与元数据按 `NameValueEnum` 解析；值为布尔时真为仅缺失、
    /// 假为跳过，字符串按策略解析，其他类型记错误日志并保留仅缺失。
    pub fn parse(target: &str, metadata: &str, value: &Value) -> Result<Self, PyError> {
        let target = ScrapingTarget::parse(target)?;
        let metadata = ScrapingMetadata::parse(metadata)?;
        let policy = match value {
            Value::Bool(true) => ScrapingPolicy::MissingOnly,
            Value::Bool(false) => ScrapingPolicy::Skip,
            // 官方版的写法：`always` 是覆盖的旧名；`upgrade` 只在音质提升时替换，影视没有对应的判断，按仅缺失处理。
            Value::String(text) if text == "always" => ScrapingPolicy::Overwrite,
            Value::String(text) if text.eq_ignore_ascii_case("upgrade") || text == "质量升级" => {
                ScrapingPolicy::MissingOnly
            }
            Value::String(text) => ScrapingPolicy::parse(text)?,
            other => {
                tracing::error!(
                    "无效的刮削选项：type={}, metadata={}, value={}",
                    target.value(),
                    metadata.value(),
                    mp_media::text::py_str(other)
                );
                ScrapingPolicy::MissingOnly
            }
        };
        Ok(Self {
            target,
            metadata,
            policy,
        })
    }

    /// 是否跳过。
    #[must_use]
    pub fn is_skip(&self) -> bool {
        self.policy == ScrapingPolicy::Skip
    }

    /// 是否覆盖。
    #[must_use]
    pub fn is_overwrite(&self) -> bool {
        self.policy == ScrapingPolicy::Overwrite
    }
}

/// 默认开关（全部为仅缺失）：电影 9 项、电视剧 8 项（无光盘图）、季 6 项、集 2 项。
pub const DEFAULT_SWITCHES: &[(&str, &[&str])] = &[
    (
        "movie",
        &[
            "nfo",
            "poster",
            "backdrop",
            "logo",
            "disc",
            "banner",
            "thumb",
            "clearart",
            "landscape",
        ],
    ),
    (
        "tv",
        &[
            "nfo",
            "poster",
            "backdrop",
            "logo",
            "banner",
            "thumb",
            "clearart",
            "landscape",
        ],
    ),
    (
        "season",
        &["nfo", "poster", "backdrop", "banner", "thumb", "landscape"],
    ),
    ("episode", &["nfo", "thumb"]),
];

/// 刮削开关表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapingConfig {
    policies: IndexMap<(String, String), ScrapingOption>,
}

impl Default for ScrapingConfig {
    fn default() -> Self {
        Self::from_value(None).unwrap_or_else(|_| unreachable!("默认开关总是有效"))
    }
}

impl ScrapingConfig {
    /// 默认开关的键（`get_default_config` 的顺序）。
    #[must_use]
    pub fn default_keys() -> Vec<String> {
        DEFAULT_SWITCHES
            .iter()
            .flat_map(|(target, items)| items.iter().map(move |item| format!("{target}_{item}")))
            .collect()
    }

    /// `ScrapingConfig(config_dict)`：用户配置覆盖默认开关（`None`/空值视为空字典）。非字典的配置在 Python
    /// 中调用 `.items()` 失败（`AttributeError`）。
    pub fn from_value(config: Option<&Value>) -> Result<Self, PyError> {
        let mut merged: IndexMap<String, Value> = Self::default_keys()
            .into_iter()
            .map(|key| (key, Value::String("仅缺失".to_owned())))
            .collect();
        match config {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (key, value) in map {
                    merged.insert(key.clone(), value.clone());
                }
            }
            Some(other) if !mp_media::text::truthy(Some(other)) => {}
            Some(other) => {
                return Err(PyError::attribute(format!(
                    "'{}' object has no attribute 'items'",
                    mp_media::text::py_type_name(other)
                )));
            }
        }
        let mut policies = IndexMap::new();
        for (key, value) in merged {
            // 官方版的音乐开关（`music_nfo` 等）用不到，跳过。
            if let Some((item, metadata)) = key.split_once('_')
                && item != "music"
            {
                let option = ScrapingOption::parse(item, metadata, &value)?;
                policies.insert((item.to_owned(), metadata.to_owned()), option);
            }
        }
        Ok(Self { policies })
    }

    /// `option(target, metadata)`：按枚举名小写查找，未配置的组合为跳过。
    #[must_use]
    pub fn option(&self, target: ScrapingTarget, metadata: ScrapingMetadata) -> ScrapingOption {
        let key = (target.name().to_lowercase(), metadata.name().to_lowercase());
        self.policies.get(&key).copied().unwrap_or(ScrapingOption {
            target,
            metadata,
            policy: ScrapingPolicy::Skip,
        })
    }

    /// `option(item, metadata)`（原始字符串）：原样查找；未配置时构造跳过选项，目标或元数据无效时报
    /// `ValueError`（Python 先求默认值）。
    pub fn option_raw(&self, item: &str, metadata: &str) -> Result<ScrapingOption, PyError> {
        let fallback = ScrapingOption::parse(item, metadata, &Value::Bool(false))?;
        Ok(self
            .policies
            .get(&(item.to_owned(), metadata.to_owned()))
            .copied()
            .unwrap_or(fallback))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// 官方版保存的开关不会让整份配置失效。
    #[test]
    fn official_switches_are_understood() {
        let switches = json!({"music_lyrics": "upgrade", "music_nfo": "覆盖", "movie_nfo": "always",
            "movie_poster": "overwrite", "tv_nfo": "upgrade", "tv_poster": "skip"});
        let config = ScrapingConfig::from_value(Some(&switches)).unwrap();
        let policy = |target, metadata| config.option(target, metadata).policy;
        assert_eq!(
            policy(ScrapingTarget::Movie, ScrapingMetadata::Nfo),
            ScrapingPolicy::Overwrite
        );
        assert_eq!(
            policy(ScrapingTarget::Movie, ScrapingMetadata::Poster),
            ScrapingPolicy::Overwrite
        );
        assert_eq!(
            policy(ScrapingTarget::Tv, ScrapingMetadata::Nfo),
            ScrapingPolicy::MissingOnly
        );
        assert_eq!(
            policy(ScrapingTarget::Tv, ScrapingMetadata::Poster),
            ScrapingPolicy::Skip
        );
    }
}
