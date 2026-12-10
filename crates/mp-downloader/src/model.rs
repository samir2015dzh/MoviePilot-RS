//! 下载器统一模型：`DownloaderTorrent`、`DownloaderFile`、`DownloaderInfo` 与状态枚举
//! （`app/schemas/transfer.py`、`dashboard.py`、`types.py`）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 下载器任务（`DownloaderTorrent`），字段顺序与 Python 模型一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct DownloaderTorrent {
    pub downloader: Option<String>,
    pub hash: Option<String>,
    pub title: Option<String>,
    pub site_name: Option<String>,
    pub name: Option<String>,
    pub year: Option<String>,
    pub season_episode: Option<String>,
    pub path: Option<String>,
    /// 任务总大小（字节）
    pub size: Option<f64>,
    /// 选中下载的文件总大小（字节）
    pub selected_size: Option<f64>,
    /// 整理轮询中尚未下载完成的文件（相对任务内容路径）
    pub incomplete_files: Option<Vec<String>>,
    /// 完成百分比
    pub progress: Option<f64>,
    /// 统一状态（[`DownloadTaskState`] 的值）
    pub state: Option<String>,
    pub upspeed: Option<String>,
    pub dlspeed: Option<String>,
    pub tags: Option<String>,
    pub save_path: Option<String>,
    pub content_path: Option<String>,
    pub category: Option<String>,
    /// 下载限速（KB/s）
    pub download_limit: Option<f64>,
    /// 上传限速（KB/s）
    pub upload_limit: Option<f64>,
    pub ratio_limit: Option<f64>,
    /// 做种时间限制（分钟）
    pub seeding_time_limit: Option<i64>,
    pub trackers: Option<Vec<String>>,
    pub media: Option<Value>,
    pub userid: Option<String>,
    pub username: Option<String>,
    pub left_time: Option<String>,
}

impl Default for DownloaderTorrent {
    fn default() -> Self {
        Self {
            downloader: None,
            hash: None,
            title: None,
            site_name: None,
            name: None,
            year: None,
            season_episode: None,
            path: None,
            size: Some(0.0),
            selected_size: None,
            incomplete_files: None,
            progress: Some(0.0),
            state: Some(DownloadTaskState::Downloading.as_str().to_owned()),
            upspeed: None,
            dlspeed: None,
            tags: None,
            save_path: None,
            content_path: None,
            category: None,
            download_limit: None,
            upload_limit: None,
            ratio_limit: None,
            seeding_time_limit: None,
            trackers: Some(Vec::new()),
            media: None,
            userid: None,
            username: None,
            left_time: None,
        }
    }
}

/// 下载器文件项（`DownloaderFile`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloaderFile {
    /// 文件索引（整数或文本）
    pub id: Option<Value>,
    /// 任务内相对路径
    pub name: String,
    /// 大小（字节）
    pub size: Option<i64>,
    /// 优先级
    pub priority: Option<i64>,
    /// 完成进度（0~1）
    pub progress: Option<f64>,
}

/// 下载器传输统计（`DownloaderInfo`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloaderInfo {
    /// 下载速度（字节/秒）
    pub download_speed: Option<f64>,
    /// 上传速度（字节/秒）
    pub upload_speed: Option<f64>,
    /// 累计下载量（字节）
    pub download_size: Option<f64>,
    /// 累计上传量（字节）
    pub upload_size: Option<f64>,
    /// 可用空间（字节）
    pub free_space: Option<f64>,
}

/// 查询任务时的状态范围（`TorrentQueryStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentQueryStatus {
    /// 全部
    All,
    /// 可整理
    Transfer,
    /// 下载中
    Downloading,
    /// 已完成
    Completed,
    /// 已暂停
    Paused,
}

impl TorrentQueryStatus {
    /// 枚举值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Transfer => "transfer",
            Self::Downloading => "downloading",
            Self::Completed => "completed",
            Self::Paused => "paused",
        }
    }

    /// `_normalize_query_status`：兼容旧状态名与中文别名，空值或未知值为 `All`。
    #[must_use]
    pub fn normalize(status: Option<&str>) -> Self {
        let text = mp_config::py_strip(status.unwrap_or_default()).to_lowercase();
        match text.as_str() {
            "可转移" | "transfer" => Self::Transfer,
            "下载中" | "downloading" => Self::Downloading,
            "completed" | "complete" | "seeding" | "完成" | "已完成" => Self::Completed,
            "paused" | "pause" | "暂停" | "已暂停" => Self::Paused,
            // "" / "all" / "全部" 与未知值
            _ => Self::All,
        }
    }
}

/// 统一任务状态（`DownloadTaskState`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadTaskState {
    /// 下载中
    Downloading,
    /// 已暂停
    Paused,
    /// 已完成
    Completed,
}

impl DownloadTaskState {
    /// 枚举值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
        }
    }
}
