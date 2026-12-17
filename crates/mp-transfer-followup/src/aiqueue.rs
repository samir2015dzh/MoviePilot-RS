//! 整理失败 AI 队列（Python `app/application/transfer/aiqueue.py` 的 `TransferAiQueueService` 与
//! `app/db/adapters/transfer/aiqueue.py` 的 `TransactionalTransferAiQueueRepository`）。
//!
//! 队列只保存待处理的失败历史和租约状态。修正动作复用持久整理任务的重新规划，处理次数达到失败
//! 重试上限时转人工复核。持久化复用 `mp_history::aiqueue` 的连接版函数：入队、认领与回写在同一
//! 事务内写入队列记录并经 `mp_outbox::stage` 暂存状态变化的 webhook 意图，任一步失败整体回滚
//! （Python `TransactionalTransferAiQueueRepository` 在 `session.commit()` 前 `_stage`）。

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use mp_history::aiqueue::{
    self, AiQueueItem, AiQueueRepository, ClaimOutcome, STATUS_CLAIMED, STATUS_DECLINED,
    STATUS_MANUAL_REVIEW, STATUS_PENDING, STATUS_RESOLVED, Settlement,
};
use mp_history::recovery::ReplanRequest;
use mp_history::retry::clamp_max_failed_retries;
use mp_history::{
    FailedRetryCache, HistoryClock, RetryPolicy, TransferHistorySnapshot, transfer_history,
};
use mp_outbox::{
    OutboxIntent, WEBHOOK_EVENT_AI_QUEUE_ENQUEUED, WEBHOOK_EVENT_AI_QUEUE_MANUAL_REVIEW,
    build_webhook_intent, utc_now_text,
};
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};

use crate::error::{AiQueueError, AiQueueResult};
use crate::execution::{TransferExecutionPort, ai_takeover_rejection, rejection_message};

/// 全部队列状态（`TRANSFER_AI_QUEUE_STATUSES`）。
pub const TRANSFER_AI_QUEUE_STATUSES: [&str; 5] = [
    STATUS_PENDING,
    STATUS_CLAIMED,
    STATUS_RESOLVED,
    STATUS_DECLINED,
    STATUS_MANUAL_REVIEW,
];
/// 重新规划。
pub const ACTION_REPLAN: &str = "replan";
/// 放弃处理。
pub const ACTION_SKIP: &str = "skip";
/// 转人工复核。
pub const ACTION_MANUAL: &str = "manual";
/// 回写动作（`RESOLVE_ACTIONS`）。
pub const RESOLVE_ACTIONS: [&str; 3] = [ACTION_REPLAN, ACTION_SKIP, ACTION_MANUAL];
/// 默认租约秒数。
pub const DEFAULT_LEASE_SECONDS: i64 = 900;
/// 最短租约秒数。
pub const MIN_LEASE_SECONDS: i64 = 60;
/// 最长租约秒数。
pub const MAX_LEASE_SECONDS: i64 = 3600;
/// 重新规划的审计身份。
pub const REPLAN_REQUESTED_BY: &str = "transfer_ai_queue";
/// 认领令牌字节数（`secrets.token_urlsafe(24)`）。
pub const CLAIM_TOKEN_BYTES: usize = 24;

/// 条目是否处于待处理或已认领（`ACTIVE_STATUSES`）。
#[must_use]
pub fn is_active_status(status: &str) -> bool {
    status == STATUS_PENDING || status == STATUS_CLAIMED
}

/// 条目的 API 字典（`TransferAiQueueItem.to_dict`）。
#[must_use]
pub fn item_to_map(item: &AiQueueItem) -> Map<String, Value> {
    let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
    let mut out = Map::new();
    out.insert("id".into(), Value::from(item.id));
    out.insert("history_id".into(), Value::from(item.history_id));
    out.insert("task_id".into(), text(&item.task_id));
    out.insert(
        "settlement_revision".into(),
        item.settlement_revision.map_or(Value::Null, Value::from),
    );
    out.insert("status".into(), Value::String(item.status.clone()));
    out.insert("origin".into(), Value::String(item.origin.clone()));
    out.insert("attempts".into(), Value::from(item.attempts));
    out.insert("claim_owner".into(), text(&item.claim_owner));
    out.insert("claim_expires_at".into(), text(&item.claim_expires_at));
    out.insert("last_action".into(), text(&item.last_action));
    out.insert("last_message".into(), text(&item.last_message));
    out.insert("created_at".into(), Value::String(item.created_at.clone()));
    out.insert("updated_at".into(), Value::String(item.updated_at.clone()));
    out
}

/// 外部 Agent 判断失败原因所需的历史字段（`_history_context`），不含文件清单等大字段。
#[must_use]
pub fn history_context(history: &TransferHistorySnapshot) -> Map<String, Value> {
    let row = &history.row;
    let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
    let mut out = Map::new();
    out.insert("id".into(), Value::from(row.id));
    out.insert("transfer_task_id".into(), text(&row.transfer_task_id));
    out.insert(
        "transfer_settlement_revision".into(),
        row.transfer_settlement_revision
            .map_or(Value::Null, Value::from),
    );
    out.insert("title".into(), text(&row.title));
    out.insert("year".into(), text(&row.year));
    out.insert("type".into(), text(&row.media_type));
    out.insert("category".into(), text(&row.category));
    out.insert("seasons".into(), text(&row.seasons));
    out.insert("episodes".into(), text(&row.episodes));
    out.insert("media_source".into(), text(&row.media_source));
    out.insert("media_id".into(), text(&row.media_id));
    out.insert("src".into(), text(&row.src));
    out.insert("src_storage".into(), Value::String(row.src_storage.clone()));
    out.insert("dest".into(), text(&row.dest));
    out.insert("dest_storage".into(), text(&row.dest_storage));
    out.insert("mode".into(), text(&row.mode));
    out.insert("downloader".into(), text(&row.downloader));
    out.insert("download_hash".into(), text(&row.download_hash));
    out.insert("errmsg".into(), text(&row.errmsg));
    out.insert("failure_stage".into(), text(&row.failure_stage));
    out.insert("retry_count".into(), Value::from(history.retry_count));
    out.insert("auto_paused".into(), Value::Bool(row.auto_paused));
    out.insert("date".into(), text(&row.date));
    out
}

/// 本次入队的结果（`TransferAiQueueEnqueueResult`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnqueueResult {
    /// 入队后的条目；被拒绝时为空。
    pub item: Option<AiQueueItem>,
    /// 条目当前是否处于待处理或已认领状态。
    pub queued: bool,
    /// 本次是否新建或重新激活了条目。
    pub created: bool,
    /// 结果说明。
    pub message: String,
}

/// 外部 Agent 核实后的媒体身份修正（`TransferAiQueueReplan`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiQueueReplan {
    /// 认领时条目的结算版本。
    pub settlement_revision: i64,
    /// 媒体来源（规范值）。
    pub media_source: String,
    /// 来源原生标识。
    pub media_id: String,
    /// `movie` 或 `tv`。
    pub media_type: String,
    /// 修正后的季号。
    pub season: Option<i64>,
    /// 修正后的单集集号。
    pub episode: Option<i64>,
}

/// 运行配置快照：失败重试上限（未钳制的原始值）与是否配置了出站 webhook。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiQueueSettings {
    /// `TRANSFER_MAX_FAILED_RETRIES` 原始值。
    pub max_failed_retries: i64,
    /// 是否配置了 `TRANSFER_WEBHOOK_URL`。
    pub webhook_enabled: bool,
}

impl AiQueueSettings {
    /// 从运行配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            max_failed_retries: settings.transfer_max_failed_retries,
            webhook_enabled: mp_outbox::WebhookConfig::from_settings(settings).is_some(),
        }
    }

    /// 钳制后的失败重试上限（`max_failed_retries()`）。
    #[must_use]
    pub fn max_failed_retries(self) -> i64 {
        clamp_max_failed_retries(self.max_failed_retries)
    }

    /// 处理次数上限（`max(1, max_failed_retries())`）。
    #[must_use]
    pub fn max_attempts(self) -> i64 {
        self.max_failed_retries().max(1)
    }
}

/// 运行配置来源。
pub type SettingsSource = Arc<dyn Fn() -> AiQueueSettings + Send + Sync>;
/// 认领令牌生成器。
pub type TokenSource = Arc<dyn Fn() -> String + Send + Sync>;

/// 回写计划（`TransferAiQueueSettlement`）：持久部分交给仓储，另带同一事务内暂存的 webhook 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SettlementPlan {
    settlement: Settlement,
    webhook: Option<&'static str>,
}

impl SettlementPlan {
    fn new(status: &str, action: &str, message: String) -> Self {
        Self {
            settlement: Settlement {
                status: status.to_owned(),
                attempts_increment: 0,
                action: action.to_owned(),
                message: Some(message),
            },
            webhook: None,
        }
    }

    fn message(&self) -> &str {
        self.settlement.message.as_deref().unwrap_or_default()
    }
}

/// 一次操作内固定的时刻与配置。
struct OpContext {
    now: Timestamp,
    now_text: String,
    settings: AiQueueSettings,
}

/// 队列用例：入队资格判断、认领、回写与上下文组装（`TransferAiQueueService`）。
#[derive(Clone)]
pub struct TransferAiQueueService {
    pool: PgPool,
    repository: AiQueueRepository,
    port: Arc<dyn TransferExecutionPort>,
    clock: HistoryClock,
    settings: SettingsSource,
    tokens: TokenSource,
    retry_cache: &'static FailedRetryCache,
}

impl std::fmt::Debug for TransferAiQueueService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferAiQueueService")
            .finish_non_exhaustive()
    }
}

impl TransferAiQueueService {
    /// 装配服务；令牌默认 `secrets.token_urlsafe(24)`，失败计数使用进程共享缓存。
    #[must_use]
    pub fn new(
        pool: PgPool,
        port: Arc<dyn TransferExecutionPort>,
        clock: HistoryClock,
        settings: SettingsSource,
    ) -> Self {
        Self {
            repository: AiQueueRepository::new(pool.clone()),
            pool,
            port,
            clock,
            settings,
            tokens: Arc::new(|| mp_config::token_urlsafe(CLAIM_TOKEN_BYTES)),
            retry_cache: FailedRetryCache::global(),
        }
    }

    /// 替换令牌生成器（契约回放使用确定性令牌）。
    #[must_use]
    pub fn with_tokens(mut self, tokens: TokenSource) -> Self {
        self.tokens = tokens;
        self
    }

    /// 替换失败计数缓存。
    #[must_use]
    pub fn with_retry_cache(mut self, cache: &'static FailedRetryCache) -> Self {
        self.retry_cache = cache;
        self
    }

    /// 连接池。
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    fn context(&self) -> OpContext {
        let now = self.clock.now();
        OpContext {
            now,
            now_text: utc_now_text(now),
            settings: (self.settings)(),
        }
    }

    async fn describe_in(
        &self,
        conn: &mut PgConnection,
        item: &AiQueueItem,
        settings: AiQueueSettings,
    ) -> AiQueueResult<Map<String, Value>> {
        let history = transfer_history::get(conn, item.history_id).await?;
        let policy = RetryPolicy::new(self.retry_cache, settings.max_failed_retries);
        let mut payload = item_to_map(item);
        payload.insert("max_attempts".into(), Value::from(settings.max_attempts()));
        match history {
            Some(row) => {
                let snapshot = TransferHistorySnapshot::project(row, &policy);
                payload.insert("history".into(), Value::Object(history_context(&snapshot)));
                payload.insert(
                    "remaining_retry_budget".into(),
                    Value::from((settings.max_failed_retries() - snapshot.retry_count).max(0)),
                );
            }
            None => {
                payload.insert("history".into(), Value::Null);
            }
        }
        Ok(payload)
    }

    /// 组装条目与失败历史上下文（`describe`），供列表、认领响应与 webhook 使用。
    pub async fn describe(&self, item: &AiQueueItem) -> AiQueueResult<Map<String, Value>> {
        let settings = (self.settings)();
        let mut conn = self.pool.acquire().await?;
        self.describe_in(&mut conn, item, settings).await
    }

    /// 在配置了 webhook 时用条目当前状态构造事件；幂等键绑定条目、结算版本与更新时间。
    async fn webhook_intent(
        &self,
        conn: &mut PgConnection,
        event: &str,
        item: &AiQueueItem,
        ctx: &OpContext,
    ) -> AiQueueResult<Option<OutboxIntent>> {
        if !ctx.settings.webhook_enabled {
            return Ok(None);
        }
        let revision = item
            .settlement_revision
            .map_or_else(|| "None".to_owned(), |r| r.to_string());
        let key = format!("{event}:{}:{revision}:{}", item.id, item.updated_at);
        let data = self.describe_in(conn, item, ctx.settings).await?;
        Ok(Some(build_webhook_intent(event, &key, data, ctx.now)))
    }

    /// 在调用方事务内暂存 webhook 意图（未配置 webhook 时不写）；失败时由调用方回滚整笔操作。
    async fn stage_webhook(
        &self,
        conn: &mut PgConnection,
        event: &str,
        item: &AiQueueItem,
        ctx: &OpContext,
    ) -> AiQueueResult<()> {
        if let Some(intent) = self.webhook_intent(conn, event, item, ctx).await? {
            mp_outbox::stage(conn, &intent, ctx.now).await?;
        }
        Ok(())
    }

    async fn history(&self, history_id: i64) -> AiQueueResult<Option<TransferHistorySnapshot>> {
        let Ok(id) = i32::try_from(history_id) else {
            return Ok(None);
        };
        let mut conn = self.pool.acquire().await?;
        let row = transfer_history::get(&mut conn, id).await?;
        let settings = (self.settings)();
        let policy = RetryPolicy::new(self.retry_cache, settings.max_failed_retries);
        Ok(row.map(|row| TransferHistorySnapshot::project(row, &policy)))
    }

    /// 将失败整理历史加入队列；任务状态不允许外部接管时拒绝（`enqueue`）。
    pub async fn enqueue(&self, history_id: i64, origin: &str) -> AiQueueResult<EnqueueResult> {
        let rejected = |message: String| EnqueueResult {
            item: None,
            queued: false,
            created: false,
            message,
        };
        let Some(history) = self.history(history_id).await? else {
            return Ok(rejected(format!("整理记录 #{history_id} 不存在")));
        };
        if history.status {
            return Ok(rejected(format!("整理记录 #{history_id} 已成功，无需处理")));
        }
        let task_id = history.row.transfer_task_id.clone();
        if let Some(rejection) =
            ai_takeover_rejection(history.id(), task_id.as_deref(), self.port.as_ref()).await?
        {
            return Ok(rejected(rejection.to_owned()));
        }
        let ctx = self.context();
        let mut tx = self.pool.begin().await?;
        let (item, activated) = aiqueue::enqueue(
            &mut tx,
            history.id(),
            task_id.as_deref(),
            history.row.transfer_settlement_revision,
            origin,
            &ctx.now_text,
        )
        .await?;
        if activated {
            self.stage_webhook(&mut tx, WEBHOOK_EVENT_AI_QUEUE_ENQUEUED, &item, &ctx)
                .await?;
        }
        tx.commit().await?;
        let queued = is_active_status(&item.status);
        let message = if queued {
            format!("整理记录 #{history_id} 已进入 AI 队列")
        } else if item.status == STATUS_MANUAL_REVIEW {
            format!("整理记录 #{history_id} 已转人工复核")
        } else {
            format!("整理记录 #{history_id} 已由 AI 队列处理（{}）", item.status)
        };
        Ok(EnqueueResult {
            item: Some(item),
            queued,
            created: activated,
            message,
        })
    }

    /// 按主键升序列出指定状态（为空不过滤）的条目及上下文（`list_items`），`since` 为排他游标。
    pub async fn list_items(
        &self,
        statuses: &[String],
        since: Option<i64>,
        limit: i64,
    ) -> AiQueueResult<Vec<Map<String, Value>>> {
        // 主键为 int4：游标大于其上限时没有更大的主键，小于其下限时等同不设游标。
        let since = match since {
            None => None,
            Some(since) => match i32::try_from(since) {
                Ok(since) => Some(since),
                Err(_) if since < 0 => None,
                Err(_) => return Ok(Vec::new()),
            },
        };
        let settings = (self.settings)();
        let items = self.repository.list_items(statuses, since, limit).await?;
        let mut conn = self.pool.acquire().await?;
        let mut out = Vec::with_capacity(items.len());
        for item in &items {
            out.push(self.describe_in(&mut conn, item, settings).await?);
        }
        Ok(out)
    }

    async fn require_item(&self, history_id: i64) -> AiQueueResult<AiQueueItem> {
        let missing = || AiQueueError::not_found(format!("整理记录 #{history_id} 不在 AI 队列中"));
        let id = i32::try_from(history_id).map_err(|_| missing())?;
        self.repository
            .get_by_history(id)
            .await?
            .ok_or_else(missing)
    }

    /// 以租约认领一条队列条目，并登记一次身份修正授权供后续重新规划消费（`claim`）。
    ///
    /// 租约过期后被重新认领计一次处理次数，达到上限时转人工复核；任务已不可接管时条目结为
    /// `superseded`。返回条目上下文加 `claim_token`。
    pub async fn claim(
        &self,
        history_id: i64,
        owner: Option<&str>,
        lease_seconds: i64,
    ) -> AiQueueResult<Map<String, Value>> {
        let item = self.require_item(history_id).await?;
        let ctx = self.context();
        let lease = lease_seconds.clamp(MIN_LEASE_SECONDS, MAX_LEASE_SECONDS);
        let expires_text = utc_now_text(ctx.now + SignedDuration::from_secs(lease));
        let max_attempts = i32::try_from(ctx.settings.max_attempts()).unwrap_or(i32::MAX);
        let mut token = || (self.tokens)();
        let mut tx = self.pool.begin().await?;
        let ClaimOutcome { claimed, escalated } = aiqueue::claim(
            &mut tx,
            Some(item.id),
            1,
            owner,
            &ctx.now_text,
            &expires_text,
            max_attempts,
            &mut token,
        )
        .await?;
        for item in &escalated {
            self.stage_webhook(&mut tx, WEBHOOK_EVENT_AI_QUEUE_MANUAL_REVIEW, item, &ctx)
                .await?;
        }
        tx.commit().await?;
        let Some((claimed, token)) = claimed.into_iter().next() else {
            return Err(AiQueueError::conflict(format!(
                "整理记录 #{history_id} 处理次数已达上限，已转人工复核"
            )));
        };
        if let Some(rejection) = ai_takeover_rejection(
            claimed.history_id,
            claimed.task_id.as_deref(),
            self.port.as_ref(),
        )
        .await?
        {
            let plan = SettlementPlan::new(STATUS_RESOLVED, "superseded", rejection.to_owned());
            let ctx = self.context();
            self.settle(
                claimed.id,
                &token,
                &format!("superseded:{token}"),
                &plan,
                |settled| {
                    let mut out = Map::new();
                    out.insert("item".into(), Value::Object(item_to_map(settled)));
                    out.insert("accepted".into(), Value::Bool(false));
                    out.insert("message".into(), Value::String(rejection.to_owned()));
                    out
                },
                &ctx,
            )
            .await?;
            return Err(AiQueueError::conflict(format!(
                "整理任务已不可由 AI 队列处理：{rejection}"
            )));
        }
        if let (Some(task_id), Some(revision)) = (
            claimed.task_id.as_deref().filter(|t| !t.is_empty()),
            claimed.settlement_revision.filter(|r| *r != 0),
        ) {
            self.port
                .grant_manual_identity_authorization(claimed.history_id, task_id, revision)
                .await?;
        }
        let mut out = self.describe(&claimed).await?;
        out.insert("claim_token".into(), Value::String(token));
        Ok(out)
    }

    /// 回写处理结果（`resolve`）：`replan` 复用持久任务重新规划，`skip` 标记放弃，`manual` 转人工复核。
    ///
    /// 同一幂等键重复提交时原样返回首次结果（附 `replayed: true`）；重新规划被拒绝计一次处理次数，
    /// 达到上限转人工复核。
    pub async fn resolve(
        &self,
        history_id: i64,
        claim_token: &str,
        idempotency_key: &str,
        action: &str,
        note: Option<&str>,
        replan: Option<&AiQueueReplan>,
    ) -> AiQueueResult<Map<String, Value>> {
        if !RESOLVE_ACTIONS.contains(&action) {
            return Err(AiQueueError::conflict(format!(
                "不支持的处理动作：{action}"
            )));
        }
        let item = self.require_item(history_id).await?;
        if let Some(mut replayed) = self.repository.replay(item.id, idempotency_key).await? {
            replayed.insert("replayed".into(), Value::Bool(true));
            return Ok(replayed);
        }
        if item.status != STATUS_CLAIMED {
            return Err(AiQueueError::conflict("条目未处于认领状态，请重新认领"));
        }
        let settings = (self.settings)();
        let plan = self
            .settlement_for(&item, action, note, replan, settings)
            .await?;
        let accepted = action != ACTION_REPLAN || plan.settlement.status == STATUS_RESOLVED;
        let ctx = self.context();
        self.settle(
            item.id,
            claim_token,
            idempotency_key,
            &plan,
            |settled| {
                let mut out = Map::new();
                out.insert("item".into(), Value::Object(item_to_map(settled)));
                out.insert("action".into(), Value::String(action.to_owned()));
                out.insert("accepted".into(), Value::Bool(accepted));
                out.insert("message".into(), Value::String(plan.message().to_owned()));
                out
            },
            &ctx,
        )
        .await
    }

    async fn settlement_for(
        &self,
        item: &AiQueueItem,
        action: &str,
        note: Option<&str>,
        replan: Option<&AiQueueReplan>,
        settings: AiQueueSettings,
    ) -> AiQueueResult<SettlementPlan> {
        let note = note.filter(|n| !n.is_empty());
        if action == ACTION_SKIP {
            return Ok(SettlementPlan::new(
                STATUS_DECLINED,
                ACTION_SKIP,
                note.unwrap_or("外部 Agent 放弃处理").to_owned(),
            ));
        }
        if action == ACTION_MANUAL {
            let mut plan = SettlementPlan::new(
                STATUS_MANUAL_REVIEW,
                ACTION_MANUAL,
                note.unwrap_or("外部 Agent 请求人工复核").to_owned(),
            );
            plan.webhook = Some(WEBHOOK_EVENT_AI_QUEUE_MANUAL_REVIEW);
            return Ok(plan);
        }
        let Some(replan) = replan else {
            return Err(AiQueueError::conflict(
                "replan 动作需要提供 settlement_revision、media_source、media_id 与 media_type",
            ));
        };
        let (Some(task_id), Some(revision)) = (
            item.task_id.as_deref().filter(|t| !t.is_empty()),
            item.settlement_revision,
        ) else {
            return Err(AiQueueError::conflict(
                "旧整理历史没有持久任务，不能自动重新规划，请改用 manual",
            ));
        };
        if replan.settlement_revision != i64::from(revision) {
            return Err(AiQueueError::conflict("整理历史结算版本已变化，请重新认领"));
        }
        let request = ReplanRequest {
            history_id: item.history_id,
            task_id: task_id.to_owned(),
            settlement_revision: revision,
            media_source: replan.media_source.clone(),
            media_id: replan.media_id.clone(),
            media_type: replan.media_type.clone(),
            season: replan.season,
            episode: replan.episode,
            requested_by: REPLAN_REQUESTED_BY.to_owned(),
        };
        let (accepted, message) = match self
            .port
            .request_replan(&request, settings.max_failed_retries)
            .await
        {
            Ok(outcome) => (outcome.accepted, outcome.message),
            Err(error) => match rejection_message(&error) {
                Some(message) => (false, message.to_owned()),
                None => return Err(error.into()),
            },
        };
        if accepted {
            let message = note
                .map(str::to_owned)
                .or_else(|| Some(message).filter(|m| !m.is_empty()))
                .unwrap_or_else(|| "已提交重新规划".to_owned());
            return Ok(SettlementPlan::new(STATUS_RESOLVED, ACTION_REPLAN, message));
        }
        if i64::from(item.attempts) + 1 >= settings.max_attempts() {
            let mut plan = SettlementPlan::new(
                STATUS_MANUAL_REVIEW,
                ACTION_REPLAN,
                format!("重新规划被拒绝且处理次数已达上限：{message}"),
            );
            plan.settlement.attempts_increment = 1;
            plan.webhook = Some(WEBHOOK_EVENT_AI_QUEUE_MANUAL_REVIEW);
            return Ok(plan);
        }
        let mut plan = SettlementPlan::new(
            STATUS_PENDING,
            ACTION_REPLAN,
            format!("重新规划被拒绝：{message}"),
        );
        plan.settlement.attempts_increment = 1;
        Ok(plan)
    }

    /// 校验租约令牌并写入新状态与幂等快照，同一事务内按计划暂存 webhook 意图（`settle`）。
    async fn settle(
        &self,
        item_id: i32,
        claim_token: &str,
        idempotency_key: &str,
        plan: &SettlementPlan,
        resolution: impl FnOnce(&AiQueueItem) -> Map<String, Value>,
        ctx: &OpContext,
    ) -> AiQueueResult<Map<String, Value>> {
        let mut settled = None;
        let mut tx = self.pool.begin().await?;
        let result = aiqueue::settle(
            &mut tx,
            item_id,
            claim_token,
            idempotency_key,
            &plan.settlement,
            |item| {
                settled = Some(item.clone());
                resolution(item)
            },
            &ctx.now_text,
        )
        .await?;
        if let (Some(event), Some(item)) = (plan.webhook, settled.as_ref()) {
            self.stage_webhook(&mut tx, event, item, ctx).await?;
        }
        tx.commit().await?;
        Ok(result)
    }
}
