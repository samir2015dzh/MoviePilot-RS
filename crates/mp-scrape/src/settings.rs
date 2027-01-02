//! 刮削用到的运行配置快照（Python 每次调用时读取的 `get_runtime_setting` 与 `ChainRuntimeConfig`）。

use std::sync::Arc;

use crate::layout::LayoutSettings;
use crate::preferences::ArtworkPreferences;

/// 刮削配置快照。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ScrapeSettings {
    /// `SCRAP_SOURCE`：未指定 `scrape_source` 的媒体使用的刮削数据源
    pub scrap_source: String,
    /// `RECOGNIZE_SOURCE`
    pub recognize_source: String,
    /// `TMDB_LOCALE`
    pub tmdb_locale: String,
    /// `TMDB_IMAGE_DOMAIN`
    pub tmdb_image_domain: String,
    /// `TMDB_SCRAP_ORIGINAL_IMAGE`：图片按媒体原语言查询
    pub tmdb_scrap_original_image: bool,
    /// `SCRAP_SEASON_IMAGE_TO_ROOT`
    pub season_image_to_root: bool,
    /// `SCRAP_IMAGE_ALIAS`
    pub image_alias: bool,
    /// `SCRAP_4K_BACKGROUND`
    pub scrap_4k_background: bool,
    /// `RMT_MEDIAEXT`（视频文件后缀）
    pub video_extensions: Vec<String>,
    /// `RENAME_FORMAT_S0_NAMES`（特别篇季目录名）
    pub season_zero_names: Vec<String>,
    /// 图片偏好（系统配置 `ScrapingArtwork`）
    pub artwork: ArtworkPreferences,
}

impl ScrapeSettings {
    /// 由部署配置构造。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            scrap_source: settings.scrap_source.clone(),
            recognize_source: settings.recognize_source.clone(),
            tmdb_locale: settings.tmdb_locale.clone(),
            tmdb_image_domain: settings.tmdb_image_domain.clone(),
            tmdb_scrap_original_image: settings.tmdb_scrap_original_image,
            season_image_to_root: settings.scrap_season_image_to_root,
            image_alias: settings.scrap_image_alias,
            scrap_4k_background: settings.scrap_4k_background,
            video_extensions: settings.rmt_mediaext.clone(),
            season_zero_names: settings.rename_format_s0_names.clone(),
            artwork: ArtworkPreferences::default(),
        }
    }

    /// 路径规则用到的部分。
    #[must_use]
    pub fn layout(&self) -> LayoutSettings {
        LayoutSettings {
            season_image_to_root: self.season_image_to_root,
            image_alias: self.image_alias,
        }
    }

    /// 是否视频文件后缀（`suffix.lower() in RMT_MEDIAEXT`）。
    #[must_use]
    pub fn is_video_suffix(&self, suffix: &str) -> bool {
        !suffix.is_empty()
            && self
                .video_extensions
                .iter()
                .any(|ext| *ext == suffix.to_lowercase())
    }

    /// 媒体的刮削数据源（`mediainfo.scrape_source or SCRAP_SOURCE`）。
    #[must_use]
    pub fn scrape_source<'a>(&'a self, media: &'a mp_recognize::MediaInfo) -> &'a str {
        media
            .get("scrape_source")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.scrap_source)
    }
}

/// 配置快照的提供者（每次刮削调用时读取，对应 Python 的运行时配置热更新）。
pub type SettingsProvider = Arc<dyn Fn() -> ScrapeSettings + Send + Sync>;
