//! 下载成功结算的原子写入（Python `TransactionalChainDurableEventWriter.download_added` 与
//! `app/application/chain/events.py` 的 `download_added_event_key`、`download_effect_event_key`、
//! `snapshot_download_added`）。
//!
//! 一次结算在同一事务里写：下载历史与文件明细（[`mp_history::download_history::add`]），以及最多三条
//! Outbox 意图——`download.added`（插件 `DownloadAdded` 事件）、可选的 `download.added.notification`
//! （已渲染的下载通知）、`download.added.module`（下载后处理输入）。三条意图共用同一次事实标识：
//! 事实键 `download.added:{历史 ID}:{uuid4 十六进制}:v1`，效果键把前缀换成各自主题。
//!
//! 提交后只立即投递 `download.added`（先认领再执行，见 [`mp_outbox::deliver_outbox_effect`]）；通知与
//! 后处理留给 Outbox 分发器（处理器随 #56 登记）。投递失败不回滚已提交的业务，结果见
//! [`PostCommitReport`]。

use std::future::Future;

use jiff::Timestamp;
use mp_history::HistoryError;
use mp_history::download_history::{DownloadFileWrite, DownloadHistoryWrite};
use mp_outbox::{
    DOWNLOAD_ADDED_TOPIC, DOWNLOAD_MODULE_TOPIC, DOWNLOAD_NOTIFICATION_TOPIC, DeliverOutcome,
    EffectResult, OutboxError, OutboxIntent, OutboxStore,
};
use mp_runtime::clock::{Clock, truncate_micros};
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};

/// 下载事实键前缀。
pub const DOWNLOAD_ADDED_EVENT_PREFIX: &str = "download.added:";

/// 结算错误。
#[derive(Debug, thiserror::Error)]
pub enum SettlementError {
    /// 历史与文件写入失败。
    #[error(transparent)]
    History(#[from] HistoryError),
    /// Outbox 暂存失败。
    #[error(transparent)]
    Outbox(#[from] OutboxError),
    /// 事务开启或提交失败。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// 事实键或效果键无效。
    #[error("{0}")]
    Invalid(String),
}

/// 一次下载事实的标识来源（Python `uuid4().hex`）。
pub trait Occurrence: Send + Sync {
    /// 32 位小写十六进制。
    fn next_hex(&self) -> String;
}

/// 随机 UUID4 标识。
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomOccurrence;

impl Occurrence for RandomOccurrence {
    fn next_hex(&self) -> String {
        let mut bytes = [0_u8; 16];
        if getrandom::fill(&mut bytes).is_err() {
            let nanos = Timestamp::now().as_nanosecond().to_le_bytes();
            bytes.copy_from_slice(&nanos);
        }
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        hex::encode(bytes)
    }
}

impl<F> Occurrence for F
where
    F: Fn() -> String + Send + Sync,
{
    fn next_hex(&self) -> String {
        self()
    }
}

/// 下载事实键（Python `download_added_event_key`）。
#[must_use]
pub fn download_added_event_key(history_id: i32, occurrence: &str) -> String {
    format!("{DOWNLOAD_ADDED_EVENT_PREFIX}{history_id}:{occurrence}:v1")
}

/// 由事实键派生具名效果键（Python `download_effect_event_key`）。
///
/// # Errors
///
/// 事实键不以 `download.added:` 开头。
pub fn download_effect_event_key(event_key: &str, topic: &str) -> Result<String, SettlementError> {
    let rest = event_key
        .strip_prefix(DOWNLOAD_ADDED_EVENT_PREFIX)
        .ok_or_else(|| {
            SettlementError::Invalid("下载效果键必须由 DownloadAdded 事实键派生".into())
        })?;
    Ok(format!("{topic}:{rest}"))
}

/// `DownloadAdded` 事件的字段（Python `DownloadHistoryOwner` 构造的 `event_payload`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadAddedEvent {
    /// 下载器任务哈希。
    pub hash: Option<String>,
    /// 下载上下文快照（`Context.to_dict()`）。
    pub context: Value,
    /// 用户名。
    pub username: Option<String>,
    /// 实际下载器。
    pub downloader: Option<String>,
    /// 本次下载的集号（请求集号或标题元数据的集号）。
    pub episodes: Vec<i64>,
    /// 下载来源。
    pub source: Option<String>,
    /// 任务动作（`DownloadTaskAction` 取值）。
    pub task_action: String,
}

impl DownloadAddedEvent {
    /// 事件载荷（Python `snapshot_download_added`；插件收到的事件与 Outbox 快照同形），末尾带幂等键。
    #[must_use]
    pub fn payload(&self, idempotency_key: &str) -> Map<String, Value> {
        let text = |value: &Option<String>| value.as_deref().map_or(Value::Null, Value::from);
        let mut out = Map::new();
        out.insert("hash".into(), text(&self.hash));
        out.insert("context".into(), self.context.clone());
        out.insert("username".into(), text(&self.username));
        out.insert("downloader".into(), text(&self.downloader));
        out.insert(
            "episodes".into(),
            Value::Array(self.episodes.iter().copied().map(Value::from).collect()),
        );
        out.insert("source".into(), text(&self.source));
        out.insert("task_action".into(), Value::from(self.task_action.as_str()));
        out.insert("idempotency_key".into(), Value::from(idempotency_key));
        out
    }
}

/// 一次下载成功结算的完整输入。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadAddedSettlement {
    /// 下载历史。
    pub history: DownloadHistoryWrite,
    /// 文件明细（可为空）。
    pub files: Vec<DownloadFileWrite>,
    /// 插件事件字段。
    pub event: DownloadAddedEvent,
    /// 已渲染通知快照（Python `snapshot_download_notification`）；不通知时为 `None`。
    pub notification: Option<Map<String, Value>>,
    /// 下载后处理输入快照（Python `snapshot_download_processing`）。
    pub processing: Map<String, Value>,
}

/// 已在调用方事务内暂存的结算。
#[derive(Debug, Clone, PartialEq)]
pub struct StagedDownloadAdded {
    /// 新历史主键。
    pub history_id: i32,
    /// 事实键（同时是插件事件的 `idempotency_key`）。
    pub event_key: String,
    /// 提交后立即投递的插件事件载荷。
    pub event_payload: Map<String, Value>,
    /// 按暂存顺序排列的意图：事件、可选通知、后处理。
    pub intents: Vec<OutboxIntent>,
}

/// 按同一次事实构造三条意图（Python `build_effects`）。
///
/// # Errors
///
/// 意图事件键重复（Python `同一事务不能暂存重复的 outbox event key`）。
pub fn download_added_intents(
    history_id: i32,
    occurrence: &str,
    settlement: &DownloadAddedSettlement,
) -> Result<StagedDownloadAdded, SettlementError> {
    let event_key = download_added_event_key(history_id, occurrence);
    let event_payload = settlement.event.payload(&event_key);
    let mut intents = vec![OutboxIntent::new(
        event_key.clone(),
        DOWNLOAD_ADDED_TOPIC,
        event_payload.clone(),
    )];
    if let Some(notification) = &settlement.notification {
        intents.push(OutboxIntent::new(
            download_effect_event_key(&event_key, DOWNLOAD_NOTIFICATION_TOPIC)?,
            DOWNLOAD_NOTIFICATION_TOPIC,
            notification.clone(),
        ));
    }
    intents.push(OutboxIntent::new(
        download_effect_event_key(&event_key, DOWNLOAD_MODULE_TOPIC)?,
        DOWNLOAD_MODULE_TOPIC,
        settlement.processing.clone(),
    ));
    for (index, intent) in intents.iter().enumerate() {
        if intents[..index]
            .iter()
            .any(|earlier| earlier.event_key == intent.event_key)
        {
            return Err(SettlementError::Invalid(
                "同一事务不能暂存重复的 outbox event key".into(),
            ));
        }
    }
    Ok(StagedDownloadAdded {
        history_id,
        event_key,
        event_payload,
        intents,
    })
}

/// 在调用方事务内写历史、文件明细并暂存三条意图；事务边界与提交由调用方决定。
///
/// # Errors
///
/// 历史或 Outbox 写入失败；调用方应回滚事务。
pub async fn stage_download_added(
    conn: &mut PgConnection,
    settlement: &DownloadAddedSettlement,
    occurrence: &dyn Occurrence,
    now: Timestamp,
) -> Result<StagedDownloadAdded, SettlementError> {
    let history_id =
        mp_history::download_history::add(conn, &settlement.history, &settlement.files).await?;
    let staged = download_added_intents(history_id, &occurrence.next_hex(), settlement)?;
    for intent in &staged.intents {
        mp_outbox::stage(conn, intent, now).await?;
    }
    Ok(staged)
}

/// 提交后投递的结果（Python `PostCommitResult`；有错误时 Python 抛 `PostCommitEffectError`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostCommitReport {
    /// 新历史主键。
    pub history_id: i32,
    /// 已完成的意图事件键。
    pub completed: Vec<String>,
    /// 留给分发器的意图事件键。
    pub pending: Vec<String>,
    /// 投递错误（副作用失败或认领、结算的数据库错误）。
    pub errors: Vec<String>,
}

/// 独立事务完成一次结算：写历史、文件与意图并提交，再立即投递 `download.added`（`publish` 返回
/// `Ok(true)` 表示已确认；Python 的 `publish` 无返回值即视为确认）。
///
/// # Errors
///
/// 业务事务失败（已回滚，什么都没写）；提交后的投递错误放在 [`PostCommitReport::errors`]。
pub async fn commit_download_added<F, Fut>(
    pool: &PgPool,
    store: &OutboxStore,
    clock: &dyn Clock,
    occurrence: &dyn Occurrence,
    settlement: &DownloadAddedSettlement,
    publish: F,
) -> Result<PostCommitReport, SettlementError>
where
    F: FnOnce(Map<String, Value>) -> Fut,
    Fut: Future<Output = EffectResult>,
{
    let mut tx = pool.begin().await?;
    let staged = match stage_download_added(
        &mut tx,
        settlement,
        occurrence,
        truncate_micros(clock.now()),
    )
    .await
    {
        Ok(staged) => staged,
        Err(error) => {
            tx.rollback().await?;
            return Err(error);
        }
    };
    tx.commit().await?;
    let mut pending: Vec<String> = staged
        .intents
        .iter()
        .map(|intent| intent.event_key.clone())
        .collect();
    let mut completed = Vec::new();
    let mut errors = Vec::new();
    let payload = staged.event_payload.clone();
    match mp_outbox::deliver_outbox_effect(store, &staged.event_key, clock, || publish(payload))
        .await
    {
        Ok(DeliverOutcome::Completed) => {
            pending.retain(|key| *key != staged.event_key);
            completed.push(staged.event_key.clone());
        }
        Ok(DeliverOutcome::NotClaimed | DeliverOutcome::Unconfirmed) => {}
        Err(Ok(text)) => errors.push(text),
        Err(Err(error)) => errors.push(error.to_string()),
    }
    Ok(PostCommitReport {
        history_id: staged.history_id,
        completed,
        pending,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_keys_follow_python() {
        let key = download_added_event_key(12, "ab");
        assert_eq!(key, "download.added:12:ab:v1");
        assert_eq!(
            download_effect_event_key(&key, DOWNLOAD_MODULE_TOPIC).unwrap(),
            "download.added.module:12:ab:v1"
        );
        assert!(download_effect_event_key("transfer.completed:1", DOWNLOAD_MODULE_TOPIC).is_err());
        let hex = RandomOccurrence.next_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(&hex[12..13], "4");
    }
}
