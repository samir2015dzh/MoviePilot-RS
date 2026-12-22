//! 整理终态的 `transfer.*` 结果事件（Python `app/chain/transfer/settlement.py` 的
//! `_durable_transfer_event`、`_transfer_result_payload`，`app/application/chain/events.py` 的
//! `transfer_result_event_key`、`snapshot_transfer_result`，以及
//! `TransactionalChainDurableEventWriter.transfer_result` 的事件暂存）。
//!
//! [`TransferResultEffects`] 实现 `mp-transfer-exec` 的结算附加写入：在结算事务内按整理结果选择主题、
//! 生成可恢复快照并经 `mp_outbox::stage` 暂存，暂存失败时整笔结算回滚；事件键重复（并发结算）按唯一
//! 约束冲突交回结算的回执重放。

use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};

use mp_history::HistoryClock;
use mp_meta::MetaInfo;
use mp_outbox::{
    AUDIO_TRANSFER_COMPLETED_TOPIC, AUDIO_TRANSFER_FAILED_TOPIC, OutboxError, OutboxIntent,
    SUBTITLE_TRANSFER_COMPLETED_TOPIC, SUBTITLE_TRANSFER_FAILED_TOPIC, TRANSFER_COMPLETED_TOPIC,
    TRANSFER_FAILED_TOPIC,
};
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use mp_transfer::classification::apply_snapshot;
use mp_transfer::codec::JsonMap;
use mp_transfer::error::{TransferError, TransferResult};
use mp_transfer::model::TransferPlanCheckpoint;
use mp_transfer::snapshot::{
    episodes_dump, media_to_dict, meta_jsonable, meta_to_dict, restore_media, restore_meta,
};
use mp_transfer_exec::error::{ExecError, ExecResult};
use mp_transfer_exec::plan::PlanView;
use mp_transfer_exec::settlement::{SettlementEffects, SettlementEventContext, StagedSettlement};
use mp_transfer_exec::transferinfo::item_json;
use serde_json::{Map, Value};
use sqlx::PgConnection;

/// 区分媒体、字幕与音轨文件的扩展名（`runtime_config` 的 `video_extensions`、`subtitle_extensions`、
/// `audio_extensions`，即 `RMT_MEDIAEXT`、`RMT_SUBEXT`、`RMT_AUDIOEXT`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResultExtensions {
    /// 媒体文件扩展名（含点）。
    pub media: Vec<String>,
    /// 字幕扩展名。
    pub subtitle: Vec<String>,
    /// 外挂音轨扩展名。
    pub audio: Vec<String>,
}

impl ResultExtensions {
    /// 从运行配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            media: settings.rmt_mediaext.clone(),
            subtitle: settings.rmt_subext.clone(),
            audio: settings.rmt_audioext.clone(),
        }
    }

    /// `.{extension.lower()}` 是否在列表中；没有扩展名时为否。
    fn contains(list: &[String], fileitem: &FileItem) -> bool {
        let Some(extension) = fileitem
            .extension
            .as_deref()
            .map(OsStr::to_string_lossy)
            .filter(|e| !e.is_empty())
        else {
            return false;
        };
        let wanted = format!(".{}", extension.to_lowercase());
        list.contains(&wanted)
    }
}

/// 蓝光目录判定（`StorageChain.is_bluray_folder`）；目录类型的源文件项据此视为媒体文件。
pub type BlurayProbe = Arc<dyn Fn(&FileItem) -> bool + Send + Sync>;

/// 本地存储的蓝光目录判定：目录下存在 `BDMV` 或 `CERTIFICATE`（Rust 版整理只接入本地存储）。
#[must_use]
pub fn local_bluray_probe() -> BlurayProbe {
    Arc::new(|item: &FileItem| {
        if item.kind.as_deref() != Some("dir")
            || item.storage.as_deref().is_none_or(str::is_empty)
            || !item.has_path()
            || item.storage.as_deref() != Some("local")
        {
            return false;
        }
        let root = Path::new(item.path_os());
        ["BDMV", "CERTIFICATE"]
            .iter()
            .any(|name| root.join(name).exists())
    })
}

/// `_durable_transfer_event` 的主题：成功按媒体、字幕、音轨选择完成主题（其余文件不登记事件），失败同理
/// 选择失败主题。
#[must_use]
pub fn durable_transfer_topic(
    fileitem: &FileItem,
    success: bool,
    extensions: &ResultExtensions,
    is_bluray: &dyn Fn(&FileItem) -> bool,
) -> Option<&'static str> {
    let is_media = if fileitem.kind.as_deref() == Some("dir") {
        is_bluray(fileitem)
    } else {
        ResultExtensions::contains(&extensions.media, fileitem)
    };
    let (media, subtitle, audio) = if success {
        (
            TRANSFER_COMPLETED_TOPIC,
            SUBTITLE_TRANSFER_COMPLETED_TOPIC,
            AUDIO_TRANSFER_COMPLETED_TOPIC,
        )
    } else {
        (
            TRANSFER_FAILED_TOPIC,
            SUBTITLE_TRANSFER_FAILED_TOPIC,
            AUDIO_TRANSFER_FAILED_TOPIC,
        )
    };
    if is_media {
        Some(media)
    } else if ResultExtensions::contains(&extensions.subtitle, fileitem) {
        Some(subtitle)
    } else if ResultExtensions::contains(&extensions.audio, fileitem) {
        Some(audio)
    } else {
        None
    }
}

/// `__default_callback` 选择的结果主题：覆盖裁定不覆盖不登记事件；成功只在有目标文件时登记。
#[must_use]
pub fn settlement_topic(
    event: &SettlementEventContext,
    extensions: &ResultExtensions,
    is_bluray: &dyn Fn(&FileItem) -> bool,
) -> Option<&'static str> {
    let info = &event.transferinfo;
    if !info.success && event.overwrite_declined {
        return None;
    }
    if info.success && info.target_item.is_none() {
        return None;
    }
    durable_transfer_topic(&event.fileitem, info.success, extensions, is_bluray)
}

/// `transfer_result_event_key(settlement=...)`：任务结算的确定性幂等键。
#[must_use]
pub fn transfer_result_event_key(task_id: &str, settlement_revision: i32, outcome: &str) -> String {
    format!("transfer.result:{task_id}:{settlement_revision}:{outcome}:v1")
}

/// 按冻结检查点恢复的任务事实（`restore_planned_task` 覆盖的 `TransferTask` 字段）。
#[derive(Debug, Clone)]
pub struct RestoredTask {
    /// 完整检查点。
    pub checkpoint: TransferPlanCheckpoint,
    /// 元数据；规划拒绝且未解析时为空。
    pub meta: Option<MetaInfo>,
    /// 恢复元数据所用的持久快照。
    pub meta_payload: Option<JsonMap>,
    /// 已识别媒体（已套用冻结分类）；规划拒绝且未识别时为空。
    pub mediainfo: Option<MediaInfo>,
    /// 剧集详情快照。
    pub episodes_info: Vec<JsonMap>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 目标根路径。
    pub target_path: Option<String>,
}

impl RestoredTask {
    /// `restore_planned_task`：旧插件调用快照优先，否则取检查点的已解析元数据与媒体；结算总是在
    /// 持久计划上恢复（Python 回放路径的任务初始没有元数据与媒体）。
    ///
    /// # Errors
    ///
    /// 检查点无法解析，或未被规划拒绝却缺少元数据、媒体快照时返回错误。
    pub fn restore(plan: &PlanView) -> TransferResult<Self> {
        let checkpoint = TransferPlanCheckpoint::from_payload(&plan.payload)?;
        if let Some(invocation) = &checkpoint.provider_invocation {
            let kind = invocation.meta_kind.clone().map(Value::String);
            let meta = restore_meta(invocation.meta.as_ref(), kind.as_ref())?;
            let media = restore_media(invocation.mediainfo.as_ref())?;
            return Ok(Self {
                meta: Some(meta),
                meta_payload: invocation.meta.clone(),
                mediainfo: Some(apply_snapshot(&media, &checkpoint.classification_snapshot)),
                episodes_info: episodes_dump(&invocation.episodes_info)?,
                target_storage: invocation.target_storage.clone(),
                target_path: invocation
                    .target_path
                    .clone()
                    .filter(|path| !path.is_empty()),
                checkpoint,
            });
        }
        let rejected = checkpoint.rejection_error.is_some();
        let meta_payload = checkpoint.resolved_meta.clone().filter(|m| !m.is_empty());
        let meta = match meta_payload.as_ref() {
            Some(meta) => {
                let kind = checkpoint.resolved_meta_kind.clone().map(Value::String);
                Some(restore_meta(Some(meta), kind.as_ref())?)
            }
            None if !rejected => {
                return Err(TransferError::planning_state(
                    "整理计划检查点缺少已解析元数据",
                ));
            }
            None => None,
        };
        let mediainfo = match checkpoint
            .resolved_mediainfo
            .as_ref()
            .filter(|m| !m.is_empty())
        {
            Some(media) => {
                let media = restore_media(Some(media))?;
                Some(apply_snapshot(&media, &checkpoint.classification_snapshot))
            }
            None if !rejected => {
                return Err(TransferError::planning_state(
                    "整理计划检查点缺少已识别媒体信息",
                ));
            }
            None => None,
        };
        Ok(Self {
            meta,
            meta_payload,
            mediainfo,
            episodes_info: episodes_dump(&checkpoint.resolved_episodes_info)?,
            target_storage: checkpoint.target_storage.clone(),
            target_path: checkpoint.root_target_path.clone(),
            checkpoint,
        })
    }

    /// 恢复后元数据的 `meta.to_dict()`（见 [`restored_meta_dict`]）。
    #[must_use]
    pub fn meta_dict(&self) -> Option<Map<String, Value>> {
        let meta = self.meta.as_ref()?;
        Some(match self.meta_payload.as_ref() {
            Some(payload) => restored_meta_dict(payload, meta),
            None => meta_to_dict(meta),
        })
    }
}

/// 只读属性（Python `property` 且没有 setter），恢复时跳过。
const META_READONLY: [&str; 3] = ["season_episode", "edition", "episode_list"];

/// `name` 的 setter 是否写入中文名（否则写入英文名并清空中文名）。
fn name_sets_cn(value: &Value) -> bool {
    let mut probe = Map::new();
    probe.insert("name".into(), value.clone());
    restore_meta(Some(&probe), None)
        .ok()
        .is_some_and(|meta| meta_to_dict(&meta).get("cn_name") == Some(value))
}

/// 由快照恢复的元数据的 `meta.to_dict()`（`vars(self)` 加派生字段）。
///
/// 恢复时 `MetaVideo("")` 不设置实例属性，快照逐键 `setattr`：实例属性按快照键顺序出现（只读属性跳过，
/// `name` 经 setter 写入中文名或英文名），值为恢复后的值，未知键保留原值；随后 `type` 改写为取值，再追加
/// `season_episode`、`edition`、`name`、`episode_list`。
#[must_use]
pub fn restored_meta_dict(payload: &JsonMap, meta: &MetaInfo) -> Map<String, Value> {
    let full = meta_to_dict(meta);
    let jsonable = meta_jsonable(meta);
    let mut out = Map::new();
    for (key, raw) in payload {
        let key = key.as_str();
        if META_READONLY.contains(&key) {
            continue;
        }
        if key == "name" {
            let fields: &[&str] = if name_sets_cn(raw) {
                &["cn_name"]
            } else {
                &["en_name", "cn_name"]
            };
            for field in fields {
                if !out.contains_key(*field) {
                    out.insert(
                        (*field).to_owned(),
                        full.get(*field).cloned().unwrap_or(Value::Null),
                    );
                }
            }
            continue;
        }
        let value = jsonable
            .get(key)
            .or_else(|| full.get(key))
            .cloned()
            .unwrap_or_else(|| raw.clone());
        out.insert(key.to_owned(), value);
    }
    for key in ["type", "season_episode", "edition", "name", "episode_list"] {
        out.insert(
            key.to_owned(),
            full.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    out
}

/// 规划输入 `options` 中的原值（`task.downloader`、`task.download_hash`、`task.username`）。
#[must_use]
pub fn planning_option(plan: &PlanView, key: &str) -> Value {
    plan.planning_input
        .get("options")
        .and_then(Value::as_object)
        .and_then(|options| options.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

/// `snapshot_transfer_result(_transfer_result_payload(...))`：插件旧对象字段的可恢复 JSON 快照，附历史主键
/// 与幂等键。
#[must_use]
pub fn transfer_result_payload(
    event: &SettlementEventContext,
    restored: &RestoredTask,
    history_id: i32,
    event_key: &str,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("fileitem".into(), item_json(&event.fileitem));
    out.insert(
        "meta".into(),
        restored.meta_dict().map_or(Value::Null, Value::Object),
    );
    out.insert(
        "mediainfo".into(),
        restored
            .mediainfo
            .as_ref()
            .map_or(Value::Null, |media| Value::Object(media_to_dict(media))),
    );
    out.insert("transferinfo".into(), event.transferinfo.to_json());
    out.insert(
        "downloader".into(),
        planning_option(&event.plan, "downloader"),
    );
    out.insert(
        "download_hash".into(),
        planning_option(&event.plan, "download_hash"),
    );
    out.insert("transfer_history_id".into(), Value::from(history_id));
    out.insert(
        "idempotency_key".into(),
        Value::String(event_key.to_owned()),
    );
    out
}

/// 一次结算的身份（`TransferResultSettlement` 的任务与结果，及结算回执的历史与修订号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettlementIdentity<'a> {
    /// 任务标识。
    pub task_id: &'a str,
    /// 暂存的整理历史主键。
    pub history_id: i32,
    /// 本次结算修订号。
    pub settlement_revision: i32,
    /// 结算方向（`succeeded`、`failed`）。
    pub outcome: &'a str,
}

/// 结果事件意图；不登记事件（覆盖裁定不覆盖、无目标文件或非媒体文件）时为空。
///
/// # Errors
///
/// 需要登记事件但冻结检查点无法恢复元数据或媒体时返回错误。
pub fn result_intent(
    event: &SettlementEventContext,
    settlement: SettlementIdentity<'_>,
    extensions: &ResultExtensions,
    is_bluray: &dyn Fn(&FileItem) -> bool,
) -> TransferResult<Option<OutboxIntent>> {
    let Some(topic) = settlement_topic(event, extensions, is_bluray) else {
        return Ok(None);
    };
    let restored = RestoredTask::restore(&event.plan)?;
    let key = transfer_result_event_key(
        settlement.task_id,
        settlement.settlement_revision,
        settlement.outcome,
    );
    let payload = transfer_result_payload(event, &restored, settlement.history_id, &key);
    Ok(Some(OutboxIntent::new(key, topic, payload)))
}

/// 结算对应的结果事件意图；结算没有事件上下文时为空。
///
/// # Errors
///
/// 同 [`result_intent`]。
pub fn transfer_result_intent(
    staged: &StagedSettlement,
    extensions: &ResultExtensions,
    is_bluray: &dyn Fn(&FileItem) -> bool,
) -> TransferResult<Option<OutboxIntent>> {
    let Some(event) = staged.event.as_ref() else {
        return Ok(None);
    };
    let identity = SettlementIdentity {
        task_id: &staged.command.task_id,
        history_id: staged.history.id,
        settlement_revision: staged.result.settlement_revision,
        outcome: staged.command.outcome.as_str(),
    };
    result_intent(event, identity, extensions, is_bluray)
}

/// 结算事务内暂存 `transfer.*` 结果事件的附加写入。
#[derive(Clone)]
pub struct TransferResultEffects {
    extensions: Arc<RwLock<ResultExtensions>>,
    bluray: BlurayProbe,
    clock: HistoryClock,
}

impl std::fmt::Debug for TransferResultEffects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferResultEffects")
            .field("extensions", &self.extensions)
            .finish_non_exhaustive()
    }
}

impl TransferResultEffects {
    /// 以扩展名配置与时钟装配；目录按本地存储判定蓝光目录。
    #[must_use]
    pub fn new(extensions: ResultExtensions, clock: HistoryClock) -> Self {
        Self {
            extensions: Arc::new(RwLock::new(extensions)),
            bluray: local_bluray_probe(),
            clock,
        }
    }

    /// 换成新的扩展名配置，之后结算的事件按新配置分类。
    pub fn set_extensions(&self, extensions: ResultExtensions) {
        *self
            .extensions
            .write()
            .unwrap_or_else(PoisonError::into_inner) = extensions;
    }

    /// 替换蓝光目录判定。
    #[must_use]
    pub fn with_bluray_probe(mut self, probe: BlurayProbe) -> Self {
        self.bluray = probe;
        self
    }
}

impl SettlementEffects for TransferResultEffects {
    fn stage<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        staged: &'a StagedSettlement,
    ) -> Pin<Box<dyn Future<Output = ExecResult<()>> + Send + 'a>> {
        Box::pin(async move {
            let extensions = self
                .extensions
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let intent = transfer_result_intent(staged, &extensions, self.bluray.as_ref())
                .map_err(|error| ExecError::Invalid(error.to_string()))?;
            if let Some(intent) = intent {
                mp_outbox::stage(conn, &intent, self.clock.now())
                    .await
                    .map_err(|error| match error {
                        OutboxError::Db(error) => ExecError::Db(error),
                        other => ExecError::Runtime(other.to_string()),
                    })?;
            }
            Ok(())
        })
    }
}
