//! 发送媒体列表、种子列表所需的展示字段。
//!
//! Python 直接传 `MediaInfo`/`Context` 并在渠道内调用 `MetaInfo` 识别标题；识别逻辑属于
//! 元数据模块，这里由调用方预先算好 `season_episode` 等字段（契约记录了 Python 的识别结果）。

use serde::Deserialize;
use serde_json::Value;

/// 媒体信息中渠道用到的字段。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct MediaCard {
    /// `title_year`
    pub title_year: String,
    /// `type.value`（“电影”/“电视剧”）
    #[serde(rename = "type")]
    pub media_type: Option<String>,
    /// `vote_average`（按 Python `str()` 输出）
    #[serde(default)]
    pub vote_average: Value,
    /// `detail_link`
    pub detail_link: Option<String>,
    /// `get_message_image()`
    pub message_image: Option<String>,
    /// `get_poster_image()`
    pub poster_image: Option<String>,
}

/// 种子上下文中渠道用到的字段。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct TorrentCard {
    /// 站点名
    pub site_name: Option<String>,
    /// 种子标题
    pub title: Option<String>,
    /// 副标题
    pub description: Option<String>,
    /// 大小（数字或字符串）
    #[serde(default)]
    pub size: Value,
    /// 做种数
    #[serde(default)]
    pub seeders: Value,
    /// 详情页
    pub page_url: Option<String>,
    /// 上传系数
    #[serde(default)]
    pub uploadvolumefactor: Value,
    /// 下载系数
    #[serde(default)]
    pub downloadvolumefactor: Value,
    /// 识别到的媒体
    pub media: Option<MediaCard>,
    /// `MetaInfo(title, description).season_episode`
    #[serde(default)]
    pub season_episode: String,
    /// `resource_term`
    #[serde(default)]
    pub resource_term: String,
    /// `video_term`
    #[serde(default)]
    pub video_term: String,
    /// `release_group`
    #[serde(default)]
    pub release_group: String,
    /// `TorrentInfo.volume_factor`
    #[serde(default)]
    pub volume_factor: String,
}
