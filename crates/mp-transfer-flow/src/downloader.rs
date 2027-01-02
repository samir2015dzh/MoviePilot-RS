//! 下载器整理联动与定时整理（工单 #59；Python `app/chain/transfer/queue.py` 的 `process` 及其辅助、
//! `workflow.py` 的 `_build_transfer_fileitem`/`_covered_by_downloader_polling`、`settlement.py` 的
//! `__mark_torrent_completed_if_done`/`_cleanup_successful_transfer`、`history.py` 的 `_can_delete_torrent`、
//! `filter.py` 的 `_should_delete_empty_source_directories`）。
//!
//! 宿主经 [`TransferFlow::set_downloader_link`] 接入下载器运行时（未接入时下载器联动与定时整理都不做）：
//!
//! - [`TransferFlow::process_downloader`]：定时任务 `transfer` 与 `GET /transfer/now` 的入口。全局锁内读取下载目录，
//!   没有“下载器监控”目录时跳过；先做待确认核对（#57），再按 `TRANSFER` 状态列出已完成未整理的任务，排除作业视图
//!   中已有的哈希与多下载器重复的任务，逐个构造文件项、按下载历史识别并套用分类快照、记录交给整理时的选中大小，
//!   交给 [`TransferFlow::do_transfer`]（后台入队；选中部分文件的任务带上尚未下载完成的文件）。
//! - 结算后的下载器联动（[`TransferFlow::downloader_settled`]，由执行收口在作业视图更新后调用）：同一种子的任务
//!   全部结束且种子已下载完成（选中大小与扫描时一致）时打“已整理”标签；移动模式下按种子判定全部成功后删种
//!   （删种失败把同种子的成功整理记录标为清理失败并发手动处理通知），没有下载哈希的成功任务按需清理源空目录。
//!
//! 与 Python 版的差异：只处理本地存储的任务路径（远程存储路径跳过，与整理工作流只支持本地存储一致）；
//! 本地文件状态经存储（文件系统隔离进程）读取，读取失败按“无法核实”保留下载任务（Python 直接 `is_file`，
//! 出错视为不存在）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use mp_download::{DOWNLOADER_TASK_LOCKS, DownloaderRuntime};
use mp_downloader::model::DownloaderTorrent;
use mp_meta::MediaType;
use mp_meta::identity::MUSIC_TYPE;
use mp_naming::DirectoryConf;
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use serde_json::{Map, Value, json};

use crate::error::FlowResult;
use crate::files::path_text;
use crate::jobs::{JobTask, JobTaskRef};
use crate::recognizer::{BoxFuture, IdQuery};
use crate::workflow::{FlowEnv, TransferFlow, TransferRequest, apply_history_classification};

/// 下载器整理轮询的任务状态（Python `TorrentStatus.TRANSFER`）。
pub const TRANSFER_STATUS: &str = "transfer";

/// 交给整理时的选中大小记录键：（下载器, 哈希）。
type ScanKey = (Option<String>, String);

/// 整理前的待确认核对（Python `_reconcile_pending_downloads_before_transfer`，生产为 #57 的
/// `DownloadSubmitter::reconcile_pending_downloads`）。
pub type PendingReconciler = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// 判断目录是否位于网络或本地 FUSE 挂载（`is_network_filesystem(directory, include_local_fuse=True)`）。
pub type NetworkFilesystem = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// 契约测试接缝：设置时定时整理不调用 [`TransferFlow::do_transfer`]，把整理请求交给探针（Python 契约替换
/// `_transfer_downloader_task`）。生产装配保持 `None`。
pub type RequestProbe = Arc<dyn Fn(&TransferRequest) + Send + Sync>;

/// 定时整理的进度回调（`progress_callback(value, text, data)`）。
pub type ProcessProgress = dyn Fn(f64, &str, Option<Map<String, Value>>) + Send + Sync;

/// 下载器清理失败的手动处理通知（`Message(mtype=MessageType.Manual, ...)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupNotice {
    /// 标题。
    pub title: String,
    /// 正文。
    pub text: String,
    /// 通知对象。
    pub username: Option<String>,
    /// 整理历史页地址。
    pub link: Option<String>,
}

/// 下载器清理失败通知的发送端口（Python `post_message`）。
pub trait CleanupMessenger: Send + Sync {
    /// 发送一条手动处理通知。
    fn post(&self, notice: CleanupNotice) -> BoxFuture<'_, ()>;
}

/// 下载器联动的依赖。
#[derive(Clone)]
pub struct DownloaderLink {
    /// 下载器运行时（#52）。
    pub runtime: DownloaderRuntime,
    /// 手动处理通知。
    pub messenger: Arc<dyn CleanupMessenger>,
    /// 整理前的待确认核对；为空时跳过（Python 未装配待确认仓储时跳过）。
    pub pending: Option<PendingReconciler>,
    /// 挂载盘判断（生产为 `mp_storage::system::is_network_filesystem_with(dir, true)`）。
    pub network_filesystem: NetworkFilesystem,
    /// 通知里的整理历史页地址（Python `runtime_config.history_url`）。
    pub history_url: Option<String>,
    /// 见 [`RequestProbe`]。
    pub request_probe: Option<RequestProbe>,
}

impl std::fmt::Debug for DownloaderLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloaderLink").finish_non_exhaustive()
    }
}

impl DownloaderLink {
    /// 生产装配：挂载判断读取 `/proc/self/mounts`，不做待确认核对、通知写日志，由调用方按需替换。
    #[must_use]
    pub fn new(runtime: DownloaderRuntime) -> Self {
        Self {
            runtime,
            messenger: Arc::new(LogCleanupMessenger),
            pending: None,
            network_filesystem: Arc::new(|dir: &Path| {
                mp_storage::system::is_network_filesystem_with(dir, true)
            }),
            history_url: None,
            request_probe: None,
        }
    }
}

/// 只写日志的手动处理通知（没有接入消息服务时）。
#[derive(Debug, Clone, Copy, Default)]
pub struct LogCleanupMessenger;

impl CleanupMessenger for LogCleanupMessenger {
    fn post(&self, notice: CleanupNotice) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            tracing::warn!("【{}】{}", notice.title, notice.text);
        })
    }
}

/// 下载器联动的进程内状态（随 [`TransferFlow`] 存在）。
#[derive(Default)]
pub(crate) struct DownloaderState {
    link: std::sync::OnceLock<DownloaderLink>,
    /// `_transfer_scan_sizes`。
    scan_sizes: Mutex<HashMap<ScanKey, Option<f64>>>,
    /// `downloader_lock`：串行化两轮轮询。
    process_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for DownloaderState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloaderState").finish_non_exhaustive()
    }
}

impl DownloaderState {
    fn sizes(&self) -> std::sync::MutexGuard<'_, HashMap<ScanKey, Option<f64>>> {
        self.scan_sizes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// `_unique_pending_torrents`：按下载器返回顺序排除已在作业视图中的哈希与本轮重复的任务。
#[must_use]
pub fn unique_pending_torrents(
    torrents: Vec<DownloaderTorrent>,
    existing_hashes: &std::collections::BTreeSet<Option<String>>,
) -> Vec<DownloaderTorrent> {
    let mut seen: HashSet<Option<String>> = HashSet::new();
    let mut pending = Vec::new();
    for torrent in torrents {
        if existing_hashes.contains(&torrent.hash) || seen.contains(&torrent.hash) {
            continue;
        }
        seen.insert(torrent.hash.clone());
        pending.push(torrent);
    }
    pending
}

/// `Path.is_relative_to` 的路径比较（按分量）。
fn is_relative_to(path: &Path, base: &str) -> bool {
    path.starts_with(Path::new(base))
}

/// `_covered_by_downloader_monitor`：路径位于存储一致的“下载器监控”下载目录之下。
#[must_use]
pub fn covered_by_downloader_monitor(
    storage: &str,
    path: &str,
    download_dirs: &[&DirectoryConf],
) -> bool {
    let file_path = Path::new(if path.is_empty() { "/" } else { path });
    download_dirs.iter().any(|dir| {
        dir.monitor_type.as_deref() == Some("downloader")
            && dir.storage.as_deref() == Some(storage)
            && dir
                .download_path
                .as_deref()
                .is_some_and(|base| !base.is_empty() && is_relative_to(file_path, base))
    })
}

/// `_content_file_locations`：下载器文件名在内容路径下可能的位置（相对内容路径，或去掉顶层目录后相对内容路径）。
#[must_use]
pub fn content_file_locations(content_path: &Path, name: &str) -> Vec<PathBuf> {
    let normalized = name.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let join = |items: &[&str]| {
        let mut path = content_path.to_path_buf();
        for item in items {
            path.push(item);
        }
        path
    };
    let mut locations = vec![join(&parts)];
    if parts.len() > 1 {
        locations.push(join(&parts[1..]));
    }
    locations
}

/// `Path.suffix.lower()`。
fn suffix_lower(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rfind('.') {
        Some(index) if index > 0 && index + 1 < name.len() => name[index..].to_lowercase(),
        _ => String::new(),
    }
}

fn progress(callback: Option<&ProcessProgress>, value: f64, text: &str, data: Option<Value>) {
    if let Some(callback) = callback {
        callback(value, text, data.and_then(|d| d.as_object().cloned()));
    }
}

#[allow(clippy::cast_precision_loss)]
fn ratio(part: usize, total: usize) -> f64 {
    part as f64 / total as f64 * 100.0
}

impl TransferFlow {
    /// 换成新的扩展名配置（`_refresh_file_extensions`），之后开始的整理按新配置判定。
    pub fn set_file_rules(&self, rules: crate::files::FileRules) {
        self.deps.rules.replace(rules);
    }

    /// 当前的扩展名配置。
    #[must_use]
    pub fn file_rules(&self) -> Arc<crate::files::FileRules> {
        self.deps.rules.current()
    }

    /// 接入下载器联动（只生效一次）。
    pub fn set_downloader_link(&self, link: DownloaderLink) {
        let _ = self.downloader.link.set(link);
    }

    /// 已接入的下载器联动。
    #[must_use]
    pub fn downloader_link(&self) -> Option<&DownloaderLink> {
        self.downloader.link.get()
    }

    /// 种子在数据库里是否还有未成功结算的整理任务。
    async fn has_torrent_tasks(&self, hash: &str, downloader: Option<&str>) -> FlowResult<bool> {
        let mut conn = self.pool().acquire().await?;
        Ok(mp_history::pending::has_torrent_tasks(&mut conn, hash, downloader).await?)
    }

    /// `_remember_transfer_scan`：记录任务交给整理时的选中大小。
    ///
    /// 重启回放还有未结算的任务时，本轮可能只发现一部分文件，不记录；等原任务全部成功后由下一轮完整扫描核实。
    async fn remember_transfer_scan(&self, torrent: &DownloaderTorrent) {
        if let Some(hash) = torrent.hash.clone().filter(|h| !h.is_empty()) {
            match self
                .has_torrent_tasks(&hash, torrent.downloader.as_deref())
                .await
            {
                Ok(false) => {}
                Ok(true) => return,
                Err(error) => {
                    tracing::error!("核实种子 {hash} 的整理任务失败，不记录本轮扫描：{error}");
                    return;
                }
            }
            self.downloader
                .sizes()
                .insert((torrent.downloader.clone(), hash), torrent.selected_size);
        }
    }

    /// 本轮有文件没能登记（目录读不出来、入队失败、被停止）：丢掉扫描记录，种子就不会打上“已整理”，由下一轮扫描补上
    /// 漏掉的文件。
    pub(crate) fn forget_transfer_scan(&self, downloader: Option<&str>, hash: Option<&str>) {
        let Some(hash) = hash.filter(|hash| !hash.is_empty()) else {
            return;
        };
        let key = (downloader.map(str::to_owned), hash.to_owned());
        if self.downloader.sizes().remove(&key).is_some() {
            tracing::warn!("种子 {hash} 本轮有文件没有登记，暂不标记已整理，下一轮继续扫描");
        }
    }

    /// 预置一条“交给整理时的选中大小”记录（契约回放与测试用；正常由定时整理写入）。
    pub fn set_transfer_scan_size(
        &self,
        downloader: Option<String>,
        hash: String,
        size: Option<f64>,
    ) {
        self.downloader.sizes().insert((downloader, hash), size);
    }

    /// 交给整理时记录的选中大小（契约回放观察用）：键为（下载器, 哈希）。
    #[must_use]
    pub fn transfer_scan_sizes(&self) -> Vec<(Option<String>, String, Option<f64>)> {
        let mut items: Vec<_> = self
            .downloader
            .sizes()
            .iter()
            .map(|((downloader, hash), size)| (downloader.clone(), hash.clone(), *size))
            .collect();
        items.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        items
    }

    /// 定时整理（`process`）：返回是否处理了已完成任务（未配置下载器监控目录时为真，没有待整理任务时为假）。
    ///
    /// # Errors
    ///
    /// 配置读取失败。
    pub async fn process_downloader(
        self: &Arc<Self>,
        callback: Option<&ProcessProgress>,
    ) -> FlowResult<bool> {
        let _guard = self.downloader.process_lock.lock().await;
        let env = self.load_env().await?;
        let download_dirs = env.directories.download_dirs();
        if !download_dirs
            .iter()
            .any(|dir| dir.monitor_type.as_deref() == Some("downloader"))
        {
            progress(callback, 100.0, "未配置下载器监控目录，跳过整理", None);
            return Ok(true);
        }
        tracing::info!("开始整理下载器中已经完成下载的文件 ...");
        progress(callback, 0.0, "正在查询已完成下载任务 ...", None);
        let link = self.downloader_link().cloned();
        if let Some(pending) = link.as_ref().and_then(|link| link.pending.clone())
            && let Err(error) = pending().await
        {
            tracing::warn!("整理前核对待确认下载任务失败，继续执行已完成任务扫描：{error}");
        }
        let listed = match &link {
            Some(link) => link
                .runtime
                .list_torrents(Some(TRANSFER_STATUS), None, None, false)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let torrents = if listed.is_empty() {
            Vec::new()
        } else {
            unique_pending_torrents(listed, &self.jobs.torrent_hashes())
        };
        if torrents.is_empty() {
            tracing::info!("没有已完成下载但未整理的任务");
            progress(callback, 100.0, "没有已完成下载但未整理的任务", None);
            return Ok(false);
        }
        let total = torrents.len();
        tracing::info!("获取到 {total} 个已完成的下载任务");
        progress(
            callback,
            0.0,
            &format!("获取到 {total} 个已完成下载任务"),
            Some(json!({"total": total, "finished": 0})),
        );
        let epoch = self.cancel_epoch();
        for (index, torrent) in torrents.iter().enumerate() {
            let index = index + 1;
            if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            // 用户停止整理队列后，本轮剩下的种子不再入队，留给下一轮扫描。
            if self.cancel_epoch() != epoch {
                tracing::info!("用户已停止整理队列，本轮剩余的下载任务不再加入");
                break;
            }
            let name = torrent
                .title
                .clone()
                .filter(|t| !t.is_empty())
                .or_else(|| torrent.name.clone().filter(|n| !n.is_empty()))
                .or_else(|| torrent.hash.clone())
                .unwrap_or_else(|| "None".to_owned());
            progress(
                callback,
                ratio(index - 1, total),
                &format!("正在整理下载任务（{index}/{total}）{name} ..."),
                Some(json!({"total": total, "finished": index - 1, "current": torrent.hash})),
            );
            let Some(fileitem) = self.build_transfer_fileitem(torrent, &download_dirs).await else {
                continue;
            };
            self.transfer_downloader_task(&env, link.as_ref(), torrent, fileitem, &name)
                .await;
            progress(
                callback,
                ratio(index, total),
                &format!("下载任务（{index}/{total}）整理处理完成"),
                Some(json!({"total": total, "finished": index})),
            );
        }
        Ok(true)
    }

    /// 按下载历史识别后把已完成任务交给整理（`process` 循环体与 `_transfer_downloader_task`）。
    async fn transfer_downloader_task(
        self: &Arc<Self>,
        env: &FlowEnv,
        link: Option<&DownloaderLink>,
        torrent: &DownloaderTorrent,
        fileitem: FileItem,
        name: &str,
    ) {
        let history = match torrent.hash.as_deref().filter(|h| !h.is_empty()) {
            Some(hash) => self.download_history_by_hash(hash).await,
            None => None,
        };
        let music = history
            .as_ref()
            .is_some_and(|history| history.media_type == MUSIC_TYPE)
            || path_text(&fileitem).is_some_and(|path| {
                let storage = fileitem.storage.as_deref().unwrap_or("local");
                env.directories.in_music_dir(storage, &path)
            });
        if music {
            tracing::info!("{name} 是官方版下载的音乐，不整理");
            return;
        }
        let (mediainfo, mtype) = match &history {
            Some(history) => {
                let mtype = match MediaType::from_zh(&history.media_type) {
                    Some(kind) => kind,
                    None => MediaType::Tv,
                };
                let media = self.recognize_history_media(history, mtype).await;
                (media, Some(mtype))
            }
            None => (None, None),
        };
        self.remember_transfer_scan(torrent).await;
        let mut request = TransferRequest::new(fileitem);
        request.mediainfo = mediainfo;
        request.mtype = mtype;
        request.downloader.clone_from(&torrent.downloader);
        request.download_hash.clone_from(&torrent.hash);
        request.incomplete_files = torrent.incomplete_files.clone().unwrap_or_default();
        if let Some(probe) = link.and_then(|link| link.request_probe.as_ref()) {
            probe(&request);
        } else if let Err(error) = self.do_transfer(request, None).await {
            tracing::error!("下载任务 {name} 整理失败：{error}");
            self.forget_transfer_scan(torrent.downloader.as_deref(), torrent.hash.as_deref());
        }
    }

    async fn download_history_by_hash(
        &self,
        hash: &str,
    ) -> Option<mp_history::download_history::DownloadHistoryRow> {
        let mut conn = match self.deps.pool.acquire().await {
            Ok(conn) => conn,
            Err(error) => {
                tracing::error!("查询下载历史失败：{hash} - {error}");
                return None;
            }
        };
        match mp_history::download_history::get_by_hash(&mut conn, hash).await {
            Ok(row) => row,
            Err(error) => {
                tracing::error!("查询下载历史失败：{hash} - {error}");
                None
            }
        }
    }

    /// 按下载历史识别（`recognize_media` + `obtain_images` + 分类快照）。
    async fn recognize_history_media(
        &self,
        history: &mp_history::download_history::DownloadHistoryRow,
        mtype: MediaType,
    ) -> Option<MediaInfo> {
        let media_source = history.media_source.clone().filter(|s| !s.is_empty())?;
        let media_id = history.media_id.clone().filter(|s| !s.is_empty())?;
        let media = self
            .deps
            .recognizer
            .recognize_media(IdQuery {
                mtype: Some(mtype),
                media_source,
                media_id,
                episode_group: history.episode_group.clone().filter(|g| !g.is_empty()),
            })
            .await?;
        let media = self.deps.recognizer.obtain_images(media).await;
        Some(apply_history_classification(&media, history))
    }

    /// `_build_transfer_fileitem`：按任务映射后的存储与目录准入，再从存储读取源文件。
    async fn build_transfer_fileitem(
        &self,
        torrent: &DownloaderTorrent,
        download_dirs: &[&DirectoryConf],
    ) -> Option<FileItem> {
        let raw = torrent.path.as_deref().filter(|p| !p.is_empty())?;
        let (storage, path) = mp_storage::fileitem::from_uri(&raw.replace('\\', "/"));
        let uri = mp_storage::fileitem::uri(Some(&storage), Some(&path));
        let file_path = Path::new(&path);
        if file_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            tracing::warn!("下载器整理源路径包含越界目录：{uri}");
            return None;
        }
        if !covered_by_downloader_monitor(&storage, &path, download_dirs) {
            if storage == "local"
                && download_dirs.iter().any(|dir| {
                    dir.monitor_type.as_deref() == Some("downloader")
                        && dir.storage.as_deref() != Some("local")
                        && dir
                            .download_path
                            .as_deref()
                            .is_some_and(|base| !base.is_empty() && is_relative_to(file_path, base))
                })
            {
                tracing::warn!(
                    "下载器 {} 返回的路径 {uri} 缺少远程存储标识，请在下载器设置中配置含存储类型前缀的路径映射（如 my-nas:/downloads → /downloads）",
                    torrent.downloader.as_deref().unwrap_or("None")
                );
            } else {
                tracing::debug!("文件 {uri} 不在下载器监控目录中，不通过下载器进行整理");
            }
            return None;
        }
        if storage != "local" {
            tracing::warn!("下载器整理源文件位于存储 {storage}，暂不支持非本地存储：{uri}");
            return None;
        }
        match self.deps.storage.get_item_strict(file_path).await {
            Ok(Some(item)) => Some(item),
            Ok(None) => {
                tracing::warn!("文件不存在：{uri}");
                None
            }
            Err(error) => {
                tracing::warn!("下载器整理源文件查询失败：{uri}，等待下次重试：{error}");
                None
            }
        }
    }

    /// 结算后的下载器联动（`__default_callback` 在作业视图更新之后的部分）：`task` 是刚结算的任务（作业视图已更新），
    /// `transfer_type` 为整理结果的整理方式，`history_id` 为本次结算的整理记录。
    pub async fn downloader_settled(
        &self,
        env: &FlowEnv,
        task: &JobTaskRef<'_>,
        transfer_type: Option<&str>,
        history_id: i32,
    ) {
        if self.downloader_link().is_none() {
            return;
        }
        self.mark_torrent_completed_if_done(env, task.download_hash, task.downloader)
            .await;
        if transfer_type == Some("move") && self.can_cleanup_transfer(task) {
            self.cleanup_successful_transfer(env, task, history_id)
                .await;
        }
    }

    /// `_can_cleanup_transfer`：有种子时按种子判定全部成功，否则按整个作业。
    fn can_cleanup_transfer(&self, task: &JobTaskRef<'_>) -> bool {
        match task.download_hash.filter(|h| !h.is_empty()) {
            Some(hash) => self.jobs.is_torrent_success(hash),
            None => self.jobs.is_success(task),
        }
    }

    /// `__mark_torrent_completed_if_done`：同一种子的任务全部成功、数据库里没有未结算的任务且种子已完成下载时
    /// 打“已整理”标签。
    pub async fn mark_torrent_completed_if_done(
        &self,
        env: &FlowEnv,
        download_hash: Option<&str>,
        downloader: Option<&str>,
    ) {
        let Some(link) = self.downloader_link() else {
            return;
        };
        let Some(hash) = download_hash.filter(|h| !h.is_empty()) else {
            return;
        };
        if !self.jobs.is_torrent_success(hash) {
            return;
        }
        DOWNLOADER_TASK_LOCKS
            .hold([hash], async {
                if !self
                    .is_torrent_download_completed(env, link, hash, downloader)
                    .await
                {
                    tracing::debug!("种子 {hash} 尚未下载完成或状态未知，暂不设置已整理标签");
                    return;
                }
                if !self.jobs.is_torrent_success(hash) {
                    tracing::debug!("种子 {hash} 存在未成功的整理任务，暂不设置已整理标签");
                    return;
                }
                // 重启后每次只回放一部分文件，剩余文件与失败记录以数据库为准。
                match self.has_torrent_tasks(hash, downloader).await {
                    Ok(false) => {}
                    Ok(true) => {
                        tracing::debug!("种子 {hash} 仍有未成功结算的整理任务，暂不设置已整理标签");
                        return;
                    }
                    Err(error) => {
                        tracing::error!(
                            "核实种子 {hash} 的整理任务失败，暂不设置已整理标签：{error}"
                        );
                        return;
                    }
                }
                link.runtime.transfer_completed(hash, downloader).await;
                self.downloader
                    .sizes()
                    .remove(&(downloader.map(str::to_owned), hash.to_owned()));
            })
            .await;
    }

    /// `__is_torrent_download_completed`：查询失败或缺失时不当作完成。
    async fn is_torrent_download_completed(
        &self,
        env: &FlowEnv,
        link: &DownloaderLink,
        hash: &str,
        downloader: Option<&str>,
    ) -> bool {
        let torrents = link
            .runtime
            .list_torrents(None, Some(&[hash.to_owned()]), downloader, true)
            .await
            .unwrap_or_default();
        let Some(first) = torrents.first() else {
            tracing::warn!(
                "下载器 {} 中未查询到种子 {hash}，无法回写已整理标签，请检查种子是否已移除或历史关联是否正确",
                downloader.unwrap_or("None")
            );
            return false;
        };
        if !torrents
            .iter()
            .all(|torrent| torrent.progress.unwrap_or(0.0) >= 100.0)
        {
            return false;
        }
        !self.selection_changed_since_scan(env, hash, downloader, first)
    }

    /// `__selection_changed_since_scan`：交给整理之后选中的文件是否变了。
    fn selection_changed_since_scan(
        &self,
        env: &FlowEnv,
        hash: &str,
        downloader: Option<&str>,
        torrent: &DownloaderTorrent,
    ) -> bool {
        let key = (downloader.map(str::to_owned), hash.to_owned());
        let scanned = self.downloader.sizes().get(&key).copied();
        let Some(scanned) = scanned else {
            if Self::covered_by_downloader_polling(env, torrent) {
                tracing::info!(
                    "种子 {hash} 没有本轮扫描记录，无法核实整理的是哪批文件，留给下一轮下载器整理重新扫描"
                );
                return true;
            }
            return false;
        };
        match (scanned, torrent.selected_size) {
            (Some(scanned), Some(current)) if (scanned - current).abs() > f64::EPSILON => {
                tracing::info!(
                    "种子 {hash} 在整理期间追加了新文件，暂不设置已整理标签，等待下一轮整理"
                );
                true
            }
            _ => false,
        }
    }

    /// `_covered_by_downloader_polling`：任务路径是否在下载器整理轮询的扫描范围内。
    fn covered_by_downloader_polling(env: &FlowEnv, torrent: &DownloaderTorrent) -> bool {
        let Some(raw) = torrent.path.as_deref().filter(|p| !p.is_empty()) else {
            return false;
        };
        let (storage, path) = mp_storage::fileitem::from_uri(&raw.replace('\\', "/"));
        covered_by_downloader_monitor(&storage, &path, &env.directories.download_dirs())
    }

    /// `_cleanup_successful_transfer`：成功移动结算后清理下载器任务与源空目录，清理失败只更新反馈状态。
    async fn cleanup_successful_transfer(
        &self,
        env: &FlowEnv,
        task: &JobTaskRef<'_>,
        history_id: i32,
    ) {
        let Some(link) = self.downloader_link() else {
            return;
        };
        let tasks = self
            .jobs
            .success_tasks(task.media, task.meta.and_then(|meta| meta.begin_season));
        let mut mounted_cache: HashMap<PathBuf, bool> = HashMap::new();
        let mut processed: HashSet<String> = HashSet::new();
        for item in &tasks {
            if let Some(hash) = item.download_hash.as_deref().filter(|h| !h.is_empty()) {
                if !processed.contains(hash) && self.jobs.is_torrent_success(hash) {
                    processed.insert(hash.to_owned());
                    self.cleanup_torrent(env, link, item, hash, history_id)
                        .await;
                }
            } else if Self::should_delete_empty_source_directories(
                env,
                link,
                item,
                &mut mounted_cache,
            ) {
                let rules = self.deps.rules.current();
                let deleter = mp_history::MediaFileDeleter::new(
                    &self.deps.storage,
                    &env.storages,
                    &env.directories,
                    &rules.media_exts,
                )
                // 源目录里没整理走的字幕和音轨也留着。
                .keeping(&rules.unfinished_exts)
                .keeping(&rules.subtitle_exts)
                .keeping(&rules.audio_exts);
                if let Err(error) = deleter.delete_media_file_with(&item.fileitem, false).await {
                    tracing::error!(
                        "清理源空目录失败：{} - {}",
                        path_text(&item.fileitem).unwrap_or_default(),
                        error.0
                    );
                }
            }
        }
    }

    /// 一个种子的移动模式删种（持任务锁检查与删除）。
    async fn cleanup_torrent(
        &self,
        env: &FlowEnv,
        link: &DownloaderLink,
        item: &JobTask,
        hash: &str,
        history_id: i32,
    ) {
        let downloader = item.downloader.as_deref();
        let (removable, removed) = DOWNLOADER_TASK_LOCKS
            .hold([hash], async {
                let removable = self.can_delete_torrent(env, link, hash, downloader).await;
                let removed = removable
                    && link
                        .runtime
                        .remove_torrents(&[hash.to_owned()], true, downloader)
                        .await
                        .unwrap_or(false);
                (removable, removed)
            })
            .await;
        if !removable {
            return;
        }
        if removed {
            tracing::info!("移动模式删除种子成功：{hash}");
            return;
        }
        let cleanup_error = format!(
            "下载器 {} 未能清理任务 {hash}",
            downloader.filter(|d| !d.is_empty()).unwrap_or("默认")
        );
        tracing::error!("媒体已入库，但下载器任务清理失败：{hash}");
        self.record_downloader_cleanup_failure(hash, history_id, &cleanup_error)
            .await;
        link.messenger
            .post(CleanupNotice {
                title: "媒体已入库，但下载器清理失败".to_owned(),
                text: format!(
                    "任务：{hash}\n{cleanup_error}\n请检查下载器连接和任务状态后手动清理。"
                ),
                username: item.username.clone(),
                link: link.history_url.clone(),
            })
            .await;
    }

    /// `_record_downloader_cleanup_failure`：同一下载任务的成功整理记录（及本次结算记录）标为清理失败。
    async fn record_downloader_cleanup_failure(&self, hash: &str, history_id: i32, error: &str) {
        let mut ids: Vec<i32> = Vec::new();
        match self.deps.pool.acquire().await {
            Ok(mut conn) => match mp_history::transfer_history::list_by_hash(&mut conn, hash).await
            {
                Ok(rows) => {
                    for row in rows {
                        if row.status == Some(true) && row.id != 0 && !ids.contains(&row.id) {
                            ids.push(row.id);
                        }
                    }
                }
                Err(err) => tracing::error!("查询下载器清理关联历史异常：任务 {hash} - {err}"),
            },
            Err(err) => tracing::error!("查询下载器清理关联历史异常：任务 {hash} - {err}"),
        }
        if history_id != 0 && !ids.contains(&history_id) {
            ids.push(history_id);
        }
        ids.sort_unstable();
        let update = mp_history::feedback::cleanup_update_fields("failed", Some(error));
        for id in ids {
            let result = async {
                let mut conn = self.deps.pool.acquire().await?;
                mp_history::transfer_history::update_cleanup_status(&mut conn, id, &update).await
            }
            .await;
            if let Err(err) = result {
                tracing::error!("记录下载器清理失败状态异常：历史 #{id} - {err}");
            }
        }
    }

    /// `_can_delete_torrent`：种子下载完成且内容路径下没有未被屏蔽的媒体文件时可以删除。
    async fn can_delete_torrent(
        &self,
        env: &FlowEnv,
        link: &DownloaderLink,
        hash: &str,
        downloader: Option<&str>,
    ) -> bool {
        let torrents = link
            .runtime
            .list_torrents(None, Some(&[hash.to_owned()]), downloader, false)
            .await
            .unwrap_or_default();
        let Some(first) = torrents.first() else {
            return false;
        };
        if first.progress.unwrap_or(0.0) < 100.0 {
            return false;
        }
        let files = link
            .runtime
            .qbittorrent()
            .torrent_files(hash, downloader)
            .await
            .unwrap_or_default();
        if files.is_empty() {
            return false;
        }
        let names: Vec<String> = files.into_iter().map(|file| file.name).collect();
        match self
            .untransferred_media_remains(env, first.path.as_deref().unwrap_or_default(), &names)
            .await
        {
            Ok(remains) => !remains,
            Err(error) => {
                tracing::error!("检查种子 {hash} 是否需要删除失败：{error}");
                false
            }
        }
    }

    /// `_untransferred_media_remains`：内容路径下是否还有未被屏蔽的可整理文件。
    async fn untransferred_media_remains(
        &self,
        env: &FlowEnv,
        content_path: &str,
        names: &[String],
    ) -> Result<bool, String> {
        let (storage, path) = mp_storage::fileitem::from_uri(&content_path.replace('\\', "/"));
        if storage != "local" {
            return Err(format!("暂不支持非本地存储 {storage} 的任务内容路径"));
        }
        let base = PathBuf::from(path);
        let rules = self.deps.rules.current();
        let allowed = |file: &Path| {
            let suffix = suffix_lower(file);
            !suffix.is_empty()
                && (rules.media_exts.contains(&suffix)
                    || rules.audio_exts.contains(&suffix)
                    || rules.subtitle_exts.contains(&suffix)
                    || [".jpg", ".jpeg", ".png", ".webp"].contains(&suffix.as_str()))
        };
        let mut locations = Vec::new();
        if self.file_type(&base).await? == Some(true) {
            locations.push(base.clone());
        }
        for name in names {
            locations.extend(content_file_locations(&base, name));
        }
        for location in locations {
            if !allowed(&location)
                || crate::files::is_blocked_by_exclude_words(
                    &location.to_string_lossy().replace('\\', "/"),
                    &env.exclude_words,
                )
            {
                continue;
            }
            if self.file_type(&location).await?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 本地路径类型：文件为 `Some(true)`，目录为 `Some(false)`，不存在为 `None`。
    async fn file_type(&self, path: &Path) -> Result<Option<bool>, String> {
        self.deps
            .storage
            .get_item_strict(path)
            .await
            .map(|item| item.map(|item| item.kind.as_deref() != Some("dir")))
            .map_err(|error| error.to_string())
    }

    /// `_should_delete_empty_source_directories`：关闭挂载盘清理且源目录位于挂载盘时不清理。
    fn should_delete_empty_source_directories(
        env: &FlowEnv,
        link: &DownloaderLink,
        item: &JobTask,
        cache: &mut HashMap<PathBuf, bool>,
    ) -> bool {
        if env.delete_mounted_empty_dirs {
            return true;
        }
        if item
            .fileitem
            .storage
            .as_deref()
            .is_some_and(|storage| storage != "local")
        {
            return true;
        }
        let Some(file_path) = path_text(&item.fileitem).filter(|p| !p.is_empty()) else {
            return true;
        };
        let source = match item.download_path.as_deref().filter(|p| !p.is_empty()) {
            Some(download_path) => PathBuf::from(download_path),
            None => Path::new(&file_path)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        };
        let mounted = *cache
            .entry(source.clone())
            .or_insert_with(|| (link.network_filesystem)(&source));
        !mounted
    }
}
