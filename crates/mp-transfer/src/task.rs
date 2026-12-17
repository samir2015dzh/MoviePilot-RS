//! 整理任务与宿主恢复状态（Python `app/application/transfer/models.py` 的 `TransferTask`）。
//!
//! 公开字段供业务编排读取；准入身份、租约、规划输入与检查点只能经绑定方法写入。

use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_storage::fileitem::{FileItem, LOCAL};
use mp_storage::instances::StorageSnapshot;
use serde_json::Value;

use crate::codec::JsonMap;
use crate::error::{TransferError, TransferResult};
use crate::execution::ExecutionCheckpoint;
use crate::model::{TransferPlanCheckpoint, TransferPlanningInput};

/// 文件整理任务。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferTask {
    /// 本次整理的源文件项，必须包含有效存储与路径。
    pub fileitem: FileItem,
    /// 已解析的发布名元数据。
    pub meta: Option<MetaInfo>,
    /// 已识别的影视详情。
    pub mediainfo: Option<MediaInfo>,
    /// 显式指定的媒体来源（含插件注册的来源）。
    pub media_source: Option<String>,
    /// 指定来源中的原生媒体标识。
    pub media_id: Option<String>,
    /// 限定的媒体类型。
    pub mtype: Option<MediaType>,
    /// 目标资源目录配置（`model_dump(mode="json")` 形式）。
    pub target_directory: Option<JsonMap>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 目标路径（POSIX 文本）。
    pub target_path: Option<String>,
    /// 整理方式。
    pub transfer_type: Option<String>,
    /// 是否刮削（`None` 表示沿用目录配置）。
    pub scrape: Option<bool>,
    /// 是否按媒体类型生成库目录。
    pub library_type_folder: Option<bool>,
    /// 是否按媒体分类生成库目录。
    pub library_category_folder: Option<bool>,
    /// 剧集详情（`TmdbEpisode` 的 JSON 形式）。
    pub episodes_info: Option<Vec<JsonMap>>,
    /// 触发整理的本地用户名。
    pub username: Option<String>,
    /// 关联下载器名称。
    pub downloader: Option<String>,
    /// 关联下载任务哈希。
    pub download_hash: Option<String>,
    /// 是否为用户手动发起。
    pub manual: Option<bool>,
    /// 是否作为后台任务执行。
    pub background: Option<bool>,
    /// 是否只预览。
    pub preview: Option<bool>,
    admission_task_id: Option<String>,
    planning_input: Option<TransferPlanningInput>,
    plan_checkpoint: Option<TransferPlanCheckpoint>,
    execution_checkpoint: Option<ExecutionCheckpoint>,
    planning_context_restored: bool,
    lease_owner: Option<String>,
    lease_token: Option<String>,
    storage_snapshot: Option<StorageSnapshot>,
}

impl TransferTask {
    /// 只含源文件项、其余为模型默认值的任务。
    #[must_use]
    pub fn new(fileitem: FileItem) -> Self {
        Self {
            fileitem,
            meta: None,
            mediainfo: None,
            media_source: None,
            media_id: None,
            mtype: None,
            target_directory: None,
            target_storage: None,
            target_path: None,
            transfer_type: None,
            scrape: Some(false),
            library_type_folder: Some(false),
            library_category_folder: Some(false),
            episodes_info: None,
            username: None,
            downloader: None,
            download_hash: None,
            manual: Some(false),
            background: Some(true),
            preview: Some(false),
            admission_task_id: None,
            planning_input: None,
            plan_checkpoint: None,
            execution_checkpoint: None,
            planning_context_restored: false,
            lease_owner: None,
            lease_token: None,
            storage_snapshot: None,
        }
    }

    /// 是否只预览（`bool(task.preview)`）。
    #[must_use]
    pub fn is_preview(&self) -> bool {
        self.preview == Some(true)
    }

    /// 宿主持久准入标识。
    #[must_use]
    pub fn admission_task_id(&self) -> Option<&str> {
        self.admission_task_id.as_deref()
    }

    /// 绑定持久准入生成的稳定身份。
    pub fn bind_admission_task_id(&mut self, task_id: impl Into<String>) {
        self.admission_task_id = Some(task_id.into());
    }

    /// 恢复规划使用的持久输入。
    #[must_use]
    pub fn planning_input(&self) -> Option<&TransferPlanningInput> {
        self.planning_input.as_ref()
    }

    /// 绑定持久规划输入，并恢复其中的存储身份快照（不修改输入内容）。
    pub fn bind_planning_input(&mut self, input: TransferPlanningInput) -> TransferResult<()> {
        if let Some(identity) = input.options.get("_storage_identity") {
            self.storage_snapshot = Some(
                StorageSnapshot::from_payload(identity)
                    .map_err(|error| TransferError::invalid(error.0))?,
            );
        }
        self.planning_input = Some(input);
        Ok(())
    }

    /// 已提交的计划检查点。
    #[must_use]
    pub fn plan_checkpoint(&self) -> Option<&TransferPlanCheckpoint> {
        self.plan_checkpoint.as_ref()
    }

    /// 绑定持久计划检查点。
    pub fn bind_plan_checkpoint(&mut self, checkpoint: TransferPlanCheckpoint) {
        self.plan_checkpoint = Some(checkpoint);
    }

    /// 已持久化的执行结果检查点。
    #[must_use]
    pub fn execution_checkpoint(&self) -> Option<&ExecutionCheckpoint> {
        self.execution_checkpoint.as_ref()
    }

    /// 绑定执行结果检查点（终态结算重放用）。
    pub fn bind_execution_checkpoint(&mut self, checkpoint: ExecutionCheckpoint) {
        self.execution_checkpoint = Some(checkpoint);
    }

    /// 领域上下文是否已从持久快照离线恢复。
    #[must_use]
    pub fn planning_context_restored(&self) -> bool {
        self.planning_context_restored
    }

    /// 标记领域上下文已离线恢复，禁止再次在线补充。
    pub fn mark_planning_context_restored(&mut self) {
        self.planning_context_restored = true;
    }

    /// 租约所属执行者。
    #[must_use]
    pub fn lease_owner(&self) -> Option<&str> {
        self.lease_owner.as_deref()
    }

    /// 持久租约令牌。
    #[must_use]
    pub fn lease_token(&self) -> Option<&str> {
        self.lease_token.as_deref()
    }

    /// 绑定持久认领结果。
    pub fn bind_execution_lease(
        &mut self,
        owner_id: &str,
        lease_token: &str,
    ) -> TransferResult<()> {
        if owner_id.is_empty() || lease_token.is_empty() {
            return Err(TransferError::invalid("整理执行租约缺少 owner 或 token"));
        }
        self.lease_owner = Some(owner_id.to_owned());
        self.lease_token = Some(lease_token.to_owned());
        Ok(())
    }

    /// 入口或持久输入恢复的存储身份表。
    #[must_use]
    pub fn storage_snapshot(&self) -> Option<&StorageSnapshot> {
        self.storage_snapshot.as_ref()
    }

    /// 是否仍可固定存储身份（尚未准入、认领或规划的新请求）。
    #[must_use]
    pub fn needs_storage_identity(&self) -> bool {
        !(self.storage_snapshot.is_some()
            || self
                .admission_task_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
            || self.lease_token.as_deref().is_some_and(|t| !t.is_empty())
            || self.plan_checkpoint.is_some()
            || self.execution_checkpoint.is_some())
    }

    /// 新准入可兼容查询的存储身份（首项为固定后的实例）。
    #[must_use]
    pub fn storage_aliases(&self) -> Vec<String> {
        let storage = self
            .fileitem
            .storage
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| LOCAL.to_owned());
        self.storage_snapshot.as_ref().map_or_else(
            || vec![storage.clone()],
            |snapshot| snapshot.get_aliases(&storage),
        )
    }

    /// `bind_storage_identity`：固定新请求的文件、目标目录与未准入输入的存储引用。
    pub fn bind_storage_identity(&mut self, snapshot: StorageSnapshot) {
        if !self.needs_storage_identity() {
            return;
        }
        bind_fileitem(&snapshot, &mut self.fileitem);
        if let Some(directory) = &mut self.target_directory {
            bind_directory(&snapshot, directory);
        }
        if let Some(storage) = self.target_storage.as_mut().filter(|s| !s.is_empty()) {
            *storage = snapshot.get_id(storage);
        }
        if let Some(input) = &mut self.planning_input {
            if snapshot.has_remote_instances() {
                input
                    .options
                    .insert("_storage_identity".into(), snapshot.to_payload());
            }
            if let Some(Value::Object(cleanup)) = input.options.get_mut("cleanup_dest_fileitem") {
                bind_fileitem_payload(&snapshot, cleanup);
            }
            bind_fileitem_payload(&snapshot, &mut input.source_fileitem);
            if let Some(directory) = &mut input.target_directory {
                bind_directory(&snapshot, directory);
            }
            if let Some(storage) = input.target_storage.as_mut().filter(|s| !s.is_empty()) {
                *storage = snapshot.get_id(storage);
            }
        }
        self.storage_snapshot = Some(snapshot);
    }
}

fn bind_fileitem(snapshot: &StorageSnapshot, item: &mut FileItem) {
    if let Some(storage) = item.storage.as_mut().filter(|s| !s.is_empty()) {
        *storage = snapshot.get_id(storage);
    }
    for child in item.children.iter_mut().flatten() {
        bind_fileitem(snapshot, child);
    }
}

/// `bind_fileitem_payload`：只把存储引用（含子节点）替换为稳定实例 ID。
fn bind_fileitem_payload(snapshot: &StorageSnapshot, payload: &mut JsonMap) {
    if let Some(Value::String(storage)) = payload.get_mut("storage") {
        *storage = snapshot.get_id(storage);
    }
    if let Some(Value::Array(children)) = payload.get_mut("children") {
        for child in children {
            if let Value::Object(child) = child {
                bind_fileitem_payload(snapshot, child);
            }
        }
    }
}

/// `bind_directory_payload`：替换下载与媒体库存储引用。
fn bind_directory(snapshot: &StorageSnapshot, payload: &mut JsonMap) {
    for key in ["storage", "library_storage"] {
        if let Some(Value::String(storage)) = payload.get_mut(key)
            && !storage.is_empty()
        {
            *storage = snapshot.get_id(storage);
        }
    }
}
