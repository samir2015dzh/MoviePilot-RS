//! 冻结计划的执行（Python `app/modules/filemanager/transhandler.py::TransHandler.execute_transfer_plan`
//! 及其步骤化辅助函数）。
//!
//! 只消费冻结目标与有序叶操作：覆盖裁决、插件拦截、目录准备、目标落地、安全覆盖（暂存、备份、
//! 提升、清理）、跨存储移动源删除、旧版本清理与历史目标清理，每个外部操作都经 [`StepRunner`]
//! 持久化意图与证据。步骤意图与结果证据的 JSON 形状与 Python 相同，操作标识因此一致。
//!
//! 只接入本地存储：源或目标为其它存储时返回“不支持的存储类型”失败结果（与 Python 中没有对应
//! 存储模块时相同）。插件事件（`TransferIntercept`、`TransferOverwriteCheck`）按“无插件”处理：
//! 拦截步骤总是允许，覆盖检查没有插件意见。FUSE 挂载不做兼容判定（按普通文件系统严格核对身份）。

use std::ffi::OsStr;
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::LazyLock;

use mp_meta::{MetaInfo, ParseOptions, parse_metainfo_path};
use mp_storage::{FileItem, LocalStorage, StorageError, pathutil};
use serde_json::{Map, Value, json};

use crate::error::ExecError;
use crate::identity::overwrite_paths;
use crate::model::{Observation, ObservationState, StepResult};
use crate::plan::{PlanItem, PlanView};
use crate::runner::{RunError, RunResult, StepFailure, StepRunner};
use crate::transferinfo::{TransferInfo, fileitem_from_json, item_json, opt_item_json};

const LOCAL: &str = "local";
/// 覆盖时先把新文件写到暂存位置的步骤。
const STAGE_OVERWRITE: &str = "stage_overwrite_target";

/// 历史目标清理能力（Python `StorageChain.delete_media_file` 与只读确认）。
pub trait DestinationCleanup: Send + Sync {
    /// 删除历史目标及其空父目录；返回是否已清理。
    fn cleanup<'a>(
        &'a self,
        item: &'a FileItem,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>>;

    /// 只读确认历史目标是否已经不存在。
    fn observe<'a>(
        &'a self,
        item: &'a FileItem,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>>;
}

/// 执行环境。
pub struct HandlerEnv<'a> {
    /// 本地存储。
    pub storage: &'a LocalStorage,
    /// 文件名识别选项（旧版本清理与内容变体判断）。
    pub parse_options: &'a ParseOptions,
    /// 字幕扩展名（`RMT_SUBEXT`）。
    pub subtitle_exts: &'a [String],
    /// 音轨扩展名（`RMT_AUDIOEXT`）。
    pub audio_exts: &'a [String],
    /// 媒体扩展名（`RMT_MEDIAEXT`）。
    pub media_exts: &'a [String],
    /// 历史目标清理能力。
    pub cleanup: Option<&'a dyn DestinationCleanup>,
}

impl std::fmt::Debug for HandlerEnv<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandlerEnv").finish_non_exhaustive()
    }
}

/// 身份核对失败。
#[derive(Debug, Clone)]
enum IdentityError {
    /// `TransferExecutionConflictError`。
    Conflict(String),
    /// `StorageQueryError` 等无法确认的情形。
    Query(String),
}

impl IdentityError {
    fn message(&self) -> &str {
        match self {
            Self::Conflict(m) | Self::Query(m) => m,
        }
    }

    fn into_run(self) -> RunError {
        match self {
            Self::Conflict(m) => RunError::Exec(ExecError::conflict(m)),
            Self::Query(m) => RunError::Runtime(m),
        }
    }
}

impl From<IdentityError> for StepFailure {
    fn from(error: IdentityError) -> Self {
        Self::new(error.message())
    }
}

fn path_text(path: &Path) -> String {
    String::from_utf8_lossy(path.as_os_str().as_bytes()).into_owned()
}

fn item_path(item: &FileItem) -> String {
    item.path
        .as_ref()
        .map_or_else(|| "None".to_owned(), |p| p.to_string_lossy().into_owned())
}

fn posix(raw: &str) -> PathBuf {
    pathutil::py_path(OsStr::new(raw))
}

fn query_text(error: &StorageError) -> String {
    error.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Num {
    Int(i64),
    Float(f64),
}

#[allow(clippy::cast_precision_loss)]
fn num_eq(left: Num, right: Num) -> bool {
    match (left, right) {
        (Num::Int(a), Num::Int(b)) => a == b,
        (Num::Float(a), Num::Float(b)) => a == b,
        (Num::Int(a), Num::Float(b)) | (Num::Float(b), Num::Int(a)) => (a as f64) == b,
    }
}

fn truthy(text: Option<&String>) -> Option<&str> {
    text.map(String::as_str).filter(|s| !s.is_empty())
}

/// `__assert_file_identity`。
fn assert_file_identity(
    expected: &FileItem,
    current: Option<&FileItem>,
) -> Result<(), IdentityError> {
    let path = item_path(expected);
    let Some(current) = current else {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 已不可见，保留源文件和旧备份"
        )));
    };
    let (Some(expected_size), Some(current_size)) = (expected.size, current.size) else {
        return Err(IdentityError::Query(format!(
            "文件 {path} 缺少 size 身份凭据，需人工复核"
        )));
    };
    if expected_size != current_size {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 的 size 已变化，禁止清理"
        )));
    }
    if expected.kind != current.kind {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 的类型已变化，禁止清理"
        )));
    }
    if let Some(expected_id) = truthy(expected.fileid.as_ref()) {
        let Some(current_id) = truthy(current.fileid.as_ref()) else {
            return Err(IdentityError::Query(format!(
                "文件 {path} 缺少 fileid 身份凭据，需人工复核"
            )));
        };
        if expected_id != current_id {
            return Err(IdentityError::Conflict(format!(
                "文件 {path} 已被替换，禁止清理"
            )));
        }
    }
    if expected.storage.as_deref() == Some(LOCAL) {
        assert_local_file_version(expected, current)?;
    }
    Ok(())
}

/// `__assert_local_file_version`（不做 FUSE 兼容）。
fn assert_local_file_version(expected: &FileItem, current: &FileItem) -> Result<(), IdentityError> {
    let path = item_path(expected);
    let (expected_time, current_time) = if expected.modify_time_ns.is_some() {
        (
            expected.modify_time_ns.map(Num::Int),
            current.modify_time_ns.map(Num::Int),
        )
    } else {
        (
            expected.modify_time.map(Num::Float),
            current.modify_time.map(Num::Float),
        )
    };
    let (Some(expected_time), Some(current_time)) = (expected_time, current_time) else {
        return Err(IdentityError::Query(format!(
            "文件 {path} 缺少修改时间身份凭据，需人工复核"
        )));
    };
    if !num_eq(expected_time, current_time) {
        return Err(IdentityError::Conflict(format!(
            "文件 {path} 的修改时间已变化，禁止清理"
        )));
    }
    let Some(expected_change) = expected.change_time_ns else {
        return Ok(());
    };
    if expected.path != current.path {
        return Ok(());
    }
    let Some(current_change) = current.change_time_ns else {
        return Err(IdentityError::Query(format!(
            "文件 {path} 缺少状态时间身份凭据，需人工复核"
        )));
    };
    if expected_change == current_change {
        return Ok(());
    }
    Err(IdentityError::Conflict(format!(
        "文件 {path} 的状态时间已变化，禁止清理"
    )))
}

/// `__assert_storage_identity`（只有本地存储，按存储标识直接比较）。
fn assert_storage_identity(
    expected: &FileItem,
    current: Option<&FileItem>,
) -> Result<(), IdentityError> {
    if let Some(current) = current
        && (current.path != expected.path || current.storage != expected.storage)
    {
        return Err(IdentityError::Conflict(format!(
            "文件 {} 的存储身份已变化，禁止清理",
            item_path(expected)
        )));
    }
    Ok(())
}

/// `__inherit_shared_local_identity`。
fn inherit_shared_local_identity(
    expected: &FileItem,
    receipt: Option<&FileItem>,
) -> Result<FileItem, IdentityError> {
    let Some(receipt) = receipt else {
        return Ok(expected.clone());
    };
    if expected.storage.as_deref() != Some(LOCAL)
        || receipt.storage.as_deref() != Some(LOCAL)
        || truthy(expected.fileid.as_ref()).is_none()
        || expected.fileid != receipt.fileid
    {
        return Ok(expected.clone());
    }
    assert_file_identity(expected, Some(receipt))?;
    if expected.change_time_ns.is_some() && receipt.change_time_ns.is_none() {
        return Err(IdentityError::Query(format!(
            "文件 {} 缺少状态时间身份凭据，需人工复核",
            item_path(receipt)
        )));
    }
    let mut inherited = expected.clone();
    inherited.change_time_ns = receipt.change_time_ns;
    Ok(inherited)
}

fn result(pairs: Value) -> StepResult {
    StepResult::from_value(pairs)
}

fn observation(state: ObservationState, evidence: Value) -> Observation {
    Observation::new(state, evidence)
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `__restore_step_item`。
fn restore_step_item(result: &StepResult) -> Option<FileItem> {
    result
        .get("item")
        .filter(|v| v.is_object())
        .and_then(fileitem_from_json)
}

/// 删除或改名前对关联文件的只读核验（Python 中的 `before_delete`、`before_rename` 闭包）。
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // 只在单个步骤内短暂存在，装箱没有收益。
enum Guard {
    /// 跨存储移动删除源前核对已落地目标（`confirm_materialized_target`）。
    MaterializedTarget { item: FileItem, path: PathBuf },
    /// 备份前核对暂存与本地源（`confirm_staged_source`）。
    StagedSource {
        staged: FileItem,
        stage: PathBuf,
        source: FileItem,
    },
    /// 清理前核对提升后的新目标（`confirm_replacement`）。
    Replacement { item: FileItem, path: PathBuf },
}

/// 单次计划执行。
pub struct PlanExecutor<'a, 'r> {
    ops: Ops<'a>,
    runner: &'a mut StepRunner<'r>,
}

/// 只读取执行环境的存储操作与观察（可复制，供步骤闭包借用）。
#[derive(Clone, Copy)]
struct Ops<'a> {
    env: &'a HandlerEnv<'a>,
}

impl std::fmt::Debug for PlanExecutor<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanExecutor").finish_non_exhaustive()
    }
}

impl<'a, 'r> PlanExecutor<'a, 'r> {
    /// 构造。
    pub fn new(env: &'a HandlerEnv<'a>, runner: &'a mut StepRunner<'r>) -> Self {
        Self {
            ops: Ops { env },
            runner,
        }
    }

    /// `__execute_transfer_with_steps`。
    #[allow(clippy::too_many_lines)]
    async fn execute_transfer_with_steps(
        &mut self,
        source_payload: &Map<String, Value>,
        target_storage: &str,
        target_file: &Path,
        transfer_type: &str,
        keep_existing: bool,
        materialize_kind: &str,
    ) -> RunResult<(Option<FileItem>, String)> {
        let require_target_absent = materialize_kind == STAGE_OVERWRITE;
        let Some(fileitem) = fileitem_from_json(&Value::Object(source_payload.clone())) else {
            return Err(RunError::Runtime("整理计划源文件快照无效".into()));
        };
        if !fileitem.has_path() {
            return Ok((None, "源文件项缺少路径".into()));
        }
        let cross_storage_move =
            transfer_type == "move" && fileitem.storage.as_deref() != Some(target_storage);
        let materialize_type = if cross_storage_move {
            "copy"
        } else {
            transfer_type
        };
        let target_text = path_text(target_file);
        let intent = obj(json!({
            "source": Value::Object(source_payload.clone()),
            "target_storage": target_storage,
            "target_path": target_text,
            "transfer_type": materialize_type,
        }));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            let query = |e: StorageError| StepFailure::new(query_text(&e));
            if require_target_absent && this.strict(target_file).await.map_err(query)?.is_some() {
                return Err(StepFailure::new(format!(
                    "暂存目标已存在，需确认上次整理结果：{target_text}"
                )));
            }
            if require_target_absent && fileitem.storage.as_deref() == Some(LOCAL) {
                let current = this.strict(fileitem.as_path()).await.map_err(query)?;
                assert_file_identity(&fileitem, current.as_ref())?;
            }
            let (new_item, error) = this
                .transfer_command(
                    &fileitem,
                    target_storage,
                    target_file,
                    materialize_type,
                    keep_existing || require_target_absent,
                )
                .await;
            let Some(mut new_item) = new_item else {
                if this.env.storage.stops().take_aborted(fileitem.path_os()) {
                    return Err(StepFailure {
                        cancelled: true,
                        ..StepFailure::new(format!("{} 已由用户停止整理", item_path(&fileitem)))
                    });
                }
                return Err(StepFailure::new(if error.is_empty() {
                    format!("{} 整理失败", item_path(&fileitem))
                } else {
                    error
                }));
            };
            if require_target_absent {
                let staged = this.strict(target_file).await.map_err(query)?;
                match staged {
                    Some(staged) if fileitem.size.is_some() && staged.size == fileitem.size => {
                        new_item = staged;
                    }
                    _ => {
                        return Err(StepFailure::new(format!(
                            "暂存目标 {target_text} 大小无法确认，保留旧目标"
                        )));
                    }
                }
            }
            Ok(result(
                json!({"item": item_json(&new_item), "message": error}),
            ))
        };
        let observe = async || {
            this.observe_transfer_operation(
                &fileitem,
                target_storage,
                target_file,
                materialize_type,
            )
            .await
        };
        // 借用规则：先在独立作用域内构造闭包需要的只读引用，再交给 runner。
        let materialized = run_step(
            self.runner,
            "transfer",
            materialize_kind,
            intent,
            execute,
            observe,
        )
        .await?;
        let Some(new_item) = restore_step_item(&materialized) else {
            return Ok((None, "整理步骤成功证据缺少目标文件".into()));
        };
        let message = match materialized.get("message") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        };
        if !cross_storage_move {
            return Ok((Some(new_item), message));
        }
        let guard = Guard::MaterializedTarget {
            item: new_item.clone(),
            path: target_file.to_path_buf(),
        };
        let source_path = fileitem.as_path().to_path_buf();
        let intent = obj(json!({
            "source": Value::Object(source_payload.clone()),
            "target_storage": target_storage,
            "target_path": path_text(target_file),
        }));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            this.check_guard(Some(&guard)).await?;
            let current = this
                .strict(&source_path)
                .await
                .map_err(|e| StepFailure::new(query_text(&e)))?;
            assert_storage_identity(&fileitem, current.as_ref())?;
            if let Some(current) = &current {
                assert_file_identity(&fileitem, Some(current))?;
                this.ensure_written(target_file).await?;
                if !this.env.storage.delete(current).await {
                    return Err(StepFailure::new(format!(
                        "{} 源文件删除失败",
                        item_path(&fileitem)
                    )));
                }
            }
            Ok(result(
                json!({"source_path": item_path(&fileitem), "deleted": true}),
            ))
        };
        let observe = async || {
            this.observe_safe_delete(&source_path, Some(&fileitem), Some(&guard), None)
                .await
        };
        run_step(
            self.runner,
            "transfer",
            "delete_move_source",
            intent,
            execute,
            observe,
        )
        .await?;
        Ok((Some(new_item), message))
    }

    /// `__rename_with_step`。
    #[allow(clippy::too_many_arguments)]
    async fn rename_with_step(
        &mut self,
        storage: &str,
        source: &Path,
        target: &Path,
        kind: &str,
        expected_source: Option<&FileItem>,
        allow_missing_source: bool,
        guard: Option<&Guard>,
    ) -> RunResult<Option<FileItem>> {
        let intent = obj(json!({
            "storage": storage,
            "source_path": path_text(source),
            "target_path": path_text(target),
        }));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            let query = |e: StorageError| StepFailure::new(query_text(&e));
            let source_item = this.strict(source).await.map_err(query)?;
            let target_item = this.strict(target).await.map_err(query)?;
            if allow_missing_source && source_item.is_none() && target_item.is_none() {
                return Ok(result(json!({"item": null, "skipped": true})));
            }
            let (Some(source_item), None) = (source_item, target_item) else {
                return Err(StepFailure::new(format!(
                    "重命名路径状态冲突：{} -> {}",
                    path_text(source),
                    path_text(target)
                )));
            };
            if let Some(expected) = expected_source {
                assert_file_identity(expected, Some(&source_item))?;
            }
            this.check_guard(guard).await?;
            if !this
                .env
                .storage
                .rename(&source_item, &pathutil::name(target.as_os_str()))
                .await
            {
                return Err(StepFailure::new(format!(
                    "【{storage}】{} 重命名失败",
                    path_text(source)
                )));
            }
            let Some(target_item) = this.strict(target).await.map_err(query)? else {
                return Err(StepFailure::new(format!(
                    "【{storage}】{} 重命名后不可见",
                    path_text(target)
                )));
            };
            if let Some(expected) = expected_source {
                assert_file_identity(expected, Some(&target_item))?;
            }
            Ok(result(json!({"item": item_json(&target_item)})))
        };
        let observe = async || {
            this.observe_rename(source, target, expected_source, guard)
                .await
        };
        let renamed = run_step(self.runner, "transfer", kind, intent, execute, observe).await?;
        let item = restore_step_item(&renamed);
        if item.is_none()
            && !(allow_missing_source && renamed.get("skipped") == Some(&Value::Bool(true)))
        {
            return Err(RunError::Runtime("重命名成功证据缺少目标文件".into()));
        }
        Ok(item)
    }

    /// `__delete_target_with_step`。
    #[allow(clippy::too_many_arguments)]
    async fn delete_target_with_step(
        &mut self,
        target_storage: &str,
        target_file: &Path,
        kind: &str,
        guard: Option<&Guard>,
        frozen_item: Option<&FileItem>,
        retained_item: Option<&FileItem>,
    ) -> RunResult<Option<FileItem>> {
        let intent = obj(json!({"storage": target_storage, "path": path_text(target_file)}));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            let query = |e: StorageError| StepFailure::new(query_text(&e));
            this.check_guard(guard).await?;
            let current = this.strict(target_file).await.map_err(query)?;
            if let (Some(current), Some(frozen)) = (&current, frozen_item) {
                assert_file_identity(frozen, Some(current))?;
            }
            if let Some(retained) = retained_item {
                let now = this.strict(retained.as_path()).await.map_err(query)?;
                assert_file_identity(retained, now.as_ref())?;
            }
            if let Some(Guard::Replacement { path, .. }) = guard {
                this.ensure_written(path).await?;
            }
            if let Some(current) = &current
                && !this.env.storage.delete(current).await
            {
                return Err(StepFailure::new(format!(
                    "【{target_storage}】{} 删除失败",
                    path_text(target_file)
                )));
            }
            let mut payload = Map::new();
            payload.insert("deleted".into(), Value::Bool(true));
            if let Some(retained_item) = retained_item {
                let retained = this.strict(retained_item.as_path()).await.map_err(query)?;
                assert_file_identity(current.as_ref().unwrap_or(retained_item), retained.as_ref())?;
                payload.insert("item".into(), opt_item_json(retained.as_ref()));
            }
            Ok(StepResult::new(payload))
        };
        let observe = async || {
            this.observe_safe_delete(target_file, frozen_item, guard, retained_item)
                .await
        };
        let deleted = run_step(self.runner, "cleanup", kind, intent, execute, observe).await?;
        Ok(restore_step_item(&deleted))
    }

    /// `__replace_target_with_steps`。
    #[allow(clippy::too_many_lines)]
    async fn replace_target_with_steps(
        &mut self,
        source_payload: &Map<String, Value>,
        target_storage: &str,
        target_file: &Path,
        transfer_type: &str,
    ) -> RunResult<(Option<FileItem>, String)> {
        let source_path = source_payload
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if source_payload.get("storage").and_then(Value::as_str) == Some(target_storage)
            && posix(source_path) == target_file
        {
            return Ok((None, "源文件和目标文件相同，已跳过覆盖以保留原文件".into()));
        }
        let (stage_text, backup_text) = overwrite_paths(
            &Value::Object(source_payload.clone()),
            target_storage,
            &path_text(target_file),
            transfer_type,
        )?;
        let (stage, backup) = (posix(&stage_text), posix(&backup_text));
        let materialize_type = if transfer_type == "move" {
            "copy"
        } else {
            transfer_type
        };
        let (new_item, message) = self
            .execute_transfer_with_steps(
                source_payload,
                target_storage,
                &stage,
                materialize_type,
                true,
                STAGE_OVERWRITE,
            )
            .await?;
        let Some(mut new_item) = new_item else {
            return Ok((None, message));
        };
        let staged_item = new_item.clone();
        let frozen_source = fileitem_from_json(&Value::Object(source_payload.clone()))
            .ok_or_else(|| RunError::Runtime("整理计划源文件快照无效".into()))?;
        let mut source_identity = inherit_shared_local_identity(&frozen_source, Some(&new_item))
            .map_err(IdentityError::into_run)?;
        let staged_guard = Guard::StagedSource {
            staged: staged_item,
            stage: stage.clone(),
            source: source_identity.clone(),
        };
        let mut backup_item = self
            .rename_with_step(
                target_storage,
                target_file,
                &backup,
                "backup_overwrite_target",
                None,
                true,
                Some(&staged_guard),
            )
            .await?;
        new_item = inherit_shared_local_identity(&new_item, backup_item.as_ref())
            .map_err(IdentityError::into_run)?;
        source_identity = inherit_shared_local_identity(&source_identity, backup_item.as_ref())
            .map_err(IdentityError::into_run)?;
        let promoted = self
            .rename_with_step(
                target_storage,
                &stage,
                target_file,
                "promote_overwrite_target",
                Some(&new_item),
                false,
                None,
            )
            .await?
            .ok_or_else(|| RunError::Runtime("重命名成功证据缺少目标文件".into()))?;
        new_item = promoted;
        source_identity = inherit_shared_local_identity(&source_identity, Some(&new_item))
            .map_err(IdentityError::into_run)?;
        if let Some(backup) = &backup_item {
            backup_item = Some(
                inherit_shared_local_identity(backup, Some(&new_item))
                    .map_err(IdentityError::into_run)?,
            );
        }
        let replacement = Guard::Replacement {
            item: new_item.clone(),
            path: target_file.to_path_buf(),
        };
        if transfer_type == "move" {
            let retained = backup_item.clone().filter(|backup| {
                source_identity.storage.as_deref() == Some(LOCAL)
                    && backup.storage.as_deref() == Some(LOCAL)
                    && truthy(source_identity.fileid.as_ref()).is_some()
                    && source_identity.fileid == backup.fileid
            });
            let source_storage = source_payload.get("storage").map_or_else(
                || "None".into(),
                |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned),
            );
            let refreshed = self
                .delete_target_with_step(
                    &source_storage,
                    &posix(source_path),
                    "delete_overwrite_source",
                    Some(&replacement),
                    Some(&source_identity),
                    retained.as_ref(),
                )
                .await?;
            if refreshed.is_some() {
                backup_item = refreshed;
            }
        }
        self.delete_target_with_step(
            target_storage,
            &backup,
            "delete_overwrite_backup",
            Some(&replacement),
            backup_item.as_ref(),
            None,
        )
        .await?;
        Ok((Some(new_item), message))
    }

    /// `__ensure_directory_with_step`。
    async fn ensure_directory_with_step(
        &mut self,
        target_storage: &str,
        path: &Path,
    ) -> RunResult<Option<FileItem>> {
        let intent = obj(json!({"storage": target_storage, "path": path_text(path)}));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            match this.env.storage.get_folder(path).await {
                Ok(directory) => Ok(result(json!({"item": item_json(&directory)}))),
                Err(error) => Err(StepFailure::new(format!(
                    "目标目录 {} 获取失败：{}",
                    path_text(path),
                    query_text(&error)
                ))),
            }
        };
        let observe = async || this.observe_item_presence(path, true).await;
        let done = run_step(
            self.runner,
            "prepare",
            "ensure_target_directory",
            intent,
            execute,
            observe,
        )
        .await?;
        Ok(restore_step_item(&done))
    }

    /// `__cleanup_with_step`。
    async fn cleanup_with_step(
        &mut self,
        cleanup_item: Option<&FileItem>,
        source_path: &str,
    ) -> RunResult<()> {
        let (Some(item), Some(cleanup)) = (cleanup_item, self.ops.env.cleanup) else {
            return Ok(());
        };
        let intent = obj(json!({"source_path": source_path}));
        let execute = async || -> Result<StepResult, StepFailure> {
            match cleanup.cleanup(item).await {
                Ok(true) => Ok(result(json!({"cleaned": true}))),
                Ok(false) => Err(StepFailure::new(format!(
                    "{} 删除失败，整理计划保留待重试",
                    item_path(item)
                ))),
                Err(message) => Err(StepFailure::new(message)),
            }
        };
        let observe = async || match cleanup.observe(item).await {
            Ok(cleaned) => observation(
                if cleaned {
                    ObservationState::Applied
                } else {
                    ObservationState::NotApplied
                },
                json!({"cleaned": cleaned}),
            ),
            Err(message) => observation(ObservationState::Unknown, json!({"query_error": message})),
        };
        run_step(
            self.runner,
            "prepare",
            "cleanup_previous_destination",
            intent,
            execute,
            observe,
        )
        .await?;
        Ok(())
    }

    /// `__resolve_overwrite_with_step`。
    #[allow(clippy::too_many_arguments)]
    async fn resolve_overwrite_with_step(
        &mut self,
        fileitem: &FileItem,
        source_payload: &Map<String, Value>,
        source_variant: Option<&str>,
        target_storage: &str,
        target_file: &Path,
        transfer_type: &str,
        overwrite_mode: Option<&str>,
        need_notify: bool,
    ) -> RunResult<(bool, bool, Option<TransferInfo>)> {
        let intent = obj(json!({
            "source": Value::Object(source_payload.clone()),
            "target_storage": target_storage,
            "target_path": path_text(target_file),
            "transfer_type": transfer_type,
            "overwrite_mode": overwrite_mode,
            "need_notify": need_notify,
        }));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            let (over_flag, delete_versions, failure) = this
                .resolve_overwrite(
                    fileitem,
                    source_variant,
                    target_file,
                    transfer_type,
                    overwrite_mode,
                    need_notify,
                )
                .await;
            Ok(result(json!({
                "over_flag": over_flag,
                "delete_versions": delete_versions,
                "failure": failure.map_or(Value::Null, |f| f.to_json()),
            })))
        };
        let observe = async || {
            observation(
                ObservationState::NotApplied,
                json!({"reason": "read-only overwrite decision may be repeated"}),
            )
        };
        let decided = run_step(
            self.runner,
            "decision",
            "resolve_overwrite",
            intent,
            execute,
            observe,
        )
        .await?;
        let flag = |key: &str| crate::identity::py_truthy(decided.get(key));
        let failure = decided
            .get("failure")
            .filter(|v| v.is_object())
            .and_then(TransferInfo::from_json);
        Ok((flag("over_flag"), flag("delete_versions"), failure))
    }

    /// `__resolve_leaf_overwrite_with_step`。
    async fn resolve_leaf_overwrite_with_step(
        &mut self,
        item: &PlanItem,
        source_variant: Option<&str>,
        transfer_type: &str,
        overwrite_mode: Option<&str>,
        need_notify: bool,
    ) -> RunResult<(bool, Option<TransferInfo>)> {
        let leaf = fileitem_from_json(&Value::Object(item.source_fileitem.clone()))
            .ok_or_else(|| RunError::Runtime("整理计划源文件快照无效".into()))?;
        let target_file = posix(&item.target_path);
        let intent = obj(json!({
            "source": Value::Object(item.source_fileitem.clone()),
            "target_storage": item.target_storage,
            "target_path": item.target_path,
            "transfer_type": transfer_type,
        }));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            let (over_flag, _, failure) = this
                .resolve_overwrite(
                    &leaf,
                    source_variant,
                    &target_file,
                    transfer_type,
                    overwrite_mode,
                    need_notify,
                )
                .await;
            Ok(result(json!({
                "over_flag": over_flag,
                "policy_checked": true,
                "failure": failure.map_or(Value::Null, |f| f.to_json()),
            })))
        };
        let observe = async || {
            observation(
                ObservationState::NotApplied,
                json!({"reason": "read-only leaf decision may be repeated"}),
            )
        };
        let decided = run_step(
            self.runner,
            "decision",
            "resolve_leaf_overwrite",
            intent,
            execute,
            observe,
        )
        .await?;
        let over_flag = decided.get("over_flag") == Some(&Value::Bool(true));
        if over_flag
            && overwrite_mode == Some("never")
            && decided.get("policy_checked") != Some(&Value::Bool(true))
        {
            return Ok((
                false,
                Some(TransferInfo {
                    overwrite_skipped: Some(true),
                    fail_list: Some(Vec::new()),
                    ..TransferInfo::failure(
                        "旧目录覆盖裁决未校验不覆盖策略，保留源文件和目标，需人工复核",
                        &leaf,
                        transfer_type,
                        need_notify,
                    )
                }),
            ));
        }
        let failure = decided
            .get("failure")
            .filter(|v| v.is_object())
            .and_then(TransferInfo::from_json);
        Ok((over_flag, failure))
    }

    /// `__intercept_with_step`（没有插件时总是允许）。
    async fn intercept_with_step(
        &mut self,
        payload: Map<String, Value>,
    ) -> RunResult<(bool, String)> {
        let execute = async || -> Result<StepResult, StepFailure> {
            Ok(result(json!({"allowed": true, "reason": ""})))
        };
        let observe = async || {
            observation(
                ObservationState::Unknown,
                json!({"reason": "plugin intercept has no stable invocation receipt"}),
            )
        };
        let decided = run_step(
            self.runner,
            "decision",
            "plugin_transfer_intercept",
            payload,
            execute,
            observe,
        )
        .await?;
        let reason = match decided.get("reason") {
            Some(Value::String(text)) => text.clone(),
            None | Some(Value::Null) => String::new(),
            Some(other) => other.to_string(),
        };
        Ok((crate::identity::py_truthy(decided.get("allowed")), reason))
    }

    /// `__execute_planned_transfer`。
    async fn execute_planned_transfer(
        &mut self,
        source_payload: &Map<String, Value>,
        target_storage: &str,
        target_file: &Path,
        transfer_type: &str,
        over_flag: bool,
        keep_existing: bool,
    ) -> RunResult<(Option<FileItem>, String)> {
        if over_flag {
            return self
                .replace_target_with_steps(
                    source_payload,
                    target_storage,
                    target_file,
                    transfer_type,
                )
                .await;
        }
        self.execute_transfer_with_steps(
            source_payload,
            target_storage,
            target_file,
            transfer_type,
            keep_existing,
            "materialize_target",
        )
        .await
    }

    /// `__delete_version_files_with_steps`。
    async fn delete_version_files_with_steps(
        &mut self,
        target_storage: &str,
        path: &Path,
        source_variant: Option<&str>,
    ) -> RunResult<()> {
        let intent = obj(json!({"storage": target_storage, "path": path_text(path)}));
        let this = self.ops;
        let execute = async || -> Result<StepResult, StepFailure> {
            let candidates = this.find_version_files(path, source_variant).await?;
            Ok(result(
                json!({"items": candidates.iter().map(item_json).collect::<Vec<_>>()}),
            ))
        };
        let observe = async || {
            observation(
                ObservationState::NotApplied,
                json!({"reason": "read-only discovery may be repeated"}),
            )
        };
        let discovery = run_step(
            self.runner,
            "prepare",
            "discover_version_targets",
            intent,
            execute,
            observe,
        )
        .await?;
        let Some(Value::Array(raw_items)) = discovery.get("items").cloned() else {
            return Err(RunError::Runtime("版本删除候选检查点格式无效".into()));
        };
        for raw in raw_items {
            let candidate = fileitem_from_json(&raw)
                .ok_or_else(|| RunError::Runtime("版本删除候选检查点格式无效".into()))?;
            let candidate_path = candidate.as_path().to_path_buf();
            let intent = obj(json!({"storage": target_storage, "item": item_json(&candidate)}));
            let this = self.ops;
            let execute = async || -> Result<StepResult, StepFailure> {
                let current = this
                    .strict(&candidate_path)
                    .await
                    .map_err(|e| StepFailure::new(query_text(&e)))?;
                if let Some(current) = current
                    && !this.env.storage.delete(&current).await
                {
                    return Err(StepFailure::new(format!(
                        "版本文件 {} 删除失败",
                        item_path(&candidate)
                    )));
                }
                Ok(result(
                    json!({"path": item_path(&candidate), "deleted": true}),
                ))
            };
            let observe = async || this.observe_item_presence(&candidate_path, false).await;
            run_step(
                self.runner,
                "prepare",
                "delete_version_target",
                intent,
                execute,
                observe,
            )
            .await?;
        }
        Ok(())
    }

    /// `execute_transfer_plan`：只消费冻结目标和有序操作。
    #[allow(clippy::too_many_lines)]
    pub async fn execute(
        &mut self,
        plan: &PlanView,
        source_variant: Option<&str>,
    ) -> RunResult<TransferInfo> {
        if let Some(frozen) = frozen_result(plan)? {
            return Ok(frozen);
        }
        let frozen_source = plan.source_fileitem().clone();
        let mut fileitem = fileitem_from_json(&Value::Object(frozen_source.clone()))
            .ok_or_else(|| RunError::Runtime("整理计划源文件快照无效".into()))?;
        let target_storage = plan.target_storage.as_str();
        let target_path = posix(&plan.final_target_path);
        let transfer_type = plan.resolved_transfer_type.as_str();
        let need_notify = plan.need_notify;
        let source_storage = fileitem.storage.clone().unwrap_or_else(|| LOCAL.into());
        for storage in [source_storage.as_str(), target_storage] {
            if storage != LOCAL {
                return Ok(TransferInfo {
                    fail_list: Some(vec![fileitem.path_os().to_string_lossy().into_owned()]),
                    ..TransferInfo::failure(
                        format!("不支持的存储类型：{storage}"),
                        &fileitem,
                        transfer_type,
                        need_notify,
                    )
                });
            }
        }
        // 裁决与落地之间可能隔着重试或别的任务：裁决时没有的目标，落地时出现了也不能覆盖。
        // 没有设置覆盖方式的旧目录仍按原来的做法直接替换。
        let keep_existing = matches!(
            plan.overwrite_mode.as_deref(),
            Some("always" | "latest" | "never" | "size")
        );
        let cleanup_item = Self::cleanup_item(plan);
        let source_path = item_path(&fileitem);
        let mut info = TransferInfo::default();
        if fileitem.is_dir() {
            let stream = pathutil::join(fileitem.path_os(), "BDMV/STREAM");
            let sizes: Vec<i64> = plan
                .items
                .iter()
                .filter(|item| {
                    let path = item
                        .source_fileitem
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    pathutil::parent(OsStr::new(path)) == stream
                })
                .map(|item| {
                    fileitem_from_json(&Value::Object(item.source_fileitem.clone()))
                        .and_then(|f| f.size)
                        .unwrap_or(0)
                })
                .collect();
            if !sizes.is_empty() {
                fileitem.size = Some(sizes.iter().sum());
            }
            let (allowed, reason) = self
                .intercept_with_step(obj(json!({
                    "source": Value::Object(frozen_source.clone()),
                    "target_storage": target_storage,
                    "target_path": path_text(&target_path),
                    "transfer_type": transfer_type,
                })))
                .await?;
            if !allowed {
                return Ok(TransferInfo {
                    fail_list: Some(Vec::new()),
                    ..TransferInfo::failure(reason, &fileitem, transfer_type, need_notify)
                });
            }
            let Some(target_diritem) = self
                .ensure_directory_with_step(target_storage, &target_path)
                .await?
            else {
                return Ok(TransferInfo {
                    fail_list: Some(Vec::new()),
                    ..TransferInfo::failure(
                        format!("获取目标目录失败：{}", path_text(&target_path)),
                        &fileitem,
                        transfer_type,
                        need_notify,
                    )
                });
            };
            let planned_source = fileitem_from_json(&Value::Object(frozen_source.clone()))
                .ok_or_else(|| RunError::Runtime("整理计划源文件快照无效".into()))?;
            for item in &plan.items {
                if item.action != "transfer" || item.target_storage != plan.target_storage {
                    return Ok(TransferInfo {
                        fail_list: Some(Vec::new()),
                        ..TransferInfo::failure(
                            "整理计划包含不支持的操作或目标存储",
                            &planned_source,
                            transfer_type,
                            need_notify,
                        )
                    });
                }
                let (over_flag, failure) = self
                    .resolve_leaf_overwrite_with_step(
                        item,
                        source_variant,
                        transfer_type,
                        plan.overwrite_mode.as_deref(),
                        need_notify,
                    )
                    .await?;
                if let Some(failure) = failure {
                    return Ok(failure);
                }
                let (new_item, error) = self
                    .execute_planned_transfer(
                        &item.source_fileitem,
                        &item.target_storage,
                        &posix(&item.target_path),
                        transfer_type,
                        over_flag,
                        keep_existing,
                    )
                    .await?;
                let Some(new_item) = new_item else {
                    return Ok(TransferInfo {
                        fail_list: Some(Vec::new()),
                        ..TransferInfo::failure(error, &planned_source, transfer_type, need_notify)
                    });
                };
                let leaf_size = fileitem_from_json(&Value::Object(item.source_fileitem.clone()))
                    .and_then(|f| f.size)
                    .or(new_item.size)
                    .unwrap_or(0);
                push_result(
                    &mut info,
                    item.source_fileitem.get("path").map(json_text_or_none),
                    Some(item_path(&new_item)),
                    leaf_size,
                );
            }
            self.cleanup_with_step(cleanup_item.as_ref(), &source_path)
                .await?;
            info.success = true;
            info.fileitem = Some(fileitem);
            info.target_item = Some(target_diritem.clone());
            info.target_diritem = Some(target_diritem);
            info.need_scrape = Some(plan.need_scrape);
            info.need_notify = Some(need_notify);
            info.transfer_type = Some(transfer_type.to_owned());
            return Ok(info);
        }
        if plan.items.len() != 1 {
            return Ok(TransferInfo::failure(
                "单文件整理计划必须且只能包含一个操作",
                &fileitem,
                transfer_type,
                need_notify,
            ));
        }
        let item = &plan.items[0];
        if item.action != "transfer"
            || item.target_storage != plan.target_storage
            || item.target_path != plan.final_target_path
        {
            return Ok(TransferInfo::failure(
                "单文件整理计划与冻结目标不一致",
                &fileitem,
                transfer_type,
                need_notify,
            ));
        }
        let target_file = posix(&item.target_path);
        let (over_flag, delete_versions, failure) = self
            .resolve_overwrite_with_step(
                &fileitem,
                &frozen_source,
                source_variant,
                target_storage,
                &target_file,
                transfer_type,
                plan.overwrite_mode.as_deref(),
                need_notify,
            )
            .await?;
        if let Some(failure) = failure {
            return Ok(failure);
        }
        let (allowed, reason) = self
            .intercept_with_step(obj(json!({
                "source": Value::Object(frozen_source.clone()),
                "target_storage": target_storage,
                "target_path": path_text(&target_file),
                "transfer_type": transfer_type,
                "over_flag": over_flag,
            })))
            .await?;
        if !allowed {
            return Ok(TransferInfo::failure(
                reason,
                &fileitem,
                transfer_type,
                need_notify,
            ));
        }
        let parent = pathutil::parent(target_file.as_os_str());
        let Some(target_diritem) = self
            .ensure_directory_with_step(target_storage, &parent)
            .await?
        else {
            return Ok(TransferInfo::failure(
                format!("目标目录 {} 获取失败", path_text(&parent)),
                &fileitem,
                transfer_type,
                need_notify,
            ));
        };
        let (new_item, error) = self
            .execute_planned_transfer(
                &frozen_source,
                target_storage,
                &target_file,
                transfer_type,
                over_flag,
                keep_existing,
            )
            .await?;
        let Some(new_item) = new_item else {
            let message = if error.is_empty() {
                format!("{source_path} 整理后未获取到目标文件信息")
            } else {
                error
            };
            return Ok(TransferInfo::failure(
                message,
                &fileitem,
                transfer_type,
                need_notify,
            ));
        };
        push_result(
            &mut info,
            Some(source_path.clone()),
            Some(item_path(&new_item)),
            fileitem.size.unwrap_or(0),
        );
        if delete_versions {
            self.delete_version_files_with_steps(target_storage, &target_file, source_variant)
                .await?;
        }
        self.cleanup_with_step(cleanup_item.as_ref(), &source_path)
            .await?;
        info.success = true;
        info.fileitem = Some(fileitem);
        info.target_item = Some(new_item);
        info.target_diritem = Some(target_diritem);
        info.need_scrape = Some(plan.need_scrape);
        info.transfer_type = Some(transfer_type.to_owned());
        info.need_notify = Some(need_notify);
        Ok(info)
    }

    /// `FileManagerModule.execute_transfer_plan` 的历史目标清理项（与新目标重叠时不清理）。
    fn cleanup_item(plan: &PlanView) -> Option<FileItem> {
        if plan.preview || plan.pre_execution_cleanup_completed {
            return None;
        }
        let payload = plan
            .planning_input
            .get("options")
            .and_then(|o| o.get("cleanup_dest_fileitem"))
            .filter(|v| v.is_object())?;
        let item = fileitem_from_json(payload)?;
        if cleanup_overlaps(plan, &item) {
            return None;
        }
        Some(item)
    }
}

impl Ops<'_> {
    async fn strict(&self, path: &Path) -> Result<Option<FileItem>, StorageError> {
        self.env.storage.get_item_strict(path).await
    }

    /// 删除源文件或旧目标之前，先确认新目标已经写到磁盘，否则此时断电两份都没了。
    async fn ensure_written(&self, target: &Path) -> Result<(), StepFailure> {
        self.env
            .storage
            .ensure_written(target)
            .await
            .map_err(|error| {
                StepFailure::new(format!(
                    "无法确认 {} 已写入磁盘，保留源文件：{error}",
                    path_text(target)
                ))
            })
    }

    async fn check_guard(&self, guard: Option<&Guard>) -> Result<(), IdentityError> {
        let query = |e: StorageError| IdentityError::Query(query_text(&e));
        match guard {
            None => Ok(()),
            Some(Guard::MaterializedTarget { item, path }) => {
                let current = self.strict(path).await.map_err(query)?;
                assert_storage_identity(item, current.as_ref())?;
                assert_file_identity(item, current.as_ref())
            }
            Some(Guard::StagedSource {
                staged,
                stage,
                source,
            }) => {
                let current = self.strict(stage).await.map_err(query)?;
                assert_file_identity(staged, current.as_ref())?;
                if source.storage.as_deref() == Some(LOCAL) {
                    let current = self.strict(source.as_path()).await.map_err(query)?;
                    assert_file_identity(source, current.as_ref())?;
                }
                Ok(())
            }
            Some(Guard::Replacement { item, path }) => {
                let current = self.strict(path).await.map_err(query)?;
                assert_file_identity(item, current.as_ref())
            }
        }
    }

    /// `__observe_item_presence`。
    async fn observe_item_presence(&self, path: &Path, applied_when_present: bool) -> Observation {
        match self.strict(path).await {
            Err(error) => observation(
                ObservationState::Unknown,
                json!({"path": path_text(path), "query_error": query_text(&error)}),
            ),
            Ok(item) => {
                let exists = item.is_some();
                let applied = if applied_when_present {
                    exists
                } else {
                    !exists
                };
                observation(
                    if applied {
                        ObservationState::Applied
                    } else {
                        ObservationState::NotApplied
                    },
                    json!({"path": path_text(path), "exists": exists, "item": opt_item_json(item.as_ref())}),
                )
            }
        }
    }

    /// `__observe_safe_delete`。
    async fn observe_safe_delete(
        &self,
        path: &Path,
        frozen: Option<&FileItem>,
        guard: Option<&Guard>,
        retained_item: Option<&FileItem>,
    ) -> Observation {
        let probe = async {
            let query = |e: StorageError| IdentityError::Query(query_text(&e));
            let current = self.strict(path).await.map_err(query)?;
            let mut retained = None;
            if let Some(retained_item) = retained_item {
                retained = self.strict(retained_item.as_path()).await.map_err(query)?;
                assert_file_identity(retained_item, retained.as_ref())?;
            }
            let state = if current.is_none() {
                ObservationState::Applied
            } else {
                self.check_guard(guard).await?;
                if let Some(frozen) = frozen {
                    assert_file_identity(frozen, current.as_ref())?;
                }
                ObservationState::NotApplied
            };
            Ok::<_, IdentityError>((state, current.is_none(), retained))
        };
        match probe.await {
            Ok((state, deleted, retained)) => observation(
                state,
                json!({"path": path_text(path), "deleted": deleted, "item": opt_item_json(retained.as_ref())}),
            ),
            Err(IdentityError::Conflict(message)) => observation(
                ObservationState::Conflict,
                json!({"identity_error": message}),
            ),
            Err(IdentityError::Query(message)) => {
                observation(ObservationState::Unknown, json!({"query_error": message}))
            }
        }
    }

    /// `__observe_transfer_operation`（只有本地存储组合）。
    async fn observe_transfer_operation(
        &self,
        fileitem: &FileItem,
        target_storage: &str,
        target_file: &Path,
        transfer_type: &str,
    ) -> Observation {
        if !fileitem.has_path() {
            return observation(
                ObservationState::Unknown,
                json!({"reason": "源文件项缺少路径"}),
            );
        }
        let (source_item, target_item) = match (
            self.strict(fileitem.as_path()).await,
            self.strict(target_file).await,
        ) {
            (Ok(source), Ok(target)) => (source, target),
            (Err(error), _) | (_, Err(error)) => {
                return observation(
                    ObservationState::Unknown,
                    json!({"query_error": query_text(&error)}),
                );
            }
        };
        let source_exists = source_item.is_some();
        let target_exists = target_item.is_some();
        let evidence = json!({
            "source_exists": source_exists,
            "target_exists": target_exists,
            "item": opt_item_json(target_item.as_ref()),
        });
        if transfer_type == "move" {
            let state = match (source_exists, target_exists) {
                (false, true) => ObservationState::Applied,
                (true, false) => ObservationState::NotApplied,
                _ => ObservationState::Conflict,
            };
            return observation(state, evidence);
        }
        if !target_exists {
            return observation(ObservationState::NotApplied, evidence);
        }
        if fileitem.storage.as_deref() != Some(LOCAL) || target_storage != LOCAL {
            return observation(ObservationState::Unknown, evidence);
        }
        let source_path = fileitem.as_path().to_path_buf();
        let target_path = target_file.to_path_buf();
        let kind = transfer_type.to_owned();
        let verified = tokio::task::spawn_blocking(move || {
            verify_local_transfer(&kind, &source_path, &target_path)
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        match verified {
            Ok(Some(true)) => observation(ObservationState::Applied, evidence),
            Ok(Some(false)) => observation(ObservationState::Conflict, evidence),
            Ok(None) => observation(ObservationState::Unknown, evidence),
            Err(error) => {
                let mut payload = obj(evidence);
                payload.insert(
                    "verification_error".into(),
                    Value::String(mp_storage::system::os_error_text(&error, None)),
                );
                observation(ObservationState::Unknown, Value::Object(payload))
            }
        }
    }

    /// `__transfer_command`（本地到本地）。
    async fn transfer_command(
        &self,
        fileitem: &FileItem,
        target_storage: &str,
        target_file: &Path,
        transfer_type: &str,
        keep_existing: bool,
    ) -> (Option<FileItem>, String) {
        if fileitem.storage.as_deref() != Some(LOCAL) || target_storage != LOCAL {
            return (None, "未知错误".to_owned());
        }
        let storage = self.env.storage;
        let parent = pathutil::parent(target_file.as_os_str());
        let probe = parent.clone();
        let made = tokio::task::spawn_blocking(move || {
            if probe.exists() {
                Ok(())
            } else {
                std::fs::create_dir_all(&probe)
            }
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        if let Err(error) = made {
            return (None, mp_storage::system::os_error_text(&error, None));
        }
        let occupied = || format!("目标位置已有别的文件，未覆盖：{}", path_text(target_file));
        let exists = async || keep_existing && !matches!(self.strict(target_file).await, Ok(None));
        if exists().await {
            return (None, occupied());
        }
        let name = pathutil::name(target_file.as_os_str());
        let state = match transfer_type {
            "copy" if keep_existing => storage.copy_new(fileitem, &parent, &name).await,
            "move" if keep_existing => storage.move_new(fileitem, &parent, &name).await,
            "copy" => storage.copy(fileitem, &parent, &name, None).await,
            "move" => storage.r#move(fileitem, &parent, &name).await,
            "link" => storage.link(fileitem, target_file).await,
            "softlink" => storage.softlink(fileitem, target_file).await,
            "reflink" => storage.reflink(fileitem, target_file).await,
            other => return (None, format!("不支持的整理方式：{other}")),
        };
        if !state {
            if exists().await {
                return (None, occupied());
            }
            return (
                None,
                format!("{} {transfer_type} 失败", item_path(fileitem)),
            );
        }
        match local_target_item(target_storage, target_file).await {
            Ok(item) => (Some(item), String::new()),
            Err(error) => (None, mp_storage::system::os_error_text(&error, None)),
        }
    }

    /// `__observe_rename`。
    async fn observe_rename(
        &self,
        source: &Path,
        target: &Path,
        expected_source: Option<&FileItem>,
        guard: Option<&Guard>,
    ) -> Observation {
        let probe = async {
            let query = |e: StorageError| IdentityError::Query(query_text(&e));
            let source_item = self.strict(source).await.map_err(query)?;
            let target_item = self.strict(target).await.map_err(query)?;
            if source_item.is_none() != target_item.is_none() {
                if let Some(expected) = expected_source {
                    assert_file_identity(expected, source_item.as_ref().or(target_item.as_ref()))?;
                }
                self.check_guard(guard).await?;
            }
            Ok::<_, IdentityError>((source_item, target_item))
        };
        match probe.await {
            Err(IdentityError::Conflict(message)) => observation(
                ObservationState::Conflict,
                json!({"identity_error": message}),
            ),
            Err(IdentityError::Query(message)) => {
                observation(ObservationState::Unknown, json!({"query_error": message}))
            }
            Ok((source_item, target_item)) => {
                let state = match (source_item.is_some(), target_item.is_some()) {
                    (false, true) => ObservationState::Applied,
                    (true, false) => ObservationState::NotApplied,
                    _ => ObservationState::Conflict,
                };
                observation(
                    state,
                    json!({
                        "source_exists": source_item.is_some(),
                        "target_exists": target_item.is_some(),
                        "item": opt_item_json(target_item.as_ref()),
                    }),
                )
            }
        }
    }

    fn is_extra_file(self, fileitem: &FileItem) -> bool {
        let Some(extension) = fileitem.extension.as_ref().filter(|e| !e.is_empty()) else {
            return false;
        };
        let extension = format!(".{}", extension.to_string_lossy().to_lowercase());
        self.env.subtitle_exts.contains(&extension) || self.env.audio_exts.contains(&extension)
    }

    fn content_variant(self, path: &Path) -> Option<String> {
        parse_metainfo_path(&path_text(path), None, self.env.parse_options).content_variant
    }

    /// `__resolve_overwrite`（无插件意见）。
    async fn resolve_overwrite(
        &self,
        fileitem: &FileItem,
        source_variant: Option<&str>,
        target_file: &Path,
        transfer_type: &str,
        overwrite_mode: Option<&str>,
        need_notify: bool,
    ) -> (bool, bool, Option<TransferInfo>) {
        let is_extra = self.is_extra_file(fileitem);
        let target_item = match self.strict(target_file).await {
            Ok(item) => item,
            Err(error) => {
                let message = format!(
                    "无法确认目标文件状态，已跳过整理以避免误覆盖：{} - {}",
                    path_text(target_file),
                    query_text(&error)
                );
                return (
                    false,
                    false,
                    Some(TransferInfo::failure(
                        message,
                        fileitem,
                        transfer_type,
                        need_notify,
                    )),
                );
            }
        };
        if is_extra {
            return (target_item.is_some(), false, None);
        }
        let Some(target_item) = target_item else {
            let suffix = pathutil::suffix(pathutil::name(target_file.as_os_str()))
                .to_string_lossy()
                .to_lowercase();
            let image = [".jpg", ".jpeg", ".png", ".webp"].contains(&suffix.as_str());
            return (false, overwrite_mode == Some("latest") && !image, None);
        };
        let skipped = |message: &str, known: bool| TransferInfo {
            target_item: Some(target_item.clone()),
            overwrite_skipped: Some(known),
            ..TransferInfo::failure(message, fileitem, transfer_type, need_notify)
        };
        match overwrite_mode {
            Some("always" | "latest") => {
                let source_key = variant_key(source_variant);
                let target_variant = self.content_variant(target_file);
                if source_key != variant_key(target_variant.as_deref()) {
                    let label = source_variant.filter(|v| !v.is_empty()).unwrap_or("正片");
                    let message = format!(
                        "媒体库存在同名不同内容变体文件（当前：{label}），请在重命名格式中加入 {{{{variant}}}} 后再整理，已跳过以避免误覆盖"
                    );
                    return (false, false, Some(skipped(&message, true)));
                }
                (true, false, None)
            }
            Some("never") => (
                false,
                false,
                Some(skipped("媒体库存在同名文件，当前覆盖模式为不覆盖", true)),
            ),
            Some("size") => match (fileitem.size, target_item.size) {
                (Some(source), Some(target)) if target < source => (true, false, None),
                (Some(_), Some(_)) => (
                    false,
                    false,
                    Some(skipped("媒体库存在同名文件，且质量更好", true)),
                ),
                _ => (
                    false,
                    false,
                    Some(skipped("无法确认源文件或目标文件大小，已跳过覆盖", false)),
                ),
            },
            _ => (false, false, None),
        }
    }

    /// `__find_version_files`。
    async fn find_version_files(
        &self,
        path: &Path,
        source_variant: Option<&str>,
    ) -> Result<Vec<FileItem>, String> {
        let meta = parse_metainfo_path(&path_text(path), None, self.env.parse_options);
        let parent = pathutil::parent(path.as_os_str());
        let Some(parent_item) = self.strict(&parent).await.map_err(|e| query_text(&e))? else {
            return Ok(Vec::new());
        };
        let files = self
            .env
            .storage
            .list(&parent_item)
            .await
            .map_err(|e| query_text(&e))?;
        let media_exts: Vec<String> = self
            .env
            .media_exts
            .iter()
            .map(|e| e.trim_start_matches('.').to_lowercase())
            .collect();
        let target_se = single_episode_key(&meta);
        let target_text = path_text(path);
        let mut matched = Vec::new();
        for file in files {
            let Some(extension) = file.extension.as_ref().filter(|e| !e.is_empty()) else {
                continue;
            };
            if file.kind.as_deref() != Some("file") || !file.has_path() {
                continue;
            }
            let file_path = item_path(&file);
            if file_path == target_text
                || !media_exts.contains(&extension.to_string_lossy().to_lowercase())
            {
                continue;
            }
            if let Some(se) = target_se
                && can_skip_for_se(se, &fast_path_stem(&file_path))
            {
                continue;
            }
            if posix(&file_path) == path {
                continue;
            }
            let candidate = parse_metainfo_path(&file_path, None, self.env.parse_options);
            if same_version_candidate(&meta, &candidate, source_variant)
                && same_title(path, Path::new(&file_path), self.env.parse_options)
            {
                matched.push(file);
            }
        }
        matched.sort_by(|a, b| {
            (item_path(a), a.fileid.clone().unwrap_or_default())
                .cmp(&(item_path(b), b.fileid.clone().unwrap_or_default()))
        });
        Ok(matched)
    }
}

fn json_text_or_none(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// `__update_result` 中累加成功文件的部分。
fn push_result(info: &mut TransferInfo, source: Option<String>, target: Option<String>, size: i64) {
    if let Some(list) = info.file_list.as_mut()
        && let Some(source) = source
    {
        list.push(source);
    }
    if let Some(list) = info.file_list_new.as_mut()
        && let Some(target) = target
    {
        list.push(target);
    }
    info.file_count = Some(info.file_count.unwrap_or(0) + 1);
    info.total_size = Some(info.total_size.unwrap_or(0) + size);
}

/// `__cleanup_overlaps_new_target`。
fn cleanup_overlaps(plan: &PlanView, item: &FileItem) -> bool {
    if item.storage.as_deref() != Some(plan.target_storage.as_str()) {
        return false;
    }
    let resolve = |path: PathBuf| {
        if plan.target_storage == LOCAL {
            pathutil::realpath(path.as_os_str())
        } else {
            path
        }
    };
    let cleanup = resolve(pathutil::py_path(item.path_os()));
    let mut targets = vec![posix(&plan.final_target_path)];
    targets.extend(plan.items.iter().map(|i| posix(&i.target_path)));
    targets.into_iter().map(resolve).any(|target| {
        cleanup == target || target.starts_with(&cleanup) || cleanup.starts_with(&target)
    })
}

/// `execute_transfer_plan` 不触碰存储即可返回的结果：冻结的跳过原因，或预览计划的目标投影；其余为 `None`。
///
/// 整理工作流（#50）的预览也由此得到结果。
///
/// # Errors
///
/// 计划源文件快照无效时返回 [`RunError::Runtime`]。
pub fn frozen_result(plan: &PlanView) -> RunResult<Option<TransferInfo>> {
    let skip = plan.skip_reason.as_deref().filter(|r| !r.is_empty());
    if skip.is_none() && !plan.preview {
        return Ok(None);
    }
    let fileitem = fileitem_from_json(&Value::Object(plan.source_fileitem().clone()))
        .ok_or_else(|| RunError::Runtime("整理计划源文件快照无效".into()))?;
    if let Some(reason) = skip {
        return Ok(Some(TransferInfo {
            need_notify: Some(false),
            failure_stage: Some("planning".into()),
            recovery_action: Some(
                "检查源目录；特典请核对季集编号并补充文件名中的 SxxExx 标记后重新整理".into(),
            ),
            ..TransferInfo::failure(
                reason,
                &fileitem,
                plan.resolved_transfer_type.as_str(),
                false,
            )
        }));
    }
    Ok(Some(preview_result(
        plan,
        &fileitem,
        &posix(&plan.final_target_path),
    )))
}

fn preview_result(plan: &PlanView, fileitem: &FileItem, target_path: &Path) -> TransferInfo {
    let is_dir = fileitem.is_dir();
    let build = |path: &Path, kind: &str, size: Option<i64>| {
        let name = pathutil::name(path.as_os_str());
        let extension = if kind == "file" {
            let suffix = pathutil::suffix(&name);
            Some(std::ffi::OsString::from(
                suffix.to_string_lossy().trim_start_matches('.').to_owned(),
            ))
        } else {
            None
        };
        FileItem {
            storage: Some(plan.target_storage.clone()),
            path: Some(path.as_os_str().to_owned()),
            name: Some(name.clone()),
            basename: Some(pathutil::stem(&name)),
            kind: Some(kind.to_owned()),
            extension,
            size,
            ..FileItem::default()
        }
    };
    let target_item = build(
        target_path,
        if is_dir { "dir" } else { "file" },
        fileitem.size,
    );
    let target_diritem = if is_dir {
        target_item.clone()
    } else {
        build(&pathutil::parent(target_path.as_os_str()), "dir", None)
    };
    TransferInfo {
        success: true,
        fileitem: Some(fileitem.clone()),
        target_item: Some(target_item),
        target_diritem: Some(target_diritem),
        file_list: Some(vec![item_path(fileitem)]),
        file_list_new: Some(vec![path_text(target_path)]),
        file_count: Some(i64::from(!is_dir)),
        total_size: Some(if is_dir {
            0
        } else {
            fileitem.size.unwrap_or(0)
        }),
        need_scrape: Some(plan.need_scrape),
        transfer_type: Some(plan.resolved_transfer_type.clone()),
        need_notify: Some(false),
        ..TransferInfo::default()
    }
}

/// `normalize_content_variant_key`。
fn variant_key(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_lowercase()
}

fn single_episode_key(meta: &MetaInfo) -> Option<(i64, i64)> {
    match (
        meta.begin_season,
        meta.begin_episode,
        meta.end_season,
        meta.end_episode,
    ) {
        (Some(season), Some(episode), None, None) => Some((season, episode)),
        _ => None,
    }
}

/// `_EXPLICIT_SINGLE_SE_RE`（`re.IGNORECASE | re.ASCII`）：只做 ASCII 大小写折叠，`\s`、`\d` 限 ASCII。
static EXPLICIT_SINGLE_SE_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(
        r"(?:^|[ \t\n\r\x0b\x0c.\-_\[【(（])[Ss]([0-9]{1,3})[Ee]([0-9]{1,4})(?![ \t\n\r\x0b\x0c]*-?[ \t\n\r\x0b\x0c]*[Ee][0-9])(?=$|[ \t\n\r\x0b\x0c.\-_\]】)）])",
    )
    .expect("固定正则")
});

/// `_fast_path_stem`。
fn fast_path_stem(path: &str) -> String {
    let start = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let name = &path[start..];
    if let Some(dot) = name.rfind('.')
        && dot > 0
        && !name[..dot].chars().all(|c| c == '.')
    {
        return name[..dot].to_owned();
    }
    name.to_owned()
}

/// `_can_skip_version_candidate_for_se`。
fn can_skip_for_se(target: (i64, i64), stem: &str) -> bool {
    if stem.contains("{[") {
        return false;
    }
    let Ok(Some(first)) = EXPLICIT_SINGLE_SE_RE.captures(stem) else {
        return false;
    };
    let end = first.get(0).map_or(0, |m| m.end());
    if matches!(
        EXPLICIT_SINGLE_SE_RE.captures_from_pos(stem, end),
        Ok(Some(_))
    ) {
        return false;
    }
    let number = |i: usize| first.get(i).and_then(|m| m.as_str().parse::<i64>().ok());
    number(1) != Some(target.0) || number(2) != Some(target.1)
}

/// 同目录的两个文件是不是同一部作品：文件名里的片名一致，或者所在目录就是这部作品的专属目录。
///
/// 多部电影平铺在一个目录时季集都为空，只比季集会把别的电影当成旧版本删掉。
fn same_title(target: &Path, candidate: &Path, options: &ParseOptions) -> bool {
    let parse =
        |name: &OsStr| mp_meta::parse_metainfo(&name.to_string_lossy(), None, None, options);
    let file = |path: &Path| parse(&pathutil::name(path.as_os_str()));
    let (target_meta, candidate_meta) = (file(target), file(candidate));
    if titles(&target_meta).next().is_none() || share_title(&target_meta, &candidate_meta) {
        return !years_differ(&target_meta, &candidate_meta);
    }
    let dedicated = target
        .ancestors()
        .skip(1)
        .take(2)
        .filter_map(Path::file_name)
        .any(|name| share_title(&target_meta, &parse(name)));
    dedicated && !years_differ(&target_meta, &candidate_meta)
}

fn titles(meta: &MetaInfo) -> impl Iterator<Item = String> {
    [&meta.cn_name, &meta.en_name]
        .into_iter()
        .flatten()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
}

fn share_title(left: &MetaInfo, right: &MetaInfo) -> bool {
    titles(left).any(|name| titles(right).any(|other| other == name))
}

/// 两边都写明了年份且不同（同名翻拍）。
fn years_differ(left: &MetaInfo, right: &MetaInfo) -> bool {
    let year = |meta: &MetaInfo| meta.year.clone().filter(|year| !year.is_empty());
    matches!((year(left), year(right)), (Some(a), Some(b)) if a != b)
}

/// `_is_same_version_candidate`。
fn same_version_candidate(
    target: &MetaInfo,
    candidate: &MetaInfo,
    source_variant: Option<&str>,
) -> bool {
    if candidate.season() != target.season() || candidate.episode() != target.episode() {
        return false;
    }
    if let (Some(target_part), Some(candidate_part)) = (
        target.part.as_deref().filter(|p| !p.is_empty()),
        candidate.part.as_deref().filter(|p| !p.is_empty()),
    ) && target_part != candidate_part
    {
        return false;
    }
    let expected = variant_key(
        source_variant
            .filter(|v| !v.is_empty())
            .or(target.content_variant.as_deref()),
    );
    variant_key(candidate.content_variant.as_deref()) == expected
}

/// 本地落地结果（`__get_targetitem`：跟随链接读取大小与修改时间，不含文件标识）。
async fn local_target_item(storage: &str, path: &Path) -> std::io::Result<FileItem> {
    let probe = path.to_path_buf();
    let meta = tokio::task::spawn_blocking(move || std::fs::metadata(probe))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))?;
    #[allow(clippy::cast_precision_loss)]
    let mtime = meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9;
    let name = pathutil::name(path.as_os_str());
    let suffix = pathutil::suffix(&name);
    Ok(FileItem {
        storage: Some(storage.to_owned()),
        path: Some(path.as_os_str().to_owned()),
        name: Some(name.clone()),
        basename: Some(pathutil::stem(&name)),
        kind: Some("file".into()),
        size: Some(i64::try_from(meta.len()).unwrap_or(i64::MAX)),
        extension: Some(std::ffi::OsString::from(
            suffix.to_string_lossy().trim_start_matches('.').to_owned(),
        )),
        modify_time: Some(mtime),
        ..FileItem::default()
    })
}

/// 本地落地结果核验：`Some(true)` 已完成，`Some(false)` 冲突，`None` 不支持的方式。
fn verify_local_transfer(
    kind: &str,
    source: &Path,
    target: &Path,
) -> std::io::Result<Option<bool>> {
    let same_file = |a: &Path, b: &Path| -> std::io::Result<bool> {
        let (ma, mb) = (std::fs::metadata(a)?, std::fs::metadata(b)?);
        Ok(ma.dev() == mb.dev() && ma.ino() == mb.ino())
    };
    Ok(Some(match kind {
        "copy" => source.is_file() && files_equal(source, target)?,
        "link" => source.is_file() && same_file(target, source)?,
        "softlink" => {
            target.is_symlink()
                && pathutil::realpath(target.as_os_str()) == pathutil::realpath(source.as_os_str())
        }
        "reflink" => {
            source.is_file()
                && target.is_file()
                && !target.is_symlink()
                && !same_file(target, source)?
                && files_equal(source, target)?
        }
        _ => return Ok(None),
    }))
}

/// `filecmp.cmp(shallow=False)`。
fn files_equal(left: &Path, right: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (ml, mr) = (std::fs::metadata(left)?, std::fs::metadata(right)?);
    if !ml.is_file() || !mr.is_file() || ml.len() != mr.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (std::fs::File::open(left)?, std::fs::File::open(right)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let na = a.read(&mut ba)?;
        let nb = b.read(&mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

/// 以独立借用调用 runner（闭包只借用执行环境）。
async fn run_step<E, O>(
    runner: &mut StepRunner<'_>,
    phase: &str,
    kind: &str,
    payload: Map<String, Value>,
    execute: E,
    observe: O,
) -> RunResult<StepResult>
where
    E: AsyncFnOnce() -> Result<StepResult, StepFailure>,
    O: AsyncFn() -> Observation,
{
    runner.run(phase, kind, payload, execute, observe).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// “保留最新”只替换同一部作品的旧版本，平铺目录里的其他电影不能动。
    #[test]
    fn only_versions_of_the_same_title_are_replaced() {
        let options = ParseOptions::from_input(mp_meta::ParseOptionsInput {
            media_exts: Some(vec![".mkv".to_owned()]),
            ..mp_meta::ParseOptionsInput::default()
        });
        let same = |target: &str, candidate: &str| {
            same_title(Path::new(target), Path::new(candidate), &options)
        };
        let target = "/library/movies/Inception (2010) - 2160p.mkv";
        assert!(same(target, "/library/movies/Inception (2010) - 1080p.mkv"));
        assert!(!same(
            target,
            "/library/movies/Interstellar (2014) - 1080p.mkv"
        ));
        assert!(!same(
            "/library/movies/Dune (2021) - 2160p.mkv",
            "/library/movies/Dune (1984) - 1080p.mkv"
        ));
        // 专属目录里命名方式不同的旧版本仍算同一部。
        assert!(same(
            "/library/movies/Inception (2010)/Inception (2010) - 2160p.mkv",
            "/library/movies/Inception (2010)/movie.1080p.mkv"
        ));
    }
}
