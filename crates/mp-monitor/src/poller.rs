//! 按存储快照轮询文件变化并分发整理（Python `app/monitor/poller.py`）。
//!
//! 每轮按存储加载上次基线，逐个监控路径做增量快照（存储层负责对账删除与复用未变化子树），合并成功
//! 路径与失败路径的旧基线后比对新增与修改并交给分发器，最后落盘。首次快照只建立基线；读取基线失败、
//! 首次快照有路径失败、全部路径失败时本轮不落盘。部分路径失败时增量游标固定在旧值，避免失败路径里
//! 时间落在新旧游标之间的变更被后续增量查询永久跳过。同一存储连续异常 [`FAILURE_ALERT_THRESHOLD`]
//! 次推送告警，恢复后再推送一次恢复消息。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use crate::dispatcher::{BoxFuture, FileVersion, TransferDispatcher};
use crate::paths;
use crate::snapshot::{self, Snapshot, SnapshotStore};

/// 同一存储连续异常达到该次数后推送告警。
pub const FAILURE_ALERT_THRESHOLD: i64 = 3;

/// 存储快照来源（Python `StorageChain().snapshot_storage`）。
pub trait SnapshotSource: Send + Sync {
    /// 对一个监控路径做（增量）快照；`Ok(None)` 为快照失败（保留旧基线），`Err` 为调用抛出的异常。
    fn snapshot_storage<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
        last_snapshot_time: &'a Value,
        previous: Option<&'a Snapshot>,
    ) -> BoxFuture<'a, Result<Option<Snapshot>, String>>;
}

/// 告警回调：(存储, 消息)。
pub type AlertCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// 远程目录轮询监控（Python `RemotePoller`）。
pub struct RemotePoller {
    store: Arc<SnapshotStore>,
    dispatcher: Arc<TransferDispatcher>,
    source: Arc<dyn SnapshotSource>,
    alert: Option<AlertCallback>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    failures: Mutex<HashMap<String, i64>>,
}

impl std::fmt::Debug for RemotePoller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemotePoller").finish_non_exhaustive()
    }
}

/// `str(Path(p))`。
fn show(path: &Path) -> String {
    paths::posix(path)
}

fn joined(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| show(p)).collect::<Vec<_>>().join(",")
}

/// 快照条目的文件版本（`size` 缺省为 0；条目不是对象时整体即大小）。
fn entry_version(info: Option<&Value>) -> FileVersion {
    let as_i64 = |v: &Value| {
        v.as_i64()
            .or_else(|| v.as_f64().map(py_int))
            .or_else(|| v.as_bool().map(i64::from))
    };
    match info {
        Some(Value::Object(map)) => FileVersion {
            size: match map.get("size") {
                None => Some(0),
                Some(v) => as_i64(v),
            },
            modify_time: map.get("modify_time").and_then(Value::as_f64),
            fileid: map.get("fileid").and_then(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            }),
        },
        Some(other) => FileVersion {
            size: as_i64(other),
            ..FileVersion::default()
        },
        None => FileVersion {
            size: Some(0),
            ..FileVersion::default()
        },
    }
}

#[allow(clippy::cast_possible_truncation)]
fn py_int(value: f64) -> i64 {
    value as i64
}

/// 提取监控目录范围内的快照。
#[must_use]
pub fn snapshot_for_path(snapshot: &Snapshot, mon_path: &Path) -> Snapshot {
    snapshot
        .iter()
        .filter(|(path, _)| mp_storage::pathutil::is_relative_to(path.as_str(), mon_path))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

impl RemotePoller {
    /// 新建。
    #[must_use]
    pub fn new(
        store: Arc<SnapshotStore>,
        dispatcher: Arc<TransferDispatcher>,
        source: Arc<dyn SnapshotSource>,
        alert: Option<AlertCallback>,
    ) -> Self {
        Self {
            store,
            dispatcher,
            source,
            alert,
            locks: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// 存储当前的连续失败次数。
    #[must_use]
    pub fn failure_count(&self, storage: &str) -> i64 {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(storage)
            .copied()
            .unwrap_or(0)
    }

    fn lock_for(&self, storage: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(storage.to_owned())
            .or_default()
            .clone()
    }

    fn note_failure(&self, storage: &str, reason: &str) {
        let count = {
            let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
            let count = failures.get(storage).copied().unwrap_or(0) + 1;
            failures.insert(storage.to_owned(), count);
            count
        };
        warn!("远程目录监控异常（连续第 {count} 次）: {storage} - {reason}");
        if count == FAILURE_ALERT_THRESHOLD
            && let Some(alert) = &self.alert
        {
            alert(
                storage,
                &format!(
                    "远程目录监控连续 {count} 次异常: {storage}\n原因: {reason}\n将继续按周期重试"
                ),
            );
        }
    }

    fn note_success(&self, storage: &str) {
        let previous = self
            .failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(storage.to_owned(), 0)
            .unwrap_or(0);
        if previous >= FAILURE_ALERT_THRESHOLD
            && let Some(alert) = &self.alert
        {
            alert(storage, &format!("远程目录监控已恢复: {storage}"));
        }
    }

    /// 执行一轮轮询，返回基线文件数量；本轮没有有效结果时为 `None`。
    pub async fn poll(&self, storage: &str, mon_paths: &[PathBuf]) -> Option<usize> {
        let lock = self.lock_for(storage);
        let _guard = lock.lock().await;
        match self.poll_locked(storage, mon_paths).await {
            Ok(result) => result,
            Err(e) => {
                let scope = if mon_paths.is_empty() {
                    "未配置路径".to_owned()
                } else {
                    joined(mon_paths)
                };
                error!("轮询监控 {storage}:{scope} 出现错误：{e}");
                self.note_failure(storage, &e);
                None
            }
        }
    }

    async fn poll_locked(
        &self,
        storage: &str,
        mon_paths: &[PathBuf],
    ) -> Result<Option<usize>, String> {
        let (old_data, load_ok) = self.store.load_checked(storage);
        if !load_ok {
            self.note_failure(storage, "读取快照基线失败，跳过本轮");
            return Ok(None);
        }
        let is_first = old_data.is_none();
        let old_snapshot: Snapshot = old_data
            .as_ref()
            .and_then(|d| d.get("snapshot"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let last_snapshot_time = old_data.as_ref().map_or_else(
            || json!(0),
            |d| d.get("timestamp").cloned().unwrap_or(json!(0)),
        );

        let mut path_snapshots = Vec::new();
        let mut failed: Vec<PathBuf> = Vec::new();
        for mon_path in mon_paths {
            debug!("开始对 {storage}:{} 进行快照...", show(mon_path));
            let snapshot = self
                .source
                .snapshot_storage(storage, mon_path, &last_snapshot_time, Some(&old_snapshot))
                .await?;
            match snapshot {
                None => {
                    warn!("获取 {storage}:{} 快照失败", show(mon_path));
                    failed.push(mon_path.clone());
                }
                Some(snapshot) => {
                    info!(
                        "{storage}:{} 快照完成，发现 {} 个文件",
                        show(mon_path),
                        snapshot.len()
                    );
                    path_snapshots.push(snapshot);
                }
            }
        }

        if !failed.is_empty() && (is_first || failed.len() == mon_paths.len()) {
            self.note_failure(storage, &format!("快照失败:{}", joined(&failed)));
            return Ok(None);
        }

        let mut current = Snapshot::new();
        for path in &failed {
            current.extend(snapshot_for_path(&old_snapshot, path));
        }
        for snapshot in path_snapshots {
            current.extend(snapshot);
        }
        let file_count = current.len();

        if is_first {
            info!("{storage} 首次快照完成，共 {file_count} 个文件");
            info!("*** 首次快照仅建立基准，不会处理现有文件。后续监控将处理新增和修改的文件 ***");
        } else {
            self.handle_changes(storage, &old_snapshot, &current).await;
        }

        let pinned = if failed.is_empty() {
            None
        } else {
            Some(&last_snapshot_time)
        };
        if !self.store.save(
            storage,
            &current,
            file_count,
            Some(&last_snapshot_time),
            pinned,
        ) {
            self.note_failure(storage, "保存快照基线失败");
            return Ok(None);
        }
        if failed.is_empty() {
            self.note_success(storage);
        } else {
            self.note_failure(storage, &format!("部分路径快照失败: {}", joined(&failed)));
        }
        Ok(Some(file_count))
    }

    async fn handle_changes(&self, storage: &str, old: &Snapshot, new: &Snapshot) {
        let changes = snapshot::compare(old, new);
        let pick = |list: Vec<String>| -> Vec<String> {
            list.into_iter()
                .filter(|p| self.dispatcher.is_transfer_candidate_path(Path::new(p)))
                .collect()
        };
        let added = pick(changes.added);
        let modified = pick(changes.modified);
        let mut handled_added = 0;
        for path in &added {
            if self
                .dispatcher
                .handle_file(storage, Path::new(path), entry_version(new.get(path)))
                .await
            {
                handled_added += 1;
            }
        }
        let mut handled_modified = 0;
        for path in &modified {
            if self
                .dispatcher
                .handle_file(storage, Path::new(path), entry_version(new.get(path)))
                .await
            {
                handled_modified += 1;
            }
        }
        if handled_added > 0 || handled_modified > 0 {
            info!("{storage} 发现 {handled_added} 个新增文件，{handled_modified} 个修改文件");
        } else {
            debug!("{storage} 无文件变化");
        }
    }

    /// 强制全量扫描单个路径并处理其中所有文件（包括已存在的文件），然后与已有基线合并落盘。
    pub async fn force_full_scan(&self, storage: &str, mon_path: &Path) -> bool {
        let lock = self.lock_for(storage);
        let _guard = lock.lock().await;
        match self.force_full_scan_locked(storage, mon_path).await {
            Ok(done) => done,
            Err(e) => {
                error!("强制全量扫描失败: {storage}:{} - {e}", show(mon_path));
                false
            }
        }
    }

    async fn force_full_scan_locked(&self, storage: &str, mon_path: &Path) -> Result<bool, String> {
        info!("开始强制全量扫描: {storage}:{}", show(mon_path));
        let Some(new_snapshot) = self
            .source
            .snapshot_storage(storage, mon_path, &json!(0), None)
            .await?
        else {
            warn!("获取 {storage}:{} 快照失败", show(mon_path));
            return Ok(false);
        };
        let file_count = new_snapshot.len();
        info!(
            "{storage}:{} 全量扫描完成，发现 {file_count} 个文件",
            show(mon_path)
        );
        let mut processed = 0;
        for (path, info) in &new_snapshot {
            if !self.dispatcher.is_transfer_candidate_path(Path::new(path)) {
                continue;
            }
            if self
                .dispatcher
                .handle_file(storage, Path::new(path), entry_version(Some(info)))
                .await
            {
                processed += 1;
            }
        }
        info!(
            "{storage}:{} 全量扫描完成，共处理 {processed}/{file_count} 个文件",
            show(mon_path)
        );

        // 单根扫描必须与已有基线合并；读取失败时落盘会抹掉同存储下其他监控路径的基线。
        let (old_data, load_ok) = self.store.load_checked(storage);
        if !load_ok {
            error!(
                "读取快照基线失败，已跳过落盘以避免覆盖其他监控路径: {storage}:{}",
                show(mon_path)
            );
            return Ok(false);
        }
        let old_snapshot: Snapshot = old_data
            .as_ref()
            .and_then(|d| d.get("snapshot"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let replaced = snapshot_for_path(&old_snapshot, mon_path);
        let mut current: Snapshot = old_snapshot
            .into_iter()
            .filter(|(path, _)| !replaced.contains_key(path))
            .collect();
        current.extend(new_snapshot);
        // 单根扫描不能推进存储级游标，否则会越过其他根尚未读取的修改。
        let cursor = old_data.as_ref().map_or_else(
            || json!(0),
            |d| d.get("timestamp").cloned().unwrap_or(json!(0)),
        );
        let count = current.len();
        if !self
            .store
            .save(storage, &current, count, None, Some(&cursor))
        {
            error!(
                "保存快照基线失败，全量扫描未完成: {storage}:{}",
                show(mon_path)
            );
            return Ok(false);
        }
        Ok(true)
    }
}
