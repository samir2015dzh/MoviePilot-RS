//! 启动回放与恢复调度（Python `app/chain/transfer/queue.py` 的 `__replay_pending`、
//! `__execution_replay_snapshot`、`__build_replay_fileitem`、`__build_replay_kwargs`、
//! `__queue_accepted_replay`、`__queue_planned_replay` 与恢复/续期线程）。
//!
//! 回放按执行并发度批量认领可恢复任务（[`TransferLeases::claim_recovery_batch`]），先读执行快照：
//! 已有计划检查点、执行状态或步骤证据的任务使用冻结的源文件快照，否则重新 `stat` 本地源文件——
//! 只有确认不存在（`ENOENT`）才注销登记，挂载抖动等其他错误保留登记等下次回放。随后：
//!
//! - `planned`/`provider_pending`：直接恢复为绑定冻结计划的单任务（不重新识别与规划）；
//! - `accepted` 且有识别上下文：离线恢复元数据与媒体信息后送入队列，由执行阶段重新规划；
//! - `accepted` 无上下文：交给旧整理入口（[`ReplaySink::legacy`]）重新识别。
//!
//! 未入队的任务立即释放租约并记录原因，已入队的任务由续期任务维持租约。

use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mp_meta::MediaType;
use mp_naming::pypath;
use mp_storage::fileitem::{FileItem, LOCAL};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::codec::{JsonMap, truthy};
use crate::error::{TransferError, TransferResult};
use crate::execution::ExecutionSnapshot;
use crate::lease::{
    CLOSE_RELEASE_ERROR, LEASE_HEARTBEAT_INTERVAL_SECONDS, RECOVERY_POLL_INTERVAL_SECONDS,
    TransferLeases,
};
use crate::model::{TransferAdmission, TransferPlanningInput};
use crate::planner::restore_planned_task;
use crate::recovery::TransferRecoveryRepository;
use crate::snapshot::{
    directory_dump, episodes_dump, fileitem_from_payload, fileitem_payload, restore_media,
    restore_meta,
};
use crate::task::TransferTask;

/// 宿主关闭时未处理登记的释放原因。
pub const SHUTDOWN_NOT_QUEUED: &str = "整理宿主关闭，恢复任务尚未入队";
/// 用户停止整理队列时未处理登记的释放原因。
pub const CANCELLED_NOT_QUEUED: &str = "用户已停止整理队列，恢复任务尚未入队";
/// 源文件已消失但注销被 CAS 拒绝时的释放原因。
pub const VANISHED_STATE_CHANGED: &str = "源已消失但任务状态已变化，保留登记供恢复";
/// 源文件暂时无法读取时的释放原因。
pub const SOURCE_UNREADABLE: &str = "恢复源文件暂时不可读取";
/// 执行队列拒绝时的释放原因。
pub const NOT_QUEUED: &str = "恢复任务未进入内存队列";
/// 旧入口没有产生队列任务时的释放原因。
pub const LEGACY_NOT_QUEUED: &str = "旧恢复入口未产生可执行队列任务";

/// 旧整理入口的稳定参数（`__build_replay_kwargs`；`background` 恒为真、`preview` 恒为假）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayKwargs {
    /// 媒体类型（无效值为 `None`）。
    pub mtype: Option<MediaType>,
    /// 媒体来源（内置或插件来源，规范化；无效值为 `None`）。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
    /// 目标目录配置（`TransferDirectoryConf.model_dump`）。
    pub target_directory: Option<JsonMap>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 目标路径（`PurePosixPath` 规范化）。
    pub target_path: Option<String>,
    /// 请求的整理方式。
    pub transfer_type: Option<String>,
    /// 是否刮削。
    pub scrape: Option<bool>,
    /// 是否按类型建子目录。
    pub library_type_folder: Option<bool>,
    /// 是否按分类建子目录。
    pub library_category_folder: Option<bool>,
    /// 下载器。
    pub downloader: Option<String>,
    /// 下载任务哈希。
    pub download_hash: Option<String>,
    /// 是否手动整理。
    pub manual: bool,
    /// 显式重做时需要清理的旧目标。
    pub cleanup_dest_fileitem: Option<FileItem>,
}

fn option_text(options: &JsonMap, key: &str) -> Option<String> {
    options.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn option_flag(options: &JsonMap, key: &str) -> Option<bool> {
    options.get(key).and_then(Value::as_bool)
}

impl ReplayKwargs {
    /// `__build_replay_kwargs`：从持久请求快照恢复公开整理入口可接受的稳定参数。
    ///
    /// # Errors
    ///
    /// 目标目录或待清理文件项快照无效时返回 [`TransferError::Invalid`]。
    pub fn from_input(input: &TransferPlanningInput) -> TransferResult<Self> {
        let options = &input.options;
        Ok(Self {
            mtype: input.media_type.as_deref().and_then(MediaType::from_zh),
            media_source: input
                .media_source
                .as_deref()
                .filter(|source| !source.is_empty())
                .and_then(mp_classify::analysis::media_source_value),
            media_id: input.media_id.clone(),
            target_directory: input
                .target_directory
                .as_ref()
                .filter(|directory| !directory.is_empty())
                .map(directory_dump)
                .transpose()?,
            target_storage: input.target_storage.clone(),
            target_path: input
                .target_path
                .as_deref()
                .filter(|path| !path.is_empty())
                .map(pypath::normalize),
            transfer_type: input.requested_transfer_type.clone(),
            scrape: option_flag(options, "scrape"),
            library_type_folder: option_flag(options, "library_type_folder"),
            library_category_folder: option_flag(options, "library_category_folder"),
            downloader: option_text(options, "downloader"),
            download_hash: option_text(options, "download_hash"),
            manual: truthy(options.get("manual")),
            cleanup_dest_fileitem: match options.get("cleanup_dest_fileitem") {
                Some(Value::Object(payload)) => Some(fileitem_from_payload(payload)?),
                _ => None,
            },
        })
    }

    /// 旧入口关键字参数的 JSON 形式（键序同 Python，枚举取值，路径为字符串）。
    ///
    /// # Errors
    ///
    /// 待清理文件项路径不是 UTF-8 时返回 [`TransferError::Invalid`]。
    pub fn to_json(&self) -> TransferResult<JsonMap> {
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        let flag = |value: Option<bool>| value.map_or(Value::Null, Value::Bool);
        let mut out = JsonMap::new();
        out.insert(
            "mtype".into(),
            self.mtype
                .map_or(Value::Null, |kind| Value::String(kind.as_str().to_owned())),
        );
        out.insert("media_source".into(), text(&self.media_source));
        out.insert("media_id".into(), text(&self.media_id));
        out.insert(
            "target_directory".into(),
            self.target_directory
                .clone()
                .map_or(Value::Null, Value::Object),
        );
        out.insert("target_storage".into(), text(&self.target_storage));
        out.insert("target_path".into(), text(&self.target_path));
        out.insert("transfer_type".into(), text(&self.transfer_type));
        out.insert("scrape".into(), flag(self.scrape));
        out.insert("library_type_folder".into(), flag(self.library_type_folder));
        out.insert(
            "library_category_folder".into(),
            flag(self.library_category_folder),
        );
        out.insert("downloader".into(), text(&self.downloader));
        out.insert("download_hash".into(), text(&self.download_hash));
        out.insert("background".into(), Value::Bool(true));
        out.insert("manual".into(), Value::Bool(self.manual));
        out.insert("preview".into(), Value::Bool(false));
        out.insert(
            "cleanup_dest_fileitem".into(),
            self.cleanup_dest_fileitem
                .as_ref()
                .map(fileitem_payload)
                .transpose()?
                .map_or(Value::Null, Value::Object),
        );
        Ok(out)
    }
}

/// 交给旧整理入口的回放请求（`_execute_transfer(fileitem=..., recovery_admission=..., **kwargs)`）。
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyReplay {
    /// 回放文件项。
    pub fileitem: FileItem,
    /// 已认领的恢复任务（租约由本进程持有）。
    pub admission: TransferAdmission,
    /// 旧入口参数。
    pub kwargs: ReplayKwargs,
}

/// 回放的下游：执行队列与旧整理入口（执行阶段 #47 实现）。
pub trait ReplaySink: Send + Sync {
    /// `put_to_queue`：把绑定租约的任务送入执行队列，返回是否被接收。
    ///
    /// 接收后应调用 [`TransferLeases::mark_queued`]，执行结束时调用 `unmark_queued`。
    fn queue(&self, task: TransferTask) -> impl Future<Output = bool> + Send;

    /// 旧整理入口：重新识别并整理无上下文的 accepted 任务。
    ///
    /// 产生队列任务时须对 `admission` 的令牌调用 [`TransferLeases::mark_queued`]，否则回放释放租约。
    fn legacy(&self, request: LegacyReplay) -> impl Future<Output = ()> + Send;

    /// 用户停止整理队列的次数（`_cancel_all_epoch`）；回放期间变化时中止本轮回放。
    fn cancel_epoch(&self) -> u64 {
        0
    }
}

/// `__build_replay_fileitem`：为回放构造文件项，返回 `(文件项, 是否应注销登记)`。
///
/// 本地存储用 `stat` 的错误类型区分“源文件确实没了”（`ENOENT`，注销）与“挂载暂时读不到”
/// （其他错误，保留登记）；其他存储直接使用准入时冻结的文件项快照。以 `/` 结尾的路径为蓝光原盘目录。
///
/// # Errors
///
/// 快照字段类型无效时返回 [`TransferError::Invalid`]。
pub async fn build_replay_fileitem(
    storage: &str,
    src_path: &str,
    planning_input: Option<&TransferPlanningInput>,
) -> TransferResult<(Option<FileItem>, bool)> {
    let is_dir = src_path.ends_with('/');
    let path = pypath::normalize(src_path);
    let mut stat: Option<(i64, f64)> = None;
    if storage == LOCAL {
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => {
                // 与 CPython `st_mtime` 相同：秒 + 纳秒 × 1e-9。
                #[allow(clippy::cast_precision_loss)]
                let mtime = metadata.mtime() as f64 + metadata.mtime_nsec() as f64 * 1e-9;
                stat = Some((i64::try_from(metadata.size()).unwrap_or(i64::MAX), mtime));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("待整理文件已不存在，注销登记：{src_path}");
                return Ok((None, true));
            }
            Err(error) => {
                tracing::warn!("读取待整理文件失败，保留登记等待下次回放：{src_path} - {error}");
                return Ok((None, false));
            }
        }
    }
    let snapshot = planning_input
        .map(|input| input.source_fileitem.clone())
        .unwrap_or_default();
    let nonempty = |key: &str| {
        snapshot
            .get(key)
            .filter(|value| truthy(Some(value)))
            .cloned()
    };
    let name = nonempty("name").unwrap_or_else(|| Value::String(pypath::name(&path)));
    let basename = nonempty("basename").unwrap_or_else(|| Value::String(pypath::stem(&path)));
    let kind = if is_dir {
        Value::String("dir".into())
    } else {
        nonempty("type").unwrap_or_else(|| Value::String("file".into()))
    };
    let extension = match snapshot.get("extension") {
        Some(value) if !value.is_null() => value.clone(),
        _ if is_dir => Value::Null,
        _ => Value::String(
            pypath::suffix(&path)
                .get(1..)
                .unwrap_or_default()
                .to_owned(),
        ),
    };
    let (size, modify_time) = match stat {
        Some((size, mtime)) => (json!(size), json!(mtime)),
        None => (
            snapshot.get("size").cloned().unwrap_or(Value::Null),
            snapshot.get("modify_time").cloned().unwrap_or(Value::Null),
        ),
    };
    let mut payload = snapshot.clone();
    payload.insert("storage".into(), Value::String(storage.to_owned()));
    payload.insert(
        "path".into(),
        Value::String(if is_dir { src_path.to_owned() } else { path }),
    );
    payload.insert("type".into(), kind);
    payload.insert("name".into(), name);
    payload.insert("basename".into(), basename);
    payload.insert("extension".into(), extension);
    payload.insert("size".into(), size);
    payload.insert("modify_time".into(), modify_time);
    Ok((Some(fileitem_from_payload(&payload)?), false))
}

/// `__queue_accepted_replay` 的任务构造：从 accepted 输入离线恢复显式领域上下文。
///
/// # Errors
///
/// 元数据、媒体信息、剧集或参数快照无效时返回与 Python 相同的错误。
pub fn accepted_replay_task(
    fileitem: FileItem,
    admission: &TransferAdmission,
) -> TransferResult<TransferTask> {
    let input = &admission.planning_input;
    let options = &input.options;
    let kwargs = ReplayKwargs::from_input(input)?;
    let mut task = TransferTask::new(fileitem);
    task.meta = input
        .meta
        .as_ref()
        .filter(|meta| !meta.is_empty())
        .map(|meta| restore_meta(Some(meta), options.get("_meta_kind")))
        .transpose()?;
    task.mediainfo = input
        .mediainfo
        .as_ref()
        .filter(|media| !media.is_empty())
        .map(|media| restore_media(Some(media)))
        .transpose()?;
    task.mtype = kwargs.mtype;
    task.media_source = kwargs.media_source;
    task.media_id = kwargs.media_id;
    task.target_directory = kwargs.target_directory;
    task.target_storage = kwargs.target_storage;
    task.target_path = kwargs.target_path;
    task.transfer_type = kwargs.transfer_type;
    task.scrape = kwargs.scrape;
    task.library_type_folder = kwargs.library_type_folder;
    task.library_category_folder = kwargs.library_category_folder;
    task.episodes_info = Some(episodes_dump(&input.episodes_info)?);
    task.username = option_text(options, "username");
    task.downloader = kwargs.downloader;
    task.download_hash = kwargs.download_hash;
    task.manual = Some(kwargs.manual);
    task.background = Some(true);
    task.preview = Some(false);
    task.bind_admission_task_id(admission.task_id.clone());
    Ok(task)
}

/// `__queue_planned_replay` 的任务构造：把已提交检查点恢复为单个任务，不重新扫描、识别与规划。
///
/// # Errors
///
/// 检查点缺失为 [`TransferError::PlanningState`]。
pub fn planned_replay_task(
    fileitem: FileItem,
    admission: &TransferAdmission,
) -> TransferResult<TransferTask> {
    let Some(checkpoint) = admission.checkpoint.as_ref() else {
        return Err(TransferError::planning_state(
            "planned 回放缺少整理计划检查点",
        ));
    };
    let options = &checkpoint.planning_input.options;
    let mut task = TransferTask::new(fileitem);
    if let Some(invocation) = checkpoint.provider_invocation.as_ref() {
        task.target_storage.clone_from(&invocation.target_storage);
        task.target_path = invocation
            .target_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .map(pypath::normalize);
        task.transfer_type.clone_from(&invocation.transfer_type);
        task.scrape = invocation.scrape;
        task.library_type_folder = invocation.library_type_folder;
        task.library_category_folder = invocation.library_category_folder;
    } else {
        task.target_storage.clone_from(&checkpoint.target_storage);
        task.target_path = checkpoint
            .root_target_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .map(pypath::normalize);
        task.transfer_type
            .clone_from(&checkpoint.resolved_transfer_type);
        task.scrape = Some(checkpoint.need_scrape);
        task.library_type_folder = Some(truthy(options.get("library_type_folder")));
        task.library_category_folder = Some(truthy(options.get("library_category_folder")));
    }
    task.username = option_text(options, "username");
    task.downloader = option_text(options, "downloader");
    task.download_hash = option_text(options, "download_hash");
    task.manual = Some(truthy(options.get("manual")));
    task.background = Some(true);
    task.preview = Some(false);
    task.bind_admission_task_id(admission.task_id.clone());
    Ok(task)
}

/// 单条登记的处理结果。
enum Replayed {
    /// 已进入执行队列。
    Queued,
    /// 已处理但未入队（已释放或注销）。
    Skipped,
    /// 源文件探测后发现关闭信号，未处理。
    Interrupted,
}

/// 启动回放与恢复扫描。
#[derive(Debug, Clone)]
pub struct TransferReplayer<S> {
    leases: TransferLeases,
    recovery: TransferRecoveryRepository,
    sink: S,
    transfer_threads: usize,
}

impl<S: ReplaySink> TransferReplayer<S> {
    /// 用租约镜像、回放下游与执行并发度（`TRANSFER_THREADS`）创建。
    #[must_use]
    pub fn new(leases: TransferLeases, sink: S, transfer_threads: usize) -> Self {
        let admissions = leases.admissions();
        let recovery =
            TransferRecoveryRepository::new(admissions.pool().clone(), admissions.clock().clone());
        Self {
            leases,
            recovery,
            sink,
            transfer_threads,
        }
    }

    /// 租约镜像。
    #[must_use]
    pub fn leases(&self) -> &TransferLeases {
        &self.leases
    }

    /// 回放下游。
    #[must_use]
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// `__replay_pending`：认领一批可恢复任务并逐个送回整理入口，返回进入执行队列的数量。
    ///
    /// `stop` 置位或用户停止队列（[`ReplaySink::cancel_epoch`] 变化）后不再处理下一条登记，剩余登记以
    /// “尚未入队”释放（已开始的 I/O 不被取消）。
    pub async fn replay_pending(&self, stop: &AtomicBool) -> usize {
        if stop.load(Ordering::SeqCst) {
            return 0;
        }
        let epoch = self.sink.cancel_epoch();
        let interrupted = || stop.load(Ordering::SeqCst) || self.sink.cancel_epoch() != epoch;
        let pendings = match self
            .leases
            .claim_recovery_batch(self.transfer_threads)
            .await
        {
            Ok(pendings) => pendings,
            Err(error) => {
                tracing::error!("读取待整理文件登记失败：{error}");
                return 0;
            }
        };
        if pendings.is_empty() {
            return 0;
        }
        if let Err(error) = pendings
            .iter()
            .try_for_each(|admission| self.leases.register_claimed(admission))
        {
            tracing::error!("登记恢复任务租约失败：{error}");
            let message = error.to_string();
            for claimed in &pendings {
                self.leases.postpone(&claimed.task_id);
                self.leases.release_admission(claimed, Some(&message)).await;
            }
            return 0;
        }
        tracing::info!(
            "发现 {} 个上次未整理完的文件，正在重新送入整理链 ...",
            pendings.len()
        );
        let mut replayed = 0;
        for (index, admission) in pendings.iter().enumerate() {
            let outcome = if interrupted() {
                Ok(Replayed::Interrupted)
            } else {
                self.replay_one(admission, &interrupted).await
            };
            match outcome {
                Ok(Replayed::Queued) => replayed += 1,
                Ok(Replayed::Skipped) => {}
                Ok(Replayed::Interrupted) => {
                    let reason = if stop.load(Ordering::SeqCst) {
                        SHUTDOWN_NOT_QUEUED
                    } else {
                        CANCELLED_NOT_QUEUED
                    };
                    for unprocessed in &pendings[index..] {
                        self.leases
                            .release_admission(unprocessed, Some(reason))
                            .await;
                    }
                    break;
                }
                Err(error) => {
                    tracing::error!(
                        "回放待整理文件失败：{}:{} - {error}",
                        admission.storage,
                        admission.src_path
                    );
                    if self
                        .leases
                        .owns(&admission.task_id, admission.lease_token.as_deref())
                    {
                        self.leases.postpone(&admission.task_id);
                        self.leases
                            .release_admission(admission, Some(&error.to_string()))
                            .await;
                    }
                }
            }
        }
        if stop.load(Ordering::SeqCst) {
            tracing::info!(
                "待整理文件回放收到关闭请求，已送入 {replayed} 个文件，其余登记保持待处理"
            );
        } else if interrupted() {
            tracing::info!("用户已停止整理队列，待整理文件回放中止，已送入 {replayed} 个文件");
        } else if replayed > 0 {
            tracing::info!("✓ 待整理文件回放完成，{replayed} 个文件已重新送入整理链");
        } else {
            tracing::warn!(
                "待整理文件回放未入队：claim {} 个，原因见前序日志与 transferpending.last_error",
                pendings.len()
            );
        }
        replayed
    }

    /// `__execution_replay_snapshot`：读取已认领任务的执行快照，任何步骤证据都先于源文件探测。
    async fn execution_snapshot(&self, task_id: &str) -> TransferResult<ExecutionSnapshot> {
        let Some(snapshot) = self.recovery.get_snapshot(task_id).await? else {
            return Err(TransferError::ExecutionConflict(
                "整理恢复状态不完整，请重新识别文件后再整理".into(),
            ));
        };
        if snapshot.state == "settling" && snapshot.checkpoint.is_none() {
            return Err(TransferError::ExecutionConflict(
                "整理任务记录不完整，请重新识别文件后再整理".into(),
            ));
        }
        Ok(snapshot)
    }

    async fn replay_one(
        &self,
        admission: &TransferAdmission,
        interrupted: &(dyn Fn() -> bool + Sync),
    ) -> TransferResult<Replayed> {
        let snapshot = self.execution_snapshot(&admission.task_id).await?;
        let use_frozen_source = admission.checkpoint.is_some()
            || snapshot.state != "not_started"
            || !snapshot.steps.is_empty();
        let (fileitem, should_discard) = if use_frozen_source {
            (
                Some(fileitem_from_payload(
                    &admission.planning_input.source_fileitem,
                )?),
                false,
            )
        } else {
            build_replay_fileitem(
                &admission.storage,
                &admission.src_path,
                Some(&admission.planning_input),
            )
            .await?
        };
        // stat 等 I/O 返回后重新检查，关闭或用户停止队列期间不得入队或注销尚未完成的登记。
        if interrupted() {
            return Ok(Replayed::Interrupted);
        }
        let Some(fileitem) = fileitem else {
            if should_discard {
                self.discard_vanished(admission).await?;
            } else {
                self.leases.postpone(&admission.task_id);
                self.leases
                    .release_admission(admission, Some(SOURCE_UNREADABLE))
                    .await;
            }
            return Ok(Replayed::Skipped);
        };
        if let Some(checkpoint) = admission.checkpoint.clone() {
            let mut task = planned_replay_task(fileitem, admission)?;
            self.leases.bind_claimed(&mut task, admission)?;
            task.bind_planning_input(checkpoint.planning_input.clone())?;
            task.bind_plan_checkpoint(checkpoint);
            if snapshot.state == "settling"
                && let Some(execution) = snapshot.checkpoint
            {
                task.bind_execution_checkpoint(execution);
            }
            restore_planned_task(&mut task)?;
            return Ok(self.queue_or_release(task, admission).await);
        }
        let input = &admission.planning_input;
        if input.meta.as_ref().is_some_and(|meta| !meta.is_empty())
            || input
                .mediainfo
                .as_ref()
                .is_some_and(|media| !media.is_empty())
            || !input.episodes_info.is_empty()
        {
            let mut task = accepted_replay_task(fileitem, admission)?;
            self.leases.bind_claimed(&mut task, admission)?;
            task.bind_planning_input(input.clone())?;
            if input
                .mediainfo
                .as_ref()
                .is_some_and(|media| !media.is_empty())
            {
                task.mark_planning_context_restored();
            }
            return Ok(self.queue_or_release(task, admission).await);
        }
        let kwargs = ReplayKwargs::from_input(input)?;
        self.sink
            .legacy(LegacyReplay {
                fileitem,
                admission: admission.clone(),
                kwargs,
            })
            .await;
        let lease_token = admission.lease_token.as_deref().unwrap_or_default();
        if self.leases.is_enqueued(&admission.task_id, lease_token) {
            return Ok(Replayed::Queued);
        }
        self.leases.postpone(&admission.task_id);
        self.leases
            .release_admission(admission, Some(LEGACY_NOT_QUEUED))
            .await;
        Ok(Replayed::Skipped)
    }

    async fn queue_or_release(
        &self,
        task: TransferTask,
        admission: &TransferAdmission,
    ) -> Replayed {
        if self.sink.queue(task).await {
            Replayed::Queued
        } else {
            self.leases.postpone(&admission.task_id);
            self.leases
                .release_admission(admission, Some(NOT_QUEUED))
                .await;
            Replayed::Skipped
        }
    }

    /// 源文件确认已消失：注销登记避免每次启动重复回放；CAS 被拒绝时保留登记并释放租约。
    async fn discard_vanished(&self, admission: &TransferAdmission) -> TransferResult<()> {
        let Some(lease_token) = admission.lease_token.as_deref() else {
            return Err(TransferError::lease_lost(format!(
                "恢复任务缺少 lease token：{}",
                admission.task_id
            )));
        };
        let discarded = self
            .leases
            .admissions()
            .abandon_unstarted(&admission.task_id, lease_token)
            .await?;
        if discarded > 0 {
            self.leases.forget(&admission.task_id, lease_token);
        } else {
            tracing::warn!("恢复任务终态注销被 CAS 拒绝：{}", admission.task_id);
            self.leases.postpone(&admission.task_id);
            self.leases
                .release_admission(admission, Some(VANISHED_STATE_CHANGED))
                .await;
        }
        Ok(())
    }
}

/// 后台恢复调度与租约续期（Python 的 `MoviePilot-TransferReplay` 与
/// `MoviePilot-TransferLeaseHeartbeat` 线程）。
///
/// 恢复任务立即扫描一次，之后每 15 秒或被 [`RecoveryRuntime::wake`] 唤醒时扫描；续期任务每 30
/// 秒续期本进程持有的全部租约。[`RecoveryRuntime::close`] 停止两者并释放剩余租约。
#[derive(Debug)]
pub struct RecoveryRuntime {
    stop: Arc<AtomicBool>,
    wakeup: Arc<Notify>,
    shutdown: watch::Sender<bool>,
    leases: TransferLeases,
    replay: JoinHandle<()>,
    heartbeat: JoinHandle<()>,
}

/// 等待关闭信号；发送端已丢弃时视为关闭。
async fn closed(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|closed| *closed).await;
}

impl RecoveryRuntime {
    /// 启动恢复与续期任务（须在 tokio 运行时内调用）。
    #[must_use]
    pub fn spawn<S: ReplaySink + 'static>(replayer: Arc<TransferReplayer<S>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wakeup = Arc::new(Notify::new());
        let (shutdown, receiver) = watch::channel(false);
        let leases = replayer.leases().clone();
        let replay = {
            let stop = stop.clone();
            let wakeup = wakeup.clone();
            let receiver = receiver.clone();
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    replayer.replay_pending(&stop).await;
                    tokio::select! {
                        () = wakeup.notified() => {}
                        // 空出执行名额就接着恢复下一个，不必等满轮询周期。
                        () = replayer.leases().freed() => {}
                        () = closed(receiver.clone()) => {}
                        () = tokio::time::sleep(Duration::from_secs(RECOVERY_POLL_INTERVAL_SECONDS)) => {}
                    }
                }
            })
        };
        let heartbeat = {
            let leases = leases.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = closed(receiver.clone()) => break,
                        () = tokio::time::sleep(Duration::from_secs(LEASE_HEARTBEAT_INTERVAL_SECONDS)) => {}
                    }
                    leases.heartbeat_owned().await;
                }
            })
        };
        Self {
            stop,
            wakeup,
            shutdown,
            leases,
            replay,
            heartbeat,
        }
    }

    /// 立即触发一次恢复扫描（入队补偿、租约过期接管）。
    pub fn wake(&self) {
        self.wakeup.notify_one();
    }

    /// 停止恢复与续期任务，等待其收敛后释放本进程仍持有的全部租约。
    pub async fn close(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.shutdown.send_replace(true);
        for handle in [self.replay, self.heartbeat] {
            if let Err(error) = handle.await {
                tracing::error!("整理恢复后台任务异常结束：{error}");
            }
        }
        self.leases.release_all(CLOSE_RELEASE_ERROR).await;
    }
}
