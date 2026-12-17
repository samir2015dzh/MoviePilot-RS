//! 目录监控用到的运行配置（Python 每次使用时读取的 `get_runtime_setting`）。

use std::path::PathBuf;
use std::sync::Arc;

/// 目录监控配置快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorSettings {
    /// `RMT_MEDIAEXT`。
    pub media_extensions: Vec<String>,
    /// `RMT_SUBEXT`。
    pub subtitle_extensions: Vec<String>,
    /// `RMT_AUDIOEXT`。
    pub audio_extensions: Vec<String>,
    /// `DOWNLOAD_TMPEXT`：下载临时文件后缀。
    pub download_tmpext: Vec<String>,
    /// `MONITOR_NETWORK_FAST_MODE`：网络文件系统也允许快速模式。
    pub network_fast_mode: bool,
    /// `MONITOR_POLL_DELAY_NETWORK`：网络文件系统的轮询扫描间隔（毫秒，0 为默认值）。
    pub poll_delay_network: i64,
    /// `MONITOR_RESCAN_DELAYS`：新增目录延迟重扫的轮次（原始文本）。
    pub rescan_delays: String,
    /// `CACHE_PATH`。
    pub cache_path: PathBuf,
}

impl MonitorSettings {
    /// 由部署配置构造。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            media_extensions: settings.rmt_mediaext.clone(),
            subtitle_extensions: settings.rmt_subext.clone(),
            audio_extensions: settings.rmt_audioext.clone(),
            download_tmpext: settings.download_tmpext.clone(),
            network_fast_mode: settings.monitor_network_fast_mode,
            poll_delay_network: settings.monitor_poll_delay_network,
            rescan_delays: settings.monitor_rescan_delays.clone(),
            cache_path: settings.cache_path(),
        }
    }

    /// 监控的全部扩展名（媒体 + 字幕 + 音轨）。
    #[must_use]
    pub fn all_extensions(&self) -> Vec<String> {
        let mut out = self.media_extensions.clone();
        out.extend(self.subtitle_extensions.iter().cloned());
        out.extend(self.audio_extensions.iter().cloned());
        out
    }
}

/// 配置来源（每次调用读取当前值，配置热更新后立即生效）。
pub type SettingsProvider = Arc<dyn Fn() -> MonitorSettings + Send + Sync>;

/// 固定配置的来源。
#[must_use]
pub fn fixed_settings(settings: MonitorSettings) -> SettingsProvider {
    Arc::new(move || settings.clone())
}
