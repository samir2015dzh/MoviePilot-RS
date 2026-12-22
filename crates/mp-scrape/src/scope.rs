//! 刮削的路径范围：手动刮削只在授权的目录内读写，不跟随指向范围外的符号链接（Python 会跟随）。

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use mp_storage::{FileItem, pathutil};

use crate::storage::{BoxFuture, ScrapeStorage};

/// 允许读写的目录，均为真实路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrapeScope {
    /// 整棵目录树都允许
    pub trees: Vec<PathBuf>,
    /// 只允许目录本身（季目录的图片会写到剧集根目录），不含子目录
    pub directories: Vec<PathBuf>,
}

impl ScrapeScope {
    /// `directory` 解析符号链接后是否在范围内。
    #[must_use]
    pub fn allows(&self, directory: &Path) -> bool {
        let real = pathutil::realpath(directory);
        self.directories.contains(&real) || self.trees.iter().any(|tree| real.starts_with(tree))
    }
}

/// 限定范围的存储：范围外的目录不列举、不写入。
pub(crate) struct ScopedStorage {
    inner: Arc<dyn ScrapeStorage>,
    scope: Arc<ScrapeScope>,
    skipped: Mutex<BTreeSet<PathBuf>>,
}

impl ScopedStorage {
    pub(crate) fn new(inner: Arc<dyn ScrapeStorage>, scope: ScrapeScope) -> Self {
        Self {
            inner,
            scope: Arc::new(scope),
            skipped: Mutex::default(),
        }
    }

    /// 跳过的范围外目录数。
    pub(crate) fn skipped(&self) -> usize {
        self.skipped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// 逐个判断目录是否在范围内；无法判断时按范围外处理。
    async fn check(&self, directories: Vec<PathBuf>) -> Vec<bool> {
        let (scope, count) = (Arc::clone(&self.scope), directories.len());
        tokio::task::spawn_blocking(move || {
            directories.iter().map(|path| scope.allows(path)).collect()
        })
        .await
        .unwrap_or_else(|_| vec![false; count])
    }

    async fn allows(&self, directory: PathBuf) -> bool {
        self.check(vec![directory.clone()]).await == [true] || self.reject(directory)
    }

    fn reject(&self, directory: PathBuf) -> bool {
        tracing::warn!("{} 不在刮削的目录范围内，已跳过", directory.display());
        self.skipped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(directory);
        false
    }
}

fn path_of(item: &FileItem) -> PathBuf {
    pathutil::py_path(item.path_os())
}

impl ScrapeStorage for ScopedStorage {
    fn list_files<'a>(
        &'a self,
        item: &'a FileItem,
        recursion: bool,
    ) -> BoxFuture<'a, Option<Vec<FileItem>>> {
        Box::pin(async move {
            if !self.allows(path_of(item)).await {
                return None;
            }
            let mut out = Vec::new();
            for child in self.inner.list_files(item, false).await? {
                if !child.is_dir() {
                    out.push(child);
                } else if self.allows(path_of(&child)).await {
                    if recursion {
                        out.extend(self.list_files(&child, true).await.unwrap_or_default());
                    } else {
                        out.push(child);
                    }
                }
            }
            Some(out)
        })
    }

    fn get_file_item<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
    ) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            if !self.allows(pathutil::parent(path)).await {
                return None;
            }
            self.inner.get_file_item(storage, path).await
        })
    }

    fn get_parent_item<'a>(&'a self, item: &'a FileItem) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            if !self.allows(pathutil::parent(item.path_os())).await {
                return None;
            }
            self.inner.get_parent_item(item).await
        })
    }

    fn upload_file<'a>(
        &'a self,
        item: &'a FileItem,
        path: &'a Path,
        new_name: &'a OsStr,
    ) -> BoxFuture<'a, Option<FileItem>> {
        Box::pin(async move {
            if !self.allows(path_of(item)).await {
                return None;
            }
            self.inner.upload_file(item, path, new_name).await
        })
    }

    fn link_file<'a>(&'a self, item: &'a FileItem, target: &'a Path) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.allows(pathutil::parent(target)).await && self.inner.link_file(item, target).await
        })
    }
}
