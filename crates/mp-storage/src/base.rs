//! 存储接口与通用目录快照（Python `StorageBase`）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use mp_fsworker::FsError;
use tracing::{debug, warn};

use crate::fileitem::FileItem;
use crate::pathutil;

/// 存储操作错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// 无法确认存储状态（Python `StorageQueryError`）。
    #[error("{0}")]
    Query(String),
    /// 文件系统错误（Python `OSError`，含代理超时）。
    #[error(transparent)]
    Fs(#[from] FsError),
    /// 参数错误（Python `ValueError`）。
    #[error("{0}")]
    Value(String),
}

impl StorageError {
    /// 由标准库 I/O 错误构造（保留错误号）。
    #[must_use]
    pub fn io(error: &std::io::Error) -> Self {
        Self::Fs(fs_error(error))
    }

    /// 错误号（非文件系统错误为 0）。
    #[must_use]
    pub fn errno(&self) -> i32 {
        match self {
            Self::Fs(e) => e.errno(),
            _ => 0,
        }
    }
}

/// 标准库 I/O 错误转成代理错误（`[Errno N] 描述`）。
#[must_use]
pub fn fs_error(error: &std::io::Error) -> FsError {
    match error.raw_os_error() {
        Some(errno) => FsError::Os {
            errno,
            message: mp_fsworker::worker::strerror(errno),
        },
        None => FsError::Os {
            errno: 0,
            message: error.to_string(),
        },
    }
}

/// 存储操作结果。
pub type StorageResult<T> = Result<T, StorageError>;

/// 快照中的一个文件。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotEntry {
    /// 字节数（未知为 0）。
    pub size: i64,
    /// 修改时间（Unix 秒）。
    pub modify_time: Option<f64>,
    /// 文件标识。
    pub fileid: Option<String>,
    /// 条目类型。
    pub kind: Option<String>,
}

/// 路径到文件信息的快照（不含目录）。
pub type SnapshotInfo = BTreeMap<OsString, SnapshotEntry>;

/// 快照参数。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotOptions {
    /// 上一轮快照的 Unix 秒级时间；为空时不按目录时间跳过子树。
    pub last_snapshot_time: Option<f64>,
    /// 目录递归深度上限，根目录深度为 0。
    pub max_depth: i64,
    /// 上一轮完整快照：保留未遍历子树并删除已确认消失的文件。
    pub previous: Option<SnapshotInfo>,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            last_snapshot_time: None,
            max_depth: 5,
            previous: None,
        }
    }
}

/// 存储接口（快照与整理需要的查询部分）。
pub trait StorageBase: Send + Sync {
    /// 存储类型（`StorageSchema` 取值）。
    fn schema(&self) -> &str;

    /// 支持的整理方式：标识到显示名称。
    fn transtype(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// 是否支持某种整理方式。
    fn is_support_transtype(&self, transtype: &str) -> bool {
        self.transtype().iter().any(|(k, _)| *k == transtype)
    }

    /// 增量快照是否按目录修改时间跳过未变化子树。
    fn snapshot_check_folder_modtime(&self) -> bool {
        true
    }

    /// 快照是否使用能区分缺失与故障的严格查询。
    fn snapshot_strict_query(&self) -> bool {
        false
    }

    /// 列举目录（普通查询；`None` 表示无结果）。
    fn list(
        &self,
        item: &FileItem,
    ) -> impl Future<Output = StorageResult<Option<Vec<FileItem>>>> + Send;

    /// 完整列举目录，区分空目录与查询失败。
    fn list_strict(
        &self,
        item: &FileItem,
    ) -> impl Future<Output = StorageResult<Option<Vec<FileItem>>>> + Send {
        let message = format!(
            "存储 {} 未实现严格目录查询: {}",
            self.schema(),
            item.path_os().to_string_lossy()
        );
        async move { Err(StorageError::Query(message)) }
    }

    /// 按路径查询（普通查询）。
    fn get_item(&self, path: &Path)
    -> impl Future<Output = StorageResult<Option<FileItem>>> + Send;

    /// 按路径严格查询：`None` 只表示确认不存在。
    fn get_item_strict(
        &self,
        path: &Path,
    ) -> impl Future<Output = StorageResult<Option<FileItem>>> + Send;

    /// 父目录（`get_item(Path(path).parent)`）。
    fn get_parent(
        &self,
        item: &FileItem,
    ) -> impl Future<Output = StorageResult<Option<FileItem>>> + Send {
        let parent = item.has_path().then(|| pathutil::parent(item.path_os()));
        async move {
            match parent {
                Some(parent) => self.get_item(&parent).await,
                None => Ok(None),
            }
        }
    }
}

struct SnapshotState {
    files: SnapshotInfo,
    children: HashMap<PathBuf, HashSet<PathBuf>>,
    previous_files: HashMap<PathBuf, OsString>,
}

impl SnapshotState {
    fn new(root: &Path, previous: Option<SnapshotInfo>) -> Self {
        let files: SnapshotInfo = previous
            .unwrap_or_default()
            .into_iter()
            .filter(|(path, _)| pathutil::is_relative_to(path, root))
            .collect();
        let mut children: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        let mut previous_files = HashMap::new();
        let root_depth = segments(root).len();
        for key in files.keys() {
            let normalized = pathutil::py_path(key);
            previous_files.insert(normalized.clone(), key.clone());
            let all = segments(&normalized);
            let relative = &all[root_depth.min(all.len())..];
            let mut directory = root.to_path_buf();
            for part in relative {
                let child = pathutil::join(&directory, OsString::from_vec(part.clone()));
                children
                    .entry(directory.clone())
                    .or_default()
                    .insert(child.clone());
                directory = child;
            }
        }
        Self {
            files,
            children,
            previous_files,
        }
    }

    fn remove_subtree(&mut self, path: PathBuf) {
        let mut pending = vec![path];
        while let Some(current) = pending.pop() {
            if let Some(old) = self.previous_files.remove(&current) {
                self.files.remove(&old);
            }
            pending.extend(self.children.remove(&current).unwrap_or_default());
        }
    }

    fn remove_deleted_children(&mut self, item: &FileItem, listed: &[FileItem]) {
        if !item.has_path() {
            return;
        }
        let directory = pathutil::py_path(item.path_os());
        let current: HashSet<PathBuf> = listed
            .iter()
            .filter(|f| f.has_path())
            .map(|f| pathutil::py_path(f.path_os()))
            .collect();
        for child in self.children.remove(&directory).unwrap_or_default() {
            if !current.contains(&child) {
                self.remove_subtree(child);
            }
        }
    }
}

fn segments(path: &Path) -> Vec<Vec<u8>> {
    path.as_os_str()
        .as_bytes()
        .split(|b| *b == b'/')
        .filter(|s| !s.is_empty() && *s != b".")
        .map(<[u8]>::to_vec)
        .collect()
}

/// 递归记录文件信息，并复用增量快照中未变化的子树（Python `StorageBase.snapshot`）。
///
/// `Ok(Some(空))` 是有效结果；严格查询失败时为 `Ok(None)`（调用方保留旧基线）。普通查询模式下
/// 根路径查询的非 `StorageQueryError` 错误原样返回。
pub async fn snapshot<S: StorageBase + ?Sized>(
    storage: &S,
    path: &Path,
    options: SnapshotOptions,
) -> StorageResult<Option<SnapshotInfo>> {
    let strict = storage.snapshot_strict_query();
    let root = pathutil::py_path(path.as_os_str());
    let mut state = SnapshotState::new(&root, options.previous);
    let item = if strict {
        storage.get_item_strict(path).await
    } else {
        storage.get_item(path).await
    };
    let item = match item {
        Ok(Some(item)) => item,
        Ok(None) => return Ok(Some(SnapshotInfo::new())),
        Err(StorageError::Query(message)) => {
            warn!(
                "存储快照失败，保留上次基线: {}:{} - {message}",
                storage.schema(),
                path.display()
            );
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let mut stack = vec![(item, 0_i64)];
    while let Some((item, depth)) = stack.pop() {
        match snapshot_one(
            storage,
            &item,
            depth,
            options.last_snapshot_time,
            options.max_depth,
            &mut state,
        )
        .await
        {
            Ok(children) => {
                for child in children.into_iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
            Err(error) => {
                if strict {
                    let message = match error {
                        StorageError::Query(message) => message,
                        other => format!(
                            "读取快照路径失败: {} - {other}",
                            item.path_os().to_string_lossy()
                        ),
                    };
                    warn!(
                        "存储快照失败，保留上次基线: {}:{} - {message}",
                        storage.schema(),
                        path.display()
                    );
                    return Ok(None);
                }
                debug!(
                    "Snapshot error for {}: {error}",
                    item.path_os().to_string_lossy()
                );
            }
        }
    }
    Ok(Some(state.files))
}

/// 处理一个条目：文件写入快照；目录返回需要继续遍历的子项。
async fn snapshot_one<S: StorageBase + ?Sized>(
    storage: &S,
    item: &FileItem,
    depth: i64,
    last_snapshot_time: Option<f64>,
    max_depth: i64,
    state: &mut SnapshotState,
) -> StorageResult<Vec<FileItem>> {
    if !item.has_path() {
        return Ok(Vec::new());
    }
    if !item.is_dir() {
        state.files.insert(
            item.path.clone().unwrap_or_default(),
            SnapshotEntry {
                size: item.size.unwrap_or(0),
                modify_time: item.modify_time,
                fileid: item.fileid.clone(),
                kind: item.kind.clone(),
            },
        );
        return Ok(Vec::new());
    }
    if depth >= max_depth {
        return Ok(Vec::new());
    }
    if depth > 0
        && storage.snapshot_check_folder_modtime()
        && let (Some(last), Some(modified)) = (last_snapshot_time, item.modify_time)
        && last != 0.0
        && modified != 0.0
        && modified <= last
    {
        return Ok(Vec::new());
    }
    let listed = if storage.snapshot_strict_query() {
        match storage.list_strict(item).await? {
            Some(items) => items,
            None => {
                return Err(StorageError::Query(format!(
                    "目录查询没有返回完整结果: {}",
                    item.path_os().to_string_lossy()
                )));
            }
        }
    } else {
        match storage.list(item).await? {
            Some(items) => items,
            None => return Ok(Vec::new()),
        }
    };
    state.remove_deleted_children(item, &listed);
    Ok(listed)
}
