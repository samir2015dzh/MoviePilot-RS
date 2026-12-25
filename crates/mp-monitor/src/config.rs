//! 目录监控配置：`Directories` 中的下载目录（含 `monitor_type`/`monitor_mode`）与存储身份。

use std::path::Path;
use std::sync::Arc;

use mp_meta::identity::{MUSIC_TYPE, MediaType};
use mp_naming::directory::DirectoryConf;
use mp_storage::instances::{StorageSnapshot, storages};
use serde_json::Value;
use tracing::warn;

use crate::dispatcher::MediaTypeSource;
use crate::paths;

/// 系统配置来源（每次调用读取当前值）。
pub trait MonitorConfigSource: Send + Sync {
    /// `SystemConfigKey.Directories` 原始值。
    fn directories(&self) -> Value;
    /// `SystemConfigKey.Storages` 原始值。
    fn storages(&self) -> Value;
}

/// 固定值的配置来源（测试用）。
#[derive(Debug, Clone, Default)]
pub struct StaticConfig {
    /// 目录配置。
    pub directories: Value,
    /// 存储配置。
    pub storages: Value,
}

impl MonitorConfigSource for StaticConfig {
    fn directories(&self) -> Value {
        self.directories.clone()
    }

    fn storages(&self) -> Value {
        self.storages.clone()
    }
}

/// 一条下载目录配置及其监控模式。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorDirectory {
    /// 目录规则字段。
    pub conf: DirectoryConf,
    /// 监控模式（`fast`/`compatibility`；缺省为 `fast`）。
    pub monitor_mode: Option<String>,
}

impl MonitorDirectory {
    /// 官方版的音乐目录，Rust 版不处理。
    #[must_use]
    pub fn is_music(&self) -> bool {
        self.conf.media_type.as_deref() == Some(MUSIC_TYPE)
    }

    /// 生效的监控模式（`monitor_mode or "fast"`）。
    #[must_use]
    pub fn effective_mode(&self) -> &str {
        self.monitor_mode
            .as_deref()
            .filter(|m| !m.is_empty())
            .unwrap_or("fast")
    }

    /// 下载目录存储（`storage or "local"`）。
    #[must_use]
    pub fn storage(&self) -> &str {
        self.conf
            .storage
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("local")
    }
}

/// 有下载目录的配置，按优先级稳定排序（Python `DirectoryHelper.get_download_dirs`）。
#[must_use]
pub fn download_dirs(directories: &Value) -> Vec<MonitorDirectory> {
    let mut out: Vec<MonitorDirectory> = directories
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|v| v.is_object())
                .map(|v| MonitorDirectory {
                    conf: DirectoryConf::from_value(v),
                    monitor_mode: match v.get("monitor_mode") {
                        None => Some("fast".to_owned()),
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(_) => None,
                    },
                })
                .filter(|d| {
                    d.conf
                        .download_path
                        .as_deref()
                        .is_some_and(|p| !p.is_empty())
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|d| d.conf.priority.unwrap_or(0));
    out
}

/// 存储身份快照（配置无效时为空）。
#[must_use]
pub fn storage_snapshot(storages_value: &Value) -> StorageSnapshot {
    StorageSnapshot::new(&storages(storages_value).unwrap_or_default())
}

/// 把目录的下载与媒体库存储固定为实例 ID（Python `StorageSnapshot.bind_directory`）。
#[must_use]
pub fn bind_directory(
    snapshot: &StorageSnapshot,
    mut directory: MonitorDirectory,
) -> MonitorDirectory {
    for field in [
        &mut directory.conf.storage,
        &mut directory.conf.library_storage,
    ] {
        if let Some(value) = field.as_ref().filter(|v| !v.is_empty()) {
            let id = snapshot.get_id(value);
            if &id != value {
                *field = Some(id);
            }
        }
    }
    directory
}

/// 按当前目录配置解析事件的媒体类型（Python `_get_monitor_media_type`）。
pub struct DirectoryMediaTypes {
    config: Arc<dyn MonitorConfigSource>,
}

impl std::fmt::Debug for DirectoryMediaTypes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryMediaTypes")
            .finish_non_exhaustive()
    }
}

impl DirectoryMediaTypes {
    /// 新建。
    #[must_use]
    pub fn new(config: Arc<dyn MonitorConfigSource>) -> Self {
        Self { config }
    }
}

/// 事件路径命中的监控目录；嵌套时取最具体的。
fn monitored_directory(
    directories: &Value,
    storages_value: &Value,
    storage: &str,
    event_path: &Path,
) -> Option<MonitorDirectory> {
    let references = storage_snapshot(storages_value).references();
    let resolve = |s: &str| references.get(s).cloned().unwrap_or_else(|| s.to_owned());
    let storage_id = resolve(storage);
    let mut best: Option<(MonitorDirectory, usize)> = None;
    for dir in download_dirs(directories) {
        if dir.conf.monitor_type.as_deref() != Some("monitor") {
            continue;
        }
        if resolve(dir.storage()) != storage_id {
            continue;
        }
        let Some(download_path) = dir.conf.download_path.as_deref() else {
            continue;
        };
        if !mp_storage::pathutil::is_relative_to(event_path, download_path) {
            continue;
        }
        let depth = paths::parts_len(Path::new(download_path));
        if best.as_ref().is_none_or(|(_, d)| depth > *d) {
            best = Some((dir, depth));
        }
    }
    best.map(|(dir, _)| dir)
}

/// 媒体类型解析（纯函数，契约回放直接调用）。
#[must_use]
pub fn monitor_media_type(
    directories: &Value,
    storages_value: &Value,
    storage: &str,
    event_path: &Path,
) -> Option<MediaType> {
    let dir = monitored_directory(directories, storages_value, storage, event_path)?;
    let media_type = dir.conf.media_type.as_deref().filter(|m| !m.is_empty())?;
    let parsed = MediaType::from_zh(media_type);
    if parsed.is_none() {
        warn!(
            "目录监控 {} 配置了未知媒体类型：{media_type}",
            dir.conf.download_path.as_deref().unwrap_or_default()
        );
    }
    parsed
}

impl MediaTypeSource for DirectoryMediaTypes {
    fn monitor_media_type(&self, storage: &str, event_path: &Path) -> Option<MediaType> {
        monitor_media_type(
            &self.config.directories(),
            &self.config.storages(),
            storage,
            event_path,
        )
    }

    fn ignored(&self, storage: &str, event_path: &Path) -> bool {
        monitored_directory(
            &self.config.directories(),
            &self.config.storages(),
            storage,
            event_path,
        )
        .is_some_and(|dir| dir.is_music())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_the_music_directory_is_ignored() {
        let source = DirectoryMediaTypes::new(Arc::new(StaticConfig {
            directories: json!([
                {"download_path": "/dl", "monitor_type": "monitor", "media_type": "电影"},
                {"download_path": "/dl/music", "monitor_type": "monitor", "media_type": "音乐"},
            ]),
            storages: json!([]),
        }));
        assert!(source.ignored("local", Path::new("/dl/music/a.flac")));
        assert!(!source.ignored("local", Path::new("/dl/a.mkv")));
        assert!(!source.ignored("local", Path::new("/other/a.mkv")));
    }
}
