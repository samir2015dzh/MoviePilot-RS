//! 下载与整理历史的删除、清空和清理确认（Python `app/application/history/mutation.py` 的
//! `DownloadHistoryMutationCommand`、`TransferHistoryMutationCommand`）。

use std::ffi::OsString;

use mp_storage::FileItem;
use mp_storage::instances::{StorageRecord, StorageSnapshot};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::error::HistoryResult;
use crate::feedback::refused_existing_target;
use crate::media_delete::MediaFileDeleter;
use crate::py::{py_float, py_int};
use crate::recovery::TransferRecovery;
use crate::retry::RetryPolicy;
use crate::transfer_history::TransferHistoryRow;
use crate::{download_history, transfer_history};

/// `HistoryMutationResult`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationResult {
    /// 是否成功。
    pub success: bool,
    /// 提示。
    pub message: String,
}

impl MutationResult {
    fn new(success: bool, message: &str) -> Self {
        Self {
            success,
            message: message.to_owned(),
        }
    }
}

/// `TransferHistoryDeleteStep.status`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    /// 未请求。
    NotRequested,
    /// 已删除。
    Deleted,
    /// 原目标已不存在。
    AlreadyMissing,
    /// 删除或校验失败。
    Failed,
}

impl StepStatus {
    /// 接口取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::Deleted => "deleted",
            Self::AlreadyMissing => "already_missing",
            Self::Failed => "failed",
        }
    }

    fn completed(self) -> bool {
        matches!(self, Self::Deleted | Self::AlreadyMissing)
    }
}

/// `TransferHistoryDeleteStep`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteStep {
    /// 状态。
    pub status: StepStatus,
    /// 无法继续处理时的原因，正常为空。
    pub message: String,
}

impl DeleteStep {
    fn new(status: StepStatus) -> Self {
        Self {
            status,
            message: String::new(),
        }
    }

    fn failed(message: String) -> Self {
        Self {
            status: StepStatus::Failed,
            message,
        }
    }

    fn to_json(&self) -> Value {
        json!({ "status": self.status.as_str(), "message": self.message })
    }
}

/// `TransferHistoryDeleteResult`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteResult {
    /// 源文件处理结果。
    pub source: DeleteStep,
    /// 目标文件处理结果。
    pub destination: DeleteStep,
    /// `deleted`、`retained` 或 `not_found`。
    pub history: &'static str,
    /// 提示。
    pub message: String,
    /// 源文件已删除（或已不存在）时应发布的 `DownloadFileDeleted` 载荷。
    pub download_file_deleted: Option<Value>,
}

impl DeleteResult {
    fn untouched(history: &'static str, message: &str) -> Self {
        Self {
            source: DeleteStep::new(StepStatus::NotRequested),
            destination: DeleteStep::new(StepStatus::NotRequested),
            history,
            message: message.to_owned(),
            download_file_deleted: None,
        }
    }

    /// 接口成功标志：历史已删除。
    #[must_use]
    pub fn success(&self) -> bool {
        self.history == "deleted"
    }

    /// 接口 `data`（字段顺序同 pydantic 模型）。
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "source": self.source.to_json(),
            "destination": self.destination.to_json(),
            "history": self.history,
            "message": self.message,
        })
    }
}

/// `DownloadHistoryMutationCommand.delete`：删除一条下载历史（不删除文件记录）。
pub async fn delete_download_history(
    pool: &PgPool,
    history_id: i64,
) -> HistoryResult<MutationResult> {
    let mut tx = pool.begin().await?;
    download_history::delete_history(&mut tx, history_id).await?;
    tx.commit().await?;
    Ok(MutationResult::new(true, ""))
}

/// 历史 JSON 快照转为文件项（`FileItem.model_validate`）；字段类型不符时为 `None`。
#[must_use]
pub fn fileitem_from_payload(payload: &Map<String, Value>) -> Option<FileItem> {
    fn text(
        payload: &Map<String, Value>,
        name: &str,
        default: Option<&str>,
    ) -> Result<Option<String>, ()> {
        match payload.get(name) {
            None => Ok(default.map(str::to_owned)),
            Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(()),
        }
    }
    fn number<T>(
        payload: &Map<String, Value>,
        name: &str,
        convert: fn(&Value) -> Option<T>,
    ) -> Result<Option<T>, ()> {
        match payload.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value @ (Value::Number(_) | Value::String(_))) => {
                convert(value).map(Some).ok_or(())
            }
            Some(_) => Err(()),
        }
    }
    let build = || -> Result<FileItem, ()> {
        let mut item = FileItem {
            path: text(payload, "path", Some("/"))?.map(OsString::from),
            storage: text(payload, "storage", Some(mp_storage::fileitem::LOCAL))?,
            kind: text(payload, "type", None)?,
            name: text(payload, "name", None)?.map(OsString::from),
            basename: text(payload, "basename", None)?.map(OsString::from),
            extension: text(payload, "extension", None)?.map(OsString::from),
            size: number(payload, "size", py_int)?,
            modify_time: number(payload, "modify_time", py_float)?,
            fileid: text(payload, "fileid", None)?,
            parent_fileid: text(payload, "parent_fileid", None)?,
            ..FileItem::default()
        };
        if let Some(children) = payload.get("children") {
            item.children = match children {
                Value::Null => None,
                Value::Array(list) => Some(
                    list.iter()
                        .map(|child| child.as_object().and_then(fileitem_from_payload).ok_or(()))
                        .collect::<Result<_, ()>>()?,
                ),
                _ => return Err(()),
            };
        }
        Ok(item)
    };
    build().ok()
}

/// `StorageSnapshot.bind_fileitem_payload`：只把存储引用（含子节点）替换为稳定实例 ID。
#[must_use]
pub fn bind_fileitem_payload(
    snapshot: &StorageSnapshot,
    payload: &Map<String, Value>,
) -> Map<String, Value> {
    let mut bound = payload.clone();
    if let Some(Value::String(storage)) = bound.get("storage") {
        let id = snapshot.get_id(storage);
        bound.insert("storage".into(), Value::String(id));
    }
    if let Some(Value::Array(children)) = bound.get("children") {
        let children = children
            .iter()
            .map(|child| match child {
                Value::Object(map) => Value::Object(bind_fileitem_payload(snapshot, map)),
                other => other.clone(),
            })
            .collect();
        bound.insert("children".into(), Value::Array(children));
    }
    bound
}

/// 整理历史变更：删除（含可选的源/目标文件清理）、清空与下载器清理确认。
pub struct TransferHistoryMutation<'a> {
    pool: &'a PgPool,
    recovery: &'a TransferRecovery,
    records: &'a [StorageRecord],
    files: &'a MediaFileDeleter<'a>,
    retry: &'a RetryPolicy<'a>,
}

impl std::fmt::Debug for TransferHistoryMutation<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferHistoryMutation")
            .finish_non_exhaustive()
    }
}

impl<'a> TransferHistoryMutation<'a> {
    /// 组装：连接池、恢复操作、存储实例配置、文件删除与失败计数缓存。
    #[must_use]
    pub fn new(
        pool: &'a PgPool,
        recovery: &'a TransferRecovery,
        records: &'a [StorageRecord],
        files: &'a MediaFileDeleter<'a>,
        retry: &'a RetryPolicy<'a>,
    ) -> Self {
        Self {
            pool,
            recovery,
            records,
            files,
            retry,
        }
    }

    /// `delete`：删除整理记录并返回源、目标文件及历史记录的分项结果。持久失败任务先放弃（独立事务）。
    pub async fn delete(
        &self,
        history_id: i64,
        delete_source: bool,
        delete_destination: bool,
    ) -> HistoryResult<DeleteResult> {
        let history = {
            let mut conn = self.pool.acquire().await?;
            transfer_history::get_i64(&mut conn, history_id).await?
        };
        let Some(history) = history else {
            return Ok(DeleteResult::untouched("not_found", "记录不存在"));
        };
        if let Some(task_id) = history.transfer_task_id.as_deref() {
            let Some(revision) = history.transfer_settlement_revision.filter(|r| *r != 0) else {
                return Ok(DeleteResult::untouched(
                    "retained",
                    "持久整理失败记录缺少结算版本，请刷新后重试",
                ));
            };
            let discard = self
                .recovery
                .discard_failed(task_id, history.id, revision)
                .await?;
            if !discard.discarded {
                return Ok(DeleteResult::untouched("retained", &discard.message));
            }
        }
        let snapshot = StorageSnapshot::new(self.records);
        let refused = refused_existing_target(
            history.status,
            history.failure_stage.as_deref(),
            history.errmsg.as_deref(),
        );
        let superseded = if delete_destination && !refused {
            let mut conn = self.pool.acquire().await?;
            transfer_history::other_target_owner(&mut conn, &history, &snapshot).await?
        } else {
            None
        };
        let kept = if refused {
            Some("目标位置是整理前就有的文件，已保留")
        } else {
            superseded.map(|_| "目标位置是其他整理记录的文件，已保留")
        };
        let destination = self
            .delete_destination(&snapshot, &history, kept, delete_destination)
            .await;
        let source = self
            .delete_file(
                &snapshot,
                history.src_fileitem.as_ref(),
                delete_source,
                "源文件",
            )
            .await;
        let source_completed = source.status.completed();
        let all_completed = [&source, &destination]
            .iter()
            .all(|step| step.status == StepStatus::NotRequested || step.status.completed());
        if source_completed || all_completed {
            let mut tx = self.pool.begin().await?;
            if source_completed {
                for fullpath in source_download_uris(&snapshot, history.src_fileitem.as_ref()) {
                    download_history::mark_file_deleted(&mut tx, &fullpath).await?;
                }
            }
            if all_completed {
                transfer_history::delete_non_durable(&mut tx, history.id).await?;
            }
            tx.commit().await?;
        }
        if all_completed {
            self.retry
                .clear_transfer_failures(history.src.as_deref(), Some(&history.src_storage));
        }
        let message = if all_completed && delete_destination && kept.is_some() {
            if refused {
                "已删除整理记录，目标位置原有的文件已保留".to_owned()
            } else {
                "已删除整理记录，目标位置的文件属于其他整理记录，已保留".to_owned()
            }
        } else if all_completed {
            "已删除整理记录".to_owned()
        } else {
            [&source, &destination]
                .iter()
                .find(|step| step.status == StepStatus::Failed && !step.message.is_empty())
                .map_or_else(
                    || "整理记录已保留，部分文件处理失败".to_owned(),
                    |step| step.message.clone(),
                )
        };
        Ok(DeleteResult {
            download_file_deleted: source_completed
                .then(|| json!({ "src": history.src, "hash": history.download_hash })),
            source,
            destination,
            history: if all_completed { "deleted" } else { "retained" },
            message,
        })
    }

    /// 删除目标文件。没有生成目标的失败记录无需处理；`kept` 为保留目标的原因：因同名文件拒绝覆盖的失败记录，目标是
    /// 整理前就有的文件；被后来的整理覆盖过的记录，目标是另一条记录的文件。
    async fn delete_destination(
        &self,
        snapshot: &StorageSnapshot,
        history: &TransferHistoryRow,
        kept: Option<&str>,
        requested: bool,
    ) -> DeleteStep {
        if requested && let Some(reason) = kept {
            tracing::info!(
                "删除整理记录 #{}：{}，{reason}",
                history.id,
                history.dest.as_deref().unwrap_or_default()
            );
            return DeleteStep {
                status: StepStatus::AlreadyMissing,
                message: reason.to_owned(),
            };
        }
        if requested
            && history.dest_fileitem.is_none()
            && history.status == Some(false)
            && history.dest.as_deref().is_none_or(str::is_empty)
        {
            return DeleteStep {
                status: StepStatus::AlreadyMissing,
                message: "整理失败，未生成目标文件".into(),
            };
        }
        self.delete_file(
            snapshot,
            history.dest_fileitem.as_ref(),
            requested,
            "目标文件",
        )
        .await
    }

    async fn delete_file(
        &self,
        snapshot: &StorageSnapshot,
        value: Option<&Value>,
        requested: bool,
        label: &str,
    ) -> DeleteStep {
        if !requested {
            return DeleteStep::new(StepStatus::NotRequested);
        }
        let Some(Value::Object(payload)) = value else {
            return DeleteStep::failed(format!("{label}历史数据无效"));
        };
        let Some(item) = fileitem_from_payload(&bind_fileitem_payload(snapshot, payload)) else {
            return DeleteStep::failed(format!("{label}删除失败"));
        };
        match self.files.exists(&item).await {
            Ok(false) => return DeleteStep::new(StepStatus::AlreadyMissing),
            Ok(true) => {}
            Err(_) => return DeleteStep::failed(format!("{label}删除失败")),
        }
        match self.files.delete_media_file(&item).await {
            Ok(true) => DeleteStep::new(StepStatus::Deleted),
            Ok(false) => {
                DeleteStep::failed(format!("{} 删除失败", item.path_str().unwrap_or_default()))
            }
            Err(_) => DeleteStep::failed(format!("{label}删除失败")),
        }
    }

    /// `resolve_cleanup`：确认下载器任务已由用户清理，关闭历史中的清理失败状态。
    pub async fn resolve_cleanup(&self, history_id: i64) -> HistoryResult<MutationResult> {
        let mut tx = self.pool.begin().await?;
        let Some(history) = transfer_history::get_i64(&mut tx, history_id).await? else {
            return Ok(MutationResult::new(false, "整理记录不存在"));
        };
        match history.cleanup_status.as_deref() {
            Some("resolved") => return Ok(MutationResult::new(true, "下载器清理状态已确认")),
            Some("failed") => {}
            _ => {
                return Ok(MutationResult::new(
                    false,
                    "这条记录没有待确认的下载器清理失败",
                ));
            }
        }
        let update = crate::feedback::cleanup_update_fields("resolved", None);
        transfer_history::update_cleanup_status(&mut tx, history.id, &update).await?;
        tx.commit().await?;
        Ok(MutationResult::new(true, "已标记下载器任务为人工清理完成"))
    }

    /// `truncate`：单一事务清空没有持久任务回执的旧整理记录。
    pub async fn truncate(&self) -> HistoryResult<MutationResult> {
        let mut tx = self.pool.begin().await?;
        transfer_history::truncate_non_durable(&mut tx).await?;
        tx.commit().await?;
        Ok(MutationResult::new(
            true,
            "已清空旧整理记录，失败任务记录已保留",
        ))
    }
}

/// `_stage_source_deleted`：源文件快照在各兼容存储键下的下载文件 URI。
fn source_download_uris(snapshot: &StorageSnapshot, value: Option<&Value>) -> Vec<String> {
    let Some(Value::Object(payload)) = value else {
        return Vec::new();
    };
    let bound = bind_fileitem_payload(snapshot, payload);
    let storage = match bound.get("storage") {
        None => mp_storage::fileitem::LOCAL.to_owned(),
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(_) => return Vec::new(),
    };
    let Some(item) = fileitem_from_payload(&bound) else {
        return Vec::new();
    };
    let posix = mp_storage::pathutil::py_path(item.path_os())
        .to_string_lossy()
        .into_owned();
    snapshot
        .get_aliases(&storage)
        .iter()
        .map(|alias| mp_storage::fileitem::uri(Some(alias), Some(&posix)))
        .collect()
}
