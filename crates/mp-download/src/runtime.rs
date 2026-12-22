//! 下载器运行时：`ChainBase` 上下载器相关入口（Python `app/chain/base.py`），改动任务的入口在
//! [`DOWNLOADER_TASK_LOCKS`] 内执行（`_hold_task_locks`）。
//!
//! 目前只有 qBittorrent 一个下载器模块（`QbittorrentModule`），模块返回 `None`（实例不可用）原样传出。

use std::sync::{Arc, PoisonError, RwLock};

use mp_downloader::qbittorrent::module::{ConfigReader, ModuleDeps, TagReader};
use mp_downloader::qbittorrent::{
    ClientDeps, DownloadContent, PendingCheckRequest, QbittorrentModule, SubmitRequest, TextOrList,
    UpdateTorrent, UpdateTorrentResult, default_random_string,
};
use mp_downloader::{
    DownloadResult, DownloaderInfo, DownloaderTorrent, PendingDownloadCheckResult,
};
use mp_meta::ParseOptions;
use serde_json::Value;

use crate::locks::DOWNLOADER_TASK_LOCKS;

/// 已装配的下载器模块与 `Downloaders` 配置读取器。
#[derive(Clone)]
pub struct DownloaderRuntime {
    qbittorrent: Arc<QbittorrentModule>,
    config_reader: ConfigReader,
    /// 装配时建立的配置快照；配置读取器由调用方给出时为空
    snapshot: Option<Arc<RwLock<Value>>>,
}

impl std::fmt::Debug for DownloaderRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloaderRuntime").finish_non_exhaustive()
    }
}

/// 提交内容对应的任务锁键（`torrent_rules.download_hashes`）：种子字节取 v1/v2 哈希，磁力链接取 `xt`，
/// 本地路径读取文件后计算（读不到时不加锁，与 Python 下载链只对已读出的内容计算一致）。
fn submit_lock_keys(content: &DownloadContent) -> Vec<String> {
    let hashes = match content {
        DownloadContent::Bytes(bytes) => mp_torrent::download_hashes(bytes),
        DownloadContent::Text(text) => mp_torrent::parse::download_hashes_text(text),
        DownloadContent::Path(path) => std::fs::read(path)
            .map(|bytes| mp_torrent::download_hashes(&bytes))
            .unwrap_or_default(),
    };
    hashes.into_iter().collect()
}

/// `str | list[str]` 的哈希参数转为下载器调用参数。
fn ids(hashs: &[String]) -> TextOrList {
    TextOrList::List(hashs.to_vec())
}

impl DownloaderRuntime {
    /// 包装已初始化的 qBittorrent 模块；`config_reader` 读取系统配置 `Downloaders`（与模块用同一来源）。
    #[must_use]
    pub fn new(qbittorrent: Arc<QbittorrentModule>, config_reader: ConfigReader) -> Self {
        Self {
            qbittorrent,
            config_reader,
            snapshot: None,
        }
    }

    /// 按启动时读到的系统配置 `Downloaders` 装配并初始化下载器模块（`ModuleManager.load_modules`）。
    ///
    /// 模块看到的是装配或最近一次 [`Self::reload`] 时的配置快照，与实例保持一致。实例登录失败只记录日志，不影响
    /// 启动（Python 同样只记录初始化错误）。
    pub async fn assemble(
        downloaders: Value,
        torrent_tag: TagReader,
        meta_options: Arc<ParseOptions>,
        client: ClientDeps,
    ) -> Self {
        let snapshot = Arc::new(RwLock::new(downloaders));
        let reader = Arc::clone(&snapshot);
        let config_reader: ConfigReader = Arc::new(move || {
            reader
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
        let module = Arc::new(QbittorrentModule::new(ModuleDeps {
            config_reader: Arc::clone(&config_reader),
            torrent_tag,
            meta_options,
            client,
            random_string: default_random_string(),
        }));
        let runtime = Self {
            qbittorrent: module,
            config_reader,
            snapshot: Some(snapshot),
        };
        runtime.init_module().await;
        runtime
    }

    async fn init_module(&self) {
        if let Err(error) = self.qbittorrent.init_module().await {
            tracing::warn!("下载器模块初始化失败：{error}");
        }
    }

    /// 换成新的 `Downloaders` 配置并重建实例；重建完成前仍由旧实例应答，单个实例失败只记日志。
    pub async fn reload(&self, downloaders: Value) {
        if let Some(snapshot) = &self.snapshot {
            *snapshot.write().unwrap_or_else(PoisonError::into_inner) = downloaders;
        }
        self.init_module().await;
    }

    /// 最近一次初始化是否有实例失败。
    #[must_use]
    pub fn has_init_errors(&self) -> bool {
        !self.qbittorrent.get_init_errors().is_empty()
    }

    /// qBittorrent 模块。
    #[must_use]
    pub fn qbittorrent(&self) -> &Arc<QbittorrentModule> {
        &self.qbittorrent
    }

    /// 当前系统配置 `Downloaders` 原值。
    #[must_use]
    pub fn downloaders_config(&self) -> Value {
        (self.config_reader)()
    }

    /// 已配置下载器的类型（按名称取首个配置，`str(type or "").casefold()`）；没有该名称时为 `None`。
    #[must_use]
    pub fn downloader_kind(&self, name: &str) -> Option<String> {
        let config = self.downloaders_config();
        let item = config
            .as_array()?
            .iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(name))?;
        Some(
            item.get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_lowercase(),
        )
    }

    /// `list_torrents`。
    pub async fn list_torrents(
        &self,
        status: Option<&str>,
        hashs: Option<&[String]>,
        downloader: Option<&str>,
        include_all_tags: bool,
    ) -> Option<Vec<DownloaderTorrent>> {
        let hashs = hashs.map(ids);
        self.qbittorrent
            .list_torrents(status, hashs.as_ref(), downloader, include_all_tags)
            .await
    }

    /// `start_torrents`（持任务锁）。
    pub async fn start_torrents(&self, hashs: &[String], downloader: Option<&str>) -> Option<bool> {
        DOWNLOADER_TASK_LOCKS
            .hold(
                hashs,
                self.qbittorrent.start_torrents(&ids(hashs), downloader),
            )
            .await
    }

    /// `stop_torrents`（持任务锁）。
    pub async fn stop_torrents(&self, hashs: &[String], downloader: Option<&str>) -> Option<bool> {
        DOWNLOADER_TASK_LOCKS
            .hold(
                hashs,
                self.qbittorrent.stop_torrents(&ids(hashs), downloader),
            )
            .await
    }

    /// `set_torrents_tag`（持任务锁）。
    pub async fn set_torrents_tag(
        &self,
        hashs: &[String],
        tags: &[String],
        downloader: Option<&str>,
    ) -> Option<bool> {
        DOWNLOADER_TASK_LOCKS
            .hold(
                hashs,
                self.qbittorrent
                    .set_torrents_tag(&ids(hashs), tags, downloader),
            )
            .await
    }

    /// `update_torrent`（持任务锁）。
    pub async fn update_torrent(
        &self,
        hash_string: &str,
        downloader: Option<&str>,
        update: &UpdateTorrent,
    ) -> Option<UpdateTorrentResult> {
        DOWNLOADER_TASK_LOCKS
            .hold(
                [hash_string],
                self.qbittorrent
                    .update_torrent(hash_string, downloader, update),
            )
            .await
    }

    /// `remove_torrents`（持任务锁）。
    pub async fn remove_torrents(
        &self,
        hashs: &[String],
        delete_file: bool,
        downloader: Option<&str>,
    ) -> Option<bool> {
        DOWNLOADER_TASK_LOCKS
            .hold(
                hashs,
                self.qbittorrent
                    .remove_torrents(&ids(hashs), delete_file, downloader),
            )
            .await
    }

    /// `transfer_completed`（持任务锁）。
    pub async fn transfer_completed(&self, hashs: &str, downloader: Option<&str>) {
        DOWNLOADER_TASK_LOCKS
            .hold(
                [hashs],
                self.qbittorrent.transfer_completed(hashs, downloader),
            )
            .await;
    }

    /// `ChainBase.download`：提交种子并按需选集或受理已有任务；整个调用持有按种子哈希的任务锁
    /// （同一任务内可重入，下载链可在外层再持锁覆盖结算）。实例不可用或模块出错为 `None`。
    pub async fn download(&self, request: &SubmitRequest) -> Option<DownloadResult> {
        let keys = submit_lock_keys(&request.content);
        DOWNLOADER_TASK_LOCKS
            .hold(&keys, self.qbittorrent.download(request))
            .await
    }

    /// `ChainBase.confirm_pending_download`：按已知哈希核对已受理但未确认的提交，持有这些哈希的任务锁。
    pub async fn confirm_pending_download(
        &self,
        request: &PendingCheckRequest,
    ) -> Option<PendingDownloadCheckResult> {
        DOWNLOADER_TASK_LOCKS
            .hold(
                &request.hashes,
                self.qbittorrent.confirm_pending_download(request),
            )
            .await
    }

    /// `downloader_info`。
    pub async fn downloader_info(&self, downloader: Option<&str>) -> Option<Vec<DownloaderInfo>> {
        self.qbittorrent.downloader_info(downloader).await
    }

    /// `_rename_qb_root`：通过 qBittorrent 的 `renameFolder` 改任务根目录名；实例或客户端不可用、调用出错时为
    /// `false`（不持任务锁，与 Python 一致）。
    pub async fn rename_qb_root(
        &self,
        downloader: &str,
        hash: &str,
        old_name: &str,
        new_name: &str,
    ) -> bool {
        let Some(api) = self
            .qbittorrent
            .get_instance(Some(downloader))
            .and_then(|server| server.api())
        else {
            return false;
        };
        api.torrents_rename_folder(hash, old_name, new_name)
            .await
            .is_ok()
    }

    /// 定时任务 `scheduler_job`：巡检下载器连接（Python 同时巡检 TMDB 缓存与 Emby，尚未接入）。
    pub async fn scheduler_job(&self) {
        self.qbittorrent.scheduler_job().await;
    }

    /// `_download_file_deleted`：下载源文件被删除时，按查询到的下载器实例删除任务（不删文件）。
    ///
    /// 返回应发出的 `DownloadDeleted` 事件载荷（`hash` 与查询到的任务）；事件没有哈希或下载器中没有对应任务时为
    /// `None`。查询到的任务都没有实例名时按默认实例删除。
    pub async fn download_file_deleted(&self, event_data: &Value) -> Option<Value> {
        let hash = event_data
            .get("hash")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())?
            .to_owned();
        tracing::warn!("检测到下载源文件被删除，删除下载任务（不含文件）：{hash}");
        let hashs = [hash.clone()];
        let torrents = self
            .list_torrents(None, Some(&hashs), None, false)
            .await
            .unwrap_or_default();
        if torrents.is_empty() {
            tracing::info!("没有在下载器中查询到 {hash} 对应的下载任务");
            return None;
        }
        let mut downloaders: Vec<&str> = Vec::new();
        for torrent in &torrents {
            if let Some(name) = torrent.downloader.as_deref().filter(|d| !d.is_empty())
                && !downloaders.contains(&name)
            {
                downloaders.push(name);
            }
        }
        if downloaders.is_empty() {
            self.remove_torrents(&hashs, false, None).await;
        } else {
            for downloader in downloaders {
                self.remove_torrents(&hashs, false, Some(downloader)).await;
            }
        }
        let torrents: Vec<Value> = torrents
            .iter()
            .map(|torrent| serde_json::to_value(torrent).unwrap_or(Value::Null))
            .collect();
        Some(serde_json::json!({ "hash": hash, "torrents": torrents }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_keys_follow_download_hashes() {
        let magnet = "magnet:?xt=urn:btih:ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD&dn=x";
        assert_eq!(
            submit_lock_keys(&DownloadContent::Text(magnet.to_owned())),
            ["abcdefabcdefabcdefabcdefabcdefabcdefabcd"]
        );
        assert!(submit_lock_keys(&DownloadContent::Text("https://x".to_owned())).is_empty());
        let single = b"d4:infod6:lengthi5e4:name5:a.mkv6:pieces0:ee".to_vec();
        assert_eq!(submit_lock_keys(&DownloadContent::Bytes(single)).len(), 1);
        assert!(
            submit_lock_keys(&DownloadContent::Path("/nonexistent/x.torrent".into())).is_empty()
        );
    }
}
