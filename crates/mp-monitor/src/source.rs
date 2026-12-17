//! 把 `mp-storage` 的存储快照接到远程轮询（Python `StorageChain().snapshot_storage` →
//! `FileManagerModule.snapshot_storage` → `StorageBase.snapshot`）。

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use mp_storage::{SnapshotEntry, SnapshotInfo, SnapshotOptions, StorageBase};
use serde_json::{Map, Value};
use tracing::error;

use crate::dispatcher::BoxFuture;
use crate::poller::SnapshotSource;
use crate::pyval;
use crate::snapshot::Snapshot;

/// 按存储标识取存储实现。
pub type StorageResolver<S> = Arc<dyn Fn(&str) -> Option<Arc<S>> + Send + Sync>;

/// 基于 [`mp_storage::snapshot`] 的快照来源；不支持的存储返回 `Ok(None)`（快照失败）。
pub struct StorageSnapshotSource<S: StorageBase + 'static> {
    resolver: StorageResolver<S>,
}

impl<S: StorageBase + 'static> std::fmt::Debug for StorageSnapshotSource<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageSnapshotSource")
            .finish_non_exhaustive()
    }
}

impl<S: StorageBase + 'static> StorageSnapshotSource<S> {
    /// 新建。
    #[must_use]
    pub fn new(resolver: StorageResolver<S>) -> Self {
        Self { resolver }
    }
}

/// 快照条目转换为 Python 的字典形态（`size`/`modify_time`/`fileid`/`type`）。
#[must_use]
pub fn entry_to_value(entry: &SnapshotEntry) -> Value {
    let mut map = Map::new();
    map.insert("size".to_owned(), Value::from(entry.size));
    map.insert(
        "modify_time".to_owned(),
        entry
            .modify_time
            .and_then(serde_json::Number::from_f64)
            .map_or(Value::Null, Value::Number),
    );
    map.insert(
        "fileid".to_owned(),
        entry.fileid.clone().map_or(Value::Null, Value::String),
    );
    map.insert(
        "type".to_owned(),
        entry.kind.clone().map_or(Value::Null, Value::String),
    );
    Value::Object(map)
}

/// Python 字典形态的快照转换为存储层的快照。
#[must_use]
pub fn snapshot_to_info(snapshot: &Snapshot) -> SnapshotInfo {
    snapshot
        .iter()
        .map(|(path, info)| {
            let size = info
                .get("size")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(float_to_i64)))
                .unwrap_or(0);
            let entry = SnapshotEntry {
                size,
                modify_time: info.get("modify_time").and_then(Value::as_f64),
                fileid: info.get("fileid").and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Null => None,
                    other => Some(other.to_string()),
                }),
                kind: info.get("type").and_then(Value::as_str).map(str::to_owned),
            };
            (OsString::from(path), entry)
        })
        .collect()
}

#[allow(clippy::cast_possible_truncation)]
fn float_to_i64(value: f64) -> i64 {
    value as i64
}

impl<S: StorageBase + 'static> SnapshotSource for StorageSnapshotSource<S> {
    fn snapshot_storage<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
        last_snapshot_time: &'a Value,
        previous: Option<&'a Snapshot>,
    ) -> BoxFuture<'a, Result<Option<Snapshot>, String>> {
        Box::pin(async move {
            let Some(oper) = (self.resolver)(storage) else {
                error!("不支持 {storage} 的快照处理");
                return Ok(None);
            };
            let last = if pyval::truthy(last_snapshot_time) {
                last_snapshot_time.as_f64()
            } else {
                None
            };
            let options = SnapshotOptions {
                last_snapshot_time: last,
                previous: previous.map(snapshot_to_info),
                ..SnapshotOptions::default()
            };
            let info = mp_storage::base::snapshot(oper.as_ref(), path, options)
                .await
                .map_err(|e| e.to_string())?;
            Ok(info.map(|files| {
                files
                    .iter()
                    .map(|(k, v)| (k.to_string_lossy().into_owned(), entry_to_value(v)))
                    .collect()
            }))
        })
    }
}
