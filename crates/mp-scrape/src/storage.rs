//! 刮削用到的存储操作（Python `StorageChain` 的 `list_files`/`get_file_item`/`get_parent_item`/`upload_file`/
//! `link_file`），以及本地存储的实现。
//!
//! Python 版经存储模块分派到具体存储（本地、网盘等）；本 crate 只接入本地存储（`local`），其他存储类型的
//! 查询返回空、上传与硬链接失败，与 Python 中没有模块处理该存储时的结果相同。

use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use mp_storage::{FileItem, LocalStorage, pathutil};

/// 装箱的 `Send` future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 刮削链的存储端口。
pub trait ScrapeStorage: Send + Sync {
    /// 列举目录（`recursion` 为真时递归展开子目录，只返回文件）；查询失败为 `None`。
    fn list_files<'a>(
        &'a self,
        item: &'a FileItem,
        recursion: bool,
    ) -> BoxFuture<'a, Option<Vec<FileItem>>>;

    /// 按存储与路径查询文件或目录；不存在或查询失败为 `None`。
    fn get_file_item<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
    ) -> BoxFuture<'a, Option<FileItem>>;

    /// 父目录项。
    fn get_parent_item<'a>(&'a self, item: &'a FileItem) -> BoxFuture<'a, Option<FileItem>>;

    /// 把本地临时文件上传到 `item` 目录，命名为 `new_name`（成功后源文件由存储删除）。
    fn upload_file<'a>(
        &'a self,
        item: &'a FileItem,
        path: &'a Path,
        new_name: &'a OsStr,
    ) -> BoxFuture<'a, Option<FileItem>>;

    /// 在同一存储内把 `item` 硬链接到 `target`。
    fn link_file<'a>(&'a self, item: &'a FileItem, target: &'a Path) -> BoxFuture<'a, bool>;

    /// `get_item(fileitem)`：按条目自身的存储与路径重新查询。
    fn get_item<'a>(&'a self, item: &'a FileItem) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            let storage = item.storage.as_deref().filter(|s| !s.is_empty())?;
            if !item.has_path() {
                return None;
            }
            let path = pathutil::py_path(item.path_os());
            self.get_file_item(storage, &path).await
        })
    }
}

/// 本地存储（`local`）的刮削端口：查询走严格查询，状态无法确认时按不存在处理并记录警告。
#[derive(Clone)]
pub struct LocalScrapeStorage {
    local: Arc<LocalStorage>,
}

impl std::fmt::Debug for LocalScrapeStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalScrapeStorage").finish_non_exhaustive()
    }
}

impl LocalScrapeStorage {
    /// 包装本地存储。
    #[must_use]
    pub fn new(local: Arc<LocalStorage>) -> Self {
        Self { local }
    }

    fn is_local(storage: Option<&str>) -> bool {
        storage == Some(mp_storage::fileitem::LOCAL)
    }

    async fn list_into(&self, item: &FileItem, recursion: bool, out: &mut Vec<FileItem>) {
        let items = match self.local.list(item).await {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!("【本地】列举目录失败：{err}");
                return;
            }
        };
        if !recursion {
            out.extend(items);
            return;
        }
        for child in items {
            if child.is_dir() {
                Box::pin(self.list_into(&child, true, out)).await;
            } else {
                out.push(child);
            }
        }
    }
}

impl ScrapeStorage for LocalScrapeStorage {
    fn list_files<'a>(
        &'a self,
        item: &'a FileItem,
        recursion: bool,
    ) -> BoxFuture<'a, Option<Vec<FileItem>>> {
        Box::pin(async move {
            if !Self::is_local(item.storage.as_deref()) {
                return None;
            }
            let mut out = Vec::new();
            self.list_into(item, recursion, &mut out).await;
            Some(out)
        })
    }

    fn get_file_item<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
    ) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            if !Self::is_local(Some(storage)) {
                return None;
            }
            match self.local.get_item_strict(path).await {
                Ok(item) => item,
                Err(err) => {
                    tracing::warn!("{err}");
                    None
                }
            }
        })
    }

    fn get_parent_item<'a>(&'a self, item: &'a FileItem) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            if !Self::is_local(item.storage.as_deref()) || !item.has_path() {
                return None;
            }
            let parent = pathutil::parent(item.path_os());
            match self.local.get_item(&parent).await {
                Ok(item) => item,
                Err(err) => {
                    tracing::warn!("{err}");
                    None
                }
            }
        })
    }

    fn upload_file<'a>(
        &'a self,
        item: &'a FileItem,
        path: &'a Path,
        new_name: &'a OsStr,
    ) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            if !Self::is_local(item.storage.as_deref()) {
                return None;
            }
            self.local.upload(item, path, Some(new_name)).await
        })
    }

    fn link_file<'a>(&'a self, item: &'a FileItem, target: &'a Path) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if !Self::is_local(item.storage.as_deref()) {
                return false;
            }
            self.local.link(item, target).await
        })
    }
}
