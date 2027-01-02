//! 删除媒体文件及不含媒体文件的上级目录（Python `StorageChain.delete_media_file` 与
//! `DirectoryHelper.get_media_cleanup_root`）。
//!
//! Rust 版只有本地存储模块：其它存储的查询、删除与 Python 在没有对应存储模块时的结果相同
//! （查询为空、删除不执行）。

use std::path::{Path, PathBuf};

use mp_naming::category::category_path_below_media_type;
use mp_naming::directory::{DirectoryConf, DirectoryHelper};
use mp_storage::instances::{StorageRecord, StorageSnapshot, resolve_storage};
use mp_storage::{FileItem, LocalStorage};

/// 存储操作失败（Python 中向上抛出的异常）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageFailure(pub String);

/// 媒体类型目录名（`MediaType` 的值）。
const MEDIA_TYPE_FOLDERS: [&str; 4] = ["电影", "电视剧", "系列", "未知"];

/// 没有另行配置时视为还没下完的文件后缀（`DOWNLOAD_TMPEXT` 的默认值）。
const UNFINISHED_EXTS: [&str; 2] = [".!qb", ".part"];

/// 整理过程中的中间文件：正在拷贝的、等待替换的与被替换前的备份。
fn is_work_file(item: &FileItem) -> bool {
    let name = item.name.as_ref().map(|name| name.to_string_lossy());
    name.is_some_and(|name| {
        name.ends_with(mp_storage::local::PARTIAL_SUFFIX)
            || [".mp-stage-", ".mp-backup-", "mp-stage-", "mp-backup-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
    })
}

/// 一次删除使用的存储与目录配置。
pub struct MediaFileDeleter<'a> {
    storage: &'a LocalStorage,
    records: &'a [StorageRecord],
    directories: &'a DirectoryHelper,
    media_exts: &'a [String],
    kept_exts: Vec<String>,
}

impl std::fmt::Debug for MediaFileDeleter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaFileDeleter").finish_non_exhaustive()
    }
}

fn path_of(item: &FileItem) -> PathBuf {
    item.path.as_ref().map(PathBuf::from).unwrap_or_default()
}

fn parts(path: &Path) -> usize {
    path.components().count()
}

impl<'a> MediaFileDeleter<'a> {
    /// 由本地存储、存储实例配置、目录配置与媒体文件后缀（`RMT_MEDIAEXT`）构造。
    #[must_use]
    pub fn new(
        storage: &'a LocalStorage,
        records: &'a [StorageRecord],
        directories: &'a DirectoryHelper,
        media_exts: &'a [String],
    ) -> Self {
        Self {
            storage,
            records,
            directories,
            media_exts,
            kept_exts: UNFINISHED_EXTS.map(str::to_owned).to_vec(),
        }
    }

    /// 另外保护这些后缀（含点，大小写不限）的文件：目录里还有它们时，不当成没有媒体的空目录清理。
    #[must_use]
    pub fn keeping(mut self, exts: &[String]) -> Self {
        self.kept_exts
            .extend(exts.iter().map(|ext| ext.to_lowercase()));
        self
    }

    fn supports(&self, storage: Option<&str>) -> bool {
        storage
            .filter(|s| !s.is_empty())
            .is_some_and(|s| resolve_storage(self.records, s).is_local())
    }

    /// `StorageChain.get_file_item`：确认不存在为 `None`，存储错误向上抛出。
    async fn get_file_item(
        &self,
        storage: &str,
        path: &Path,
    ) -> Result<Option<FileItem>, StorageFailure> {
        if !self.supports(Some(storage)) {
            return Ok(None);
        }
        self.storage
            .get_item(path)
            .await
            .map_err(|e| StorageFailure(e.to_string()))
    }

    /// `StorageChain.exists`：存储或路径为空时为假。
    pub async fn exists(&self, item: &FileItem) -> Result<bool, StorageFailure> {
        let Some(storage) = item.storage.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if item.path.as_ref().is_none_or(|p| p.is_empty()) {
            return Ok(false);
        }
        Ok(self.get_file_item(storage, &path_of(item)).await?.is_some())
    }

    async fn get_parent_item(&self, item: &FileItem) -> Option<FileItem> {
        if !self.supports(item.storage.as_deref()) {
            return None;
        }
        let parent = path_of(item).parent().map(Path::to_path_buf)?;
        self.storage.get_item(&parent).await.ok().flatten()
    }

    async fn delete_file(&self, item: &FileItem) -> bool {
        self.supports(item.storage.as_deref()) && self.storage.delete(item).await
    }

    /// 目录的直接子项。读取失败必须报错：当成空目录会让上级清理把仍有媒体的目录整个删掉。
    async fn list(&self, item: &FileItem) -> Result<Vec<FileItem>, StorageFailure> {
        if !self.supports(item.storage.as_deref()) {
            return Ok(Vec::new());
        }
        self.storage
            .list(item)
            .await
            .map_err(|e| StorageFailure(e.to_string()))
    }

    /// `any_files(dir, extensions)`：不支持的存储为 `None`。
    ///
    /// 目录读不出来时也为 `None`（Python 由模块调度器吞掉异常后得到 `None`），调用方只在确认没有媒体时才删除目录。
    async fn any_files(&self, item: &FileItem) -> Option<bool> {
        if !self.supports(item.storage.as_deref()) {
            return None;
        }
        match Box::pin(self.any_file(item)).await {
            Ok(found) => Some(found),
            Err(error) => {
                tracing::warn!(
                    "{} 读取失败，无法确认是否还有媒体文件，不清理该目录：{}",
                    path_of(item).display(),
                    error.0
                );
                None
            }
        }
    }

    /// 有意差异：Python 只认媒体后缀，还没下完的文件与整理中间文件不算，移动一集后会把整个目录连同它们删掉。
    async fn any_file(&self, item: &FileItem) -> Result<bool, StorageFailure> {
        let children = self.list(item).await?;
        if children.is_empty() {
            return Ok(false);
        }
        if self.media_exts.is_empty() {
            return Ok(true);
        }
        for child in children {
            if child.kind.as_deref() == Some("file") {
                let ext = child.extension.as_ref().map(|e| e.to_string_lossy());
                let ext = ext.filter(|e| !e.is_empty());
                let ext = ext.map(|e| format!(".{}", e.to_lowercase()));
                if is_work_file(&child)
                    || ext.is_some_and(|ext| {
                        self.media_exts.contains(&ext) || self.kept_exts.contains(&ext)
                    })
                {
                    return Ok(true);
                }
            } else if child.kind.as_deref() == Some("dir")
                && Box::pin(self.any_file(&child)).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn is_bluray_folder(&self, item: &FileItem) -> Result<bool, StorageFailure> {
        let Some(storage) = item.storage.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if item.kind.as_deref() != Some("dir") || item.path.as_ref().is_none_or(|p| p.is_empty()) {
            return Ok(false);
        }
        let root = path_of(item);
        for name in ["BDMV", "CERTIFICATE"] {
            if self
                .get_file_item(storage, &root.join(name))
                .await?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `delete_media_file(fileitem, delete_self=True)`：删除媒体文件（或蓝光原盘目录），再向上清理
    /// 不含媒体文件的目录，止于同一存储中配置根目录、类型或分类目录边界。
    pub async fn delete_media_file(&self, item: &FileItem) -> Result<bool, StorageFailure> {
        self.delete_media_file_with(item, true).await
    }

    /// `delete_media_file(fileitem, delete_self)`：`delete_self` 为假时不删除文件本身（目录与蓝光原盘目录照常
    /// 处理），只向上清理不含媒体文件的目录（移动整理后清理源空目录）。
    pub async fn delete_media_file_with(
        &self,
        item: &FileItem,
        delete_self: bool,
    ) -> Result<bool, StorageFailure> {
        let item_path = path_of(item);
        if parts(&item_path) <= 2 {
            tracing::warn!(
                "【{}】{} 根目录或一级目录不允许删除",
                item.storage.as_deref().unwrap_or_default(),
                item_path.display()
            );
            return Ok(false);
        }
        if item.kind.as_deref() == Some("dir") {
            if self.is_bluray_folder(item).await? && !self.delete_file(item).await {
                return Ok(false);
            }
        } else if delete_self && !self.delete_file(item).await {
            tracing::warn!("{} 删除失败", item_path.display());
            return Ok(false);
        }
        let mut dir_item = if item.kind.as_deref() == Some("dir") {
            Some(item.clone())
        } else {
            self.get_parent_item(item).await
        };
        if dir_item.is_none() {
            return Ok(true);
        }
        let associated = self.media_cleanup_root(item)?;
        while let Some(dir) = dir_item.take() {
            let dir_path = path_of(&dir);
            if dir.path.as_ref().is_none_or(|p| p.is_empty()) || parts(&dir_path) <= 2 {
                break;
            }
            if let Some(root) = &associated {
                if root.starts_with(&dir_path) {
                    break;
                }
            } else if !self.list(&dir).await.is_ok_and(|items| items.is_empty()) {
                // 不在任何已配置目录里：只删确认为空的目录，读不出来也停下。
                break;
            }
            if self.any_files(&dir).await != Some(false) {
                break;
            }
            if !self.delete_file(&dir).await {
                return Ok(false);
            }
            dir_item = self.get_parent_item(&dir).await;
        }
        Ok(true)
    }

    /// `get_media_cleanup_root`：同一存储中最深的配置或分类边界。
    pub fn media_cleanup_root(&self, item: &FileItem) -> Result<Option<PathBuf>, StorageFailure> {
        let file_path = path_of(item);
        let references = StorageSnapshot::new(self.records).references();
        let resolve = |storage: Option<&str>| {
            let key = storage.filter(|s| !s.is_empty()).unwrap_or("local");
            references
                .get(key)
                .cloned()
                .unwrap_or_else(|| key.to_owned())
        };
        let storage_id = resolve(item.storage.as_deref());
        let mut best: Option<PathBuf> = None;
        for directory in self.directories.dirs() {
            for (library, storage, path) in [
                (
                    false,
                    directory.storage.as_deref(),
                    directory.download_path.as_deref(),
                ),
                (
                    true,
                    directory.library_storage.as_deref(),
                    directory.library_path.as_deref(),
                ),
            ] {
                let Some(path) = path.filter(|p| !p.is_empty()) else {
                    continue;
                };
                if resolve(storage) != storage_id {
                    continue;
                }
                let root = PathBuf::from(path);
                if file_path.starts_with(&root) {
                    let candidate = self.cleanup_root_for(&file_path, root, directory, library)?;
                    if best
                        .as_ref()
                        .is_none_or(|current| parts(&candidate) > parts(current))
                    {
                        best = Some(candidate);
                    }
                }
            }
        }
        Ok(best)
    }

    fn cleanup_root_for(
        &self,
        file_path: &Path,
        mut root: PathBuf,
        directory: &DirectoryConf,
        library: bool,
    ) -> Result<PathBuf, StorageFailure> {
        let mut media_type = directory.media_type.clone().filter(|t| !t.is_empty());
        let type_folder = if library {
            directory.library_type_folder
        } else {
            media_type.is_none() && directory.download_type_folder
        };
        let relative_first = |root: &Path| -> Option<String> {
            file_path
                .strip_prefix(root)
                .ok()
                .and_then(|rest| rest.components().next())
                .map(|c| c.as_os_str().to_string_lossy().to_string())
        };
        if type_folder
            && let Some(first) = relative_first(&root)
            && MEDIA_TYPE_FOLDERS.contains(&first.as_str())
        {
            root = root.join(&first);
            media_type = Some(first);
        }
        let category_folder = if library {
            directory.library_category_folder
        } else {
            directory.download_category_folder
        };
        let fixed = directory.has_fixed_category();
        if !category_folder || (fixed && !library) {
            return Ok(root);
        }
        let category_paths = if fixed {
            vec![
                self.directories
                    .resolve_directory_category(directory, None)
                    .path,
            ]
        } else {
            self.directories
                .resolver()
                .category_paths(media_type.as_deref())
        };
        let mut best = root.clone();
        let mut found = false;
        for path in category_paths {
            if path.is_empty() {
                continue;
            }
            let below = category_path_below_media_type(&path, media_type.as_deref(), type_folder)
                .map_err(StorageFailure)?;
            let category_root = below.iter().fold(root.clone(), |acc, seg| acc.join(seg));
            if file_path.starts_with(&category_root) {
                if !found || parts(&category_root) > parts(&best) {
                    best = category_root;
                }
                found = true;
            }
        }
        if found {
            return Ok(best);
        }
        Ok(match relative_first(&root) {
            Some(first) => root.join(first),
            None => root,
        })
    }
}
