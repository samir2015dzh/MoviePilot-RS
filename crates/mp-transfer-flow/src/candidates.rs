//! 候选文件收集（Python `app/chain/transfer/workflow.py` 的 `__get_trans_fileitems`、
//! `_collect_transfer_candidates`、`_drop_reported_incomplete`）与下载历史回查（`records.py` 的
//! `_resolve_download_history`、`workflow.py` 的 `_get_shared_download_roots`）。

use std::collections::BTreeSet;
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use mp_history::download_history::{self, DownloadFileRow, DownloadHistoryRow};
use mp_meta::MediaType;
use mp_naming::DirectoryHelper;
use mp_naming::category::category_path_below_media_type;
use mp_storage::{FileItem, LocalStorage, pathutil};
use regex::Regex;
use sqlx::PgConnection;

use crate::error::{FlowError, FlowResult};
use crate::files::{
    FileRules, contains_bluray_subdirectories, is_allow_filesize, is_blocked_by_exclude_words,
    is_recycle_or_hidden, name_text, parents, path_text, posix,
};
use crate::format::{EpisodeFormat, FormatParser};

/// 候选文件与是否蓝光原盘目录。
pub type Candidate = (FileItem, bool);

/// 继续处理回调（返回假时取消）。
pub type ContinueCallback<'a> = Option<&'a (dyn Fn() -> bool + Send + Sync)>;

/// 可跨线程持有的继续判定回调（[`crate::workflow::TransferFlow::do_transfer`] 的参数）。
pub type ContinueFn = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// 候选扫描环境。
#[derive(Clone, Copy)]
pub struct Scan<'a> {
    /// 源存储（只接入本地存储）。
    pub storage: &'a LocalStorage,
    /// 扩展名规则。
    pub rules: &'a FileRules,
    /// 系统停止标志（`runtime_stop_state.is_system_stopped`）。
    pub stopped: &'a AtomicBool,
    /// 继续处理回调。
    pub continue_callback: ContinueCallback<'a>,
    /// 有目录读不出来时置真：找到的候选不完整。
    pub unreadable: &'a AtomicBool,
}

impl std::fmt::Debug for Scan<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scan").finish_non_exhaustive()
    }
}

fn bluray_sub_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)BDMV[/\\]STREAM").expect("蓝光子目录正则"))
}

/// `StorageChain.get_item`/`get_file_item`：只支持本地存储，其它存储视为不存在。
pub async fn get_item(storage: &LocalStorage, item: &FileItem) -> Option<FileItem> {
    let kind = item.storage.as_deref().unwrap_or("local");
    if kind != "local" {
        tracing::warn!("不支持的存储类型：{kind}");
        return None;
    }
    let path = item.path.as_ref()?;
    match storage.get_item(std::path::Path::new(path)).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!("查询文件失败：{} - {error}", path.to_string_lossy());
            None
        }
    }
}

async fn get_path_item(storage: &LocalStorage, kind: &str, path: &str) -> Option<FileItem> {
    get_item(
        storage,
        &FileItem {
            storage: Some(kind.to_owned()),
            path: Some(path.into()),
            ..FileItem::default()
        },
    )
    .await
}

/// `StorageChain.list_files(fileitem, recursion=False)`：失败时为空。
///
/// 有意差异：Python 本地存储按 `os.scandir` 的文件系统枚举顺序返回（目录在前），同一目录在不同
/// 文件系统上顺序不同，进而影响回执/入队顺序与附加文件归属的主文件；这里固定为目录在前、
/// 同类按路径字节序排序。契约导出脚本把 Python 侧固定为同一顺序。
pub async fn list_files(storage: &LocalStorage, item: &FileItem) -> Vec<FileItem> {
    try_list_files(storage, item).await.unwrap_or_default()
}

/// 同 [`list_files`]，读取失败时为 `None`。
async fn try_list_files(storage: &LocalStorage, item: &FileItem) -> Option<Vec<FileItem>> {
    if item.storage.as_deref().unwrap_or("local") != "local" {
        return Some(Vec::new());
    }
    match storage.list(item).await {
        Ok(mut items) => {
            sort_listing(&mut items);
            Some(items)
        }
        Err(error) => {
            tracing::warn!(
                "列举目录失败：{} - {error}",
                item.path_os().to_string_lossy()
            );
            None
        }
    }
}

/// 目录在前、同类按路径字节序（与 UTF-8 码点序一致）排序。
fn sort_listing(items: &mut [FileItem]) {
    items.sort_by(|a, b| {
        (!a.is_dir())
            .cmp(&!b.is_dir())
            .then_with(|| a.path_os().as_bytes().cmp(b.path_os().as_bytes()))
    });
}

impl Scan<'_> {
    fn check(&self) -> FlowResult<()> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(FlowError::Interrupted);
        }
        if let Some(callback) = self.continue_callback
            && !callback()
        {
            return Err(FlowError::Interrupted);
        }
        Ok(())
    }

    /// `__get_trans_fileitems`：遍历源目录，蓝光原盘目录整体作为一项，其余递归到文件。
    ///
    /// # Errors
    ///
    /// 系统停止或调用方取消时返回 [`FlowError::Interrupted`]。
    #[must_use]
    pub fn trans_fileitems<'s>(
        &'s self,
        fileitem: FileItem,
        verify_file_exists: bool,
    ) -> Pin<Box<dyn Future<Output = FlowResult<Vec<Candidate>>> + Send + 's>> {
        Box::pin(async move {
            if self.stopped.load(Ordering::SeqCst) {
                return Err(FlowError::Interrupted);
            }
            let fileitem = if verify_file_exists {
                let Some(latest) = get_item(self.storage, &fileitem).await else {
                    tracing::warn!(
                        "目录或文件不存在：{}",
                        path_text(&fileitem).unwrap_or_else(|| "None".into())
                    );
                    return Ok(Vec::new());
                };
                latest
            } else {
                fileitem
            };
            let (Some(path), Some(kind)) = (
                path_text(&fileitem).filter(|p| !p.is_empty()),
                fileitem.storage.clone().filter(|s| !s.is_empty()),
            ) else {
                tracing::warn!("整理源文件缺少路径或存储类型");
                return Ok(Vec::new());
            };
            if bluray_sub_re().is_match(&path) {
                let mut bluray_dir = None;
                for parent in parents(&path) {
                    if pathutil::name(&parent) == "BDMV" {
                        bluray_dir =
                            get_path_item(self.storage, &kind, &crate::files::parent_of(&parent))
                                .await;
                        break;
                    }
                }
                if let Some(dir) = bluray_dir {
                    self.check()?;
                    return Ok(vec![(dir, true)]);
                }
            }
            if fileitem.kind.as_deref() == Some("file") {
                self.check()?;
                return Ok(vec![(fileitem, false)]);
            }
            let sub_items = try_list_files(self.storage, &fileitem).await;
            let sub_items = sub_items.unwrap_or_else(|| {
                self.unreadable.store(true, Ordering::Relaxed);
                Vec::new()
            });
            if contains_bluray_subdirectories(&sub_items) {
                self.check()?;
                return Ok(vec![(fileitem, true)]);
            }
            let mut out = Vec::new();
            for sub_item in sub_items {
                if sub_item.kind.as_deref() == Some("dir") {
                    out.extend(self.trans_fileitems(sub_item, false).await?);
                } else {
                    self.check()?;
                    out.push((sub_item, false));
                }
            }
            Ok(out)
        })
    }
}

/// `_storage_posix_path`：以 `/` 开头、`/` 分隔的路径。
fn storage_posix(path: &str) -> String {
    posix(&format!(
        "/{}",
        path.replace('\\', "/").trim_start_matches('/')
    ))
}

/// `_drop_reported_incomplete`：去掉下载器报告尚未下载完成的文件及包含它们的目录候选。
#[must_use]
pub fn drop_reported_incomplete(
    candidates: Vec<Candidate>,
    incomplete_files: &[String],
    root: &FileItem,
) -> Vec<Candidate> {
    if incomplete_files.is_empty() {
        return candidates;
    }
    let root_path = storage_posix(&path_text(root).unwrap_or_default());
    let targets: Vec<String> = incomplete_files
        .iter()
        .map(|name| {
            posix(&format!(
                "{root_path}/{}",
                name.replace('\\', "/").trim_start_matches('/')
            ))
        })
        .collect();
    let covers = |path: &str| {
        let candidate = storage_posix(path);
        targets
            .iter()
            .any(|target| *target == candidate || parents(target).contains(&candidate))
    };
    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    for (item, bluray) in candidates {
        if covers(&path_text(&item).unwrap_or_default()) {
            skipped.push(crate::files::display_name(&item));
        } else {
            kept.push((item, bluray));
        }
    }
    if !skipped.is_empty() {
        tracing::info!(
            "跳过下载器报告尚未下载完成的文件（或包含这类文件的蓝光原盘目录）：{}",
            skipped.join("、")
        );
    }
    kept
}

/// 候选收集的请求参数。
#[derive(Debug, Clone, Copy)]
pub struct CollectRequest<'a> {
    /// 请求根文件项。
    pub fileitem: &'a FileItem,
    /// 最小文件大小（MB）。
    pub min_filesize: i64,
    /// 集数定位模板。
    pub epformat: Option<&'a EpisodeFormat>,
    /// 显式选中的文件。
    pub selected_fileitems: Option<&'a [FileItem]>,
    /// 下载器报告未完成的文件（相对根路径）。
    pub incomplete_files: &'a [String],
    /// 整理屏蔽词。
    pub exclude_words: &'a [String],
}

impl Scan<'_> {
    /// `_collect_transfer_candidates`：收集并按模板、后缀、大小、回收站与屏蔽词过滤候选；第二项为模板是否命中。
    ///
    /// # Errors
    ///
    /// 取消时返回 [`FlowError::Interrupted`]；模板无效时返回 [`FlowError::Format`]。
    pub async fn collect(&self, request: CollectRequest<'_>) -> FlowResult<(Vec<Candidate>, bool)> {
        let format_handler = request
            .epformat
            .map(FormatParser::from_episode_format)
            .transpose()?;
        let has_template = request.epformat.is_some_and(EpisodeFormat::has_template);
        let candidates = match request.selected_fileitems {
            None => self.trans_fileitems(request.fileitem.clone(), true).await?,
            Some(selected) => {
                let mut out = Vec::new();
                for item in selected {
                    if let Some(latest) = get_item(self.storage, item).await {
                        out.push((latest, false));
                    }
                }
                out
            }
        };
        let candidates =
            drop_reported_incomplete(candidates, request.incomplete_files, request.fileitem);
        let mut matched_template = false;
        let mut kept = Vec::new();
        for (item, bluray) in candidates {
            self.check()?;
            if has_template && let Some(handler) = &format_handler {
                if !handler.matches(&name_text(&item))? {
                    continue;
                }
                matched_template = true;
            }
            if !bluray
                && !self.rules.is_subtitle(&item)
                && !self.rules.is_audio(&item)
                && !FileRules::is_media_cover(&item)
            {
                if !self.rules.is_media(&item, self.storage).await {
                    continue;
                }
                if !is_allow_filesize(&item, request.min_filesize) {
                    continue;
                }
            }
            let path = path_text(&item).unwrap_or_default();
            if is_recycle_or_hidden(&path) {
                tracing::debug!("{path} 是回收站或隐藏的文件");
                continue;
            }
            if is_blocked_by_exclude_words(&path, request.exclude_words) {
                continue;
            }
            kept.push((item, bluray));
        }
        Ok((kept, matched_template))
    }
}

/// `_get_shared_download_roots`：文件所在的共享下载根目录边界（下载根、类型子目录与分类子目录）。
#[must_use]
pub fn shared_download_roots(file_path: &str, directories: &DirectoryHelper) -> BTreeSet<String> {
    let mut roots = BTreeSet::new();
    for dir in directories.download_dirs() {
        let Some(download_path) = dir.download_path.as_deref().filter(|p| !p.is_empty()) else {
            continue;
        };
        if !pathutil::is_relative_to(file_path, download_path) {
            continue;
        }
        let download_root = posix(download_path);
        roots.insert(download_root.clone());
        let relative: Vec<String> = posix(file_path)
            .strip_prefix(download_root.trim_end_matches('/'))
            .unwrap_or_default()
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut current = download_root;
        let mut index = 0;
        let mut media_type = dir.media_type.clone().filter(|t| !t.is_empty());
        let mut type_folder_applied = false;
        if media_type.is_none()
            && dir.download_type_folder
            && relative
                .get(index)
                .is_some_and(|part| MediaType::from_zh(part).is_some())
        {
            current = posix(&format!("{current}/{}", relative[index]));
            roots.insert(current.clone());
            media_type = Some(relative[index].clone());
            index += 1;
            type_folder_applied = true;
        }
        if !dir.has_fixed_category() && dir.download_category_folder && relative.len() > index {
            let mut category_paths: Vec<Vec<String>> = directories
                .resolver()
                .category_paths(media_type.as_deref())
                .into_iter()
                .filter_map(|path| {
                    category_path_below_media_type(
                        &path,
                        media_type.as_deref(),
                        type_folder_applied,
                    )
                    .ok()
                    .filter(|p| !p.is_empty())
                })
                .collect();
            // Python `sorted(key=len, reverse=True)` 是稳定排序：同长度保持原顺序。
            category_paths.sort_by_key(|p| std::cmp::Reverse(p.len()));
            let mut matched = false;
            for category in &category_paths {
                let end = (index + category.len()).min(relative.len());
                if relative[index..end] != category[..] {
                    continue;
                }
                matched = true;
                let mut root = current.clone();
                for part in category {
                    root = posix(&format!("{root}/{part}"));
                    roots.insert(root.clone());
                }
                break;
            }
            if !matched {
                roots.insert(posix(&format!("{current}/{}", relative[index])));
            }
        }
    }
    roots
}

/// `_match_download_file`。
fn match_download_file(file: &DownloadFileRow, file_path: &str, save_path: &str) -> bool {
    if file.fullpath.as_deref() == Some(file_path) {
        return true;
    }
    let Some(filepath) = file.filepath.as_deref().filter(|p| !p.is_empty()) else {
        return false;
    };
    pathutil::join(save_path, filepath).to_string_lossy() == file_path
}

/// `_resolve_history_from_download_files`：文件记录对应唯一种子时返回其下载历史。
async fn history_from_files(
    conn: &mut PgConnection,
    files: &[DownloadFileRow],
    matching: Option<(&str, &str)>,
) -> FlowResult<Option<DownloadHistoryRow>> {
    let hashes: BTreeSet<&str> = files
        .iter()
        .filter(|file| {
            matching.is_none_or(|(file_path, save_path)| {
                match_download_file(file, file_path, save_path)
            })
        })
        .filter_map(|file| file.download_hash.as_deref().filter(|h| !h.is_empty()))
        .collect();
    if hashes.len() == 1 {
        let hash = hashes.into_iter().next().unwrap_or_default();
        return Ok(download_history::get_by_hash(conn, hash).await?);
    }
    Ok(None)
}

/// `_resolve_download_history`：按显式 hash、文件路径或种子根目录回查下载历史。
///
/// # Errors
///
/// 数据库错误。
pub async fn resolve_download_history(
    conn: &mut PgConnection,
    directories: &DirectoryHelper,
    file_path: &str,
    bluray_dir: bool,
    download_hash: Option<&str>,
) -> FlowResult<Option<DownloadHistoryRow>> {
    if let Some(hash) = download_hash.filter(|h| !h.is_empty()) {
        return Ok(download_history::get_by_hash(conn, hash).await?);
    }
    let file_path = posix(file_path);
    if bluray_dir {
        return Ok(download_history::get_by_path(conn, &file_path).await?);
    }
    if let Some(file) = download_history::get_file_by_fullpath(conn, &file_path).await?
        && let Some(hash) = file.download_hash.as_deref().filter(|h| !h.is_empty())
    {
        return Ok(download_history::get_by_hash(conn, hash).await?);
    }
    let shared = shared_download_roots(&file_path, directories);
    for parent in parents(&file_path) {
        let files = download_history::get_files_by_savepath(conn, &parent).await?;
        if shared.contains(&parent) {
            if let Some(history) =
                history_from_files(conn, &files, Some((&file_path, &parent))).await?
            {
                return Ok(Some(history));
            }
            break;
        }
        if let Some(history) = download_history::get_by_path(conn, &parent).await? {
            return Ok(Some(history));
        }
        if let Some(history) = history_from_files(conn, &files, None).await? {
            return Ok(Some(history));
        }
    }
    Ok(None)
}
