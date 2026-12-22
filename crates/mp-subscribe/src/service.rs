//! 订阅写命令（Python `app/application/subscription/{write,mutation,delete,identity,complete}.py` 与
//! `app/db/adapters/subscription.py` 的新增事务）。
//!
//! 每个命令在一个事务里完成权限校验、业务写入、活动与 Outbox 意图暂存；提交后才按稳定事件键认领并发布。
//! 认领不到（被恢复流程接管）时留待恢复，不重复发布。
//!
//! 修改与删除先锁行再读取、校验和推导，使并发的修改、完成与删除串行生效：后到的一方看到先提交的结果，
//! 行已删除时按“不存在”返回。Python 以事务开始前读到的快照推导，并发时会丢失更新或抛出 `StaleDataError`。

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use mp_classify::model::Policy;
use mp_classify::reference::normalize_reference_payload;
use mp_core::pyjson::truncate_chars;
use mp_download::submission::context::{backdrop_image, poster_image};
use mp_filter::normalize_filter_pattern;
use mp_media::text::truthy;
use mp_outbox::{
    ClaimedOutboxMessage, DeliverOutcome, OUTBOX_LEASE_SECONDS, OutboxError, OutboxIntent,
    OutboxStore, SUBSCRIBE_ADDED_NOTIFICATION_TOPIC, SUBSCRIBE_ADDED_TOPIC,
    SUBSCRIBE_COMPLETED_NOTIFICATION_TOPIC, SUBSCRIBE_COMPLETED_TOPIC, SUBSCRIBE_DELETED_TOPIC,
    SUBSCRIBE_MODIFIED_TOPIC, deliver_outbox_effect,
};
use mp_recognize::MediaInfo;
use mp_recognize::identity::resolve_values;
use mp_runtime::clock::{Clock, truncate_micros};
use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};

use crate::activity::new_hex;
use crate::error::{SubscribeError, SubscribeResult};
use crate::lookup::BoxFuture;
use crate::model::{
    SubscriptionHistoryPatch, SubscriptionIdentity, SubscriptionPatch, SubscriptionSnapshot,
};
use crate::scope::subscription_log_scope;
use crate::{history, repository};

/// 订阅写操作的权限主体（Python `SubscriptionActor`、`SubscribeDeletionActor`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionActor {
    /// 本地用户名。
    pub name: String,
    /// 是否超级管理员。
    pub is_superuser: bool,
}

impl SubscriptionActor {
    /// 主体是否可访问归属于 `username` 的记录：管理员全部可访问，普通用户只能访问自己的；
    /// 没有归属的旧记录只能由管理员管理。
    #[must_use]
    pub fn can_access(&self, username: Option<&str>) -> bool {
        self.is_superuser || username.is_some_and(|name| !name.is_empty() && name == self.name)
    }
}

/// 提交后发布订阅事件的端口（Python `eventmanager.send_event`）；失败时意图转入可立即重试。
pub type PublishEvent =
    Arc<dyn Fn(EventType, &Map<String, Value>) -> Result<(), String> + Send + Sync>;

/// 当前活动分类策略的读取端口；不可用时为 `None`。
pub type PolicySource = Arc<dyn Fn() -> Option<Policy> + Send + Sync>;

/// 新增提交后的编排（Python `after_commit`），参数为订阅主键。
pub type AfterCommit<'a> = Box<dyn FnOnce(i64) -> BoxFuture<'a, Result<(), String>> + Send + 'a>;

/// 一次订阅变更前后的快照（Python `SubscriptionMutation`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionMutation {
    /// 更新后的快照。
    pub snapshot: SubscriptionSnapshot,
    /// 更新前的字段。
    pub old: Map<String, Value>,
    /// 更新后的字段。
    pub new: Map<String, Value>,
    /// 本次变更事件是否已发布。
    pub event_published: bool,
    /// 提交后仍等待投递的事件键。
    pub pending_effects: Vec<String>,
}

/// 修改结果。
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateOutcome<R = Infallible> {
    /// 订阅不存在、无权访问或已被并发删除。
    Missing,
    /// 载荷构造方拒绝本次修改；没有写入。
    Rejected(R),
    /// 已提交。
    Updated(Box<SubscriptionMutation>),
}

/// 删除结果（Python `SubscribeDeletionStatus`、`SubscribeHistoryDeletionStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionStatus {
    /// 已删除并提交。
    Deleted,
    /// 记录不存在。
    NotFound,
    /// 无权删除。
    Forbidden,
}

impl DeletionStatus {
    /// Python 状态文本。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::NotFound => "not_found",
            Self::Forbidden => "forbidden",
        }
    }
}

/// 完成时冻结的分类快照（Python `EffectiveClassificationSnapshot`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClassificationSnapshot {
    /// 稳定分类 ID。
    pub category_id: Option<String>,
    /// 相对路径快照。
    pub path: Option<String>,
    /// 命中的规则 ID。
    pub rule_id: Option<String>,
    /// 策略版本。
    pub policy_revision: Option<i64>,
    /// 分类选择依据。
    pub source: Option<String>,
}

/// 完成时随历史与事件一起冻结的事实。
#[derive(Debug, Clone, Copy)]
pub struct CompletionFacts<'a> {
    /// 媒体信息。
    pub media: &'a Map<String, Value>,
    /// 已渲染的通知快照；给出时同事务暂存通知意图。
    pub notification: Option<&'a Map<String, Value>>,
    /// 分类快照。
    pub classification: Option<&'a ClassificationSnapshot>,
}

/// 已暂存、待提交后投递的完成意图。
struct StagedCompletion {
    event: OutboxIntent,
    notification: Option<OutboxIntent>,
}

/// 一次新增请求。
pub struct CreateRequest<'a> {
    /// 查重身份。
    pub identity: SubscriptionIdentity,
    /// 写入字段。
    pub patch: SubscriptionPatch,
    /// 限定查重的用户；`None` 不限，空串跳过查重。
    pub username: Option<String>,
    /// 已渲染的通知快照；给出时同事务暂存通知意图。
    pub notification: Option<Map<String, Value>>,
    /// 本次创建事实的标识；省略时随机生成。
    pub occurrence_id: Option<String>,
    /// 提交后编排；执行成功后事件与通知意图一并结算。省略时两项意图留给恢复流程投递。
    pub after_commit: Option<AfterCommit<'a>>,
}

impl std::fmt::Debug for CreateRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateRequest")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// 身份不完整时的新增结果（Python `INCOMPLETE_IDENTITY`）。
pub const INCOMPLETE_IDENTITY: (i64, &str) =
    (0, "未识别到媒体信息，请检查媒体来源和媒体 ID 后重试");

/// 订阅事件键里的来源与标识：假值写作 `unknown`。
fn key_part<'a>(info: &'a Map<String, Value>, field: &str) -> &'a str {
    info.get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or("unknown")
}

/// 新增事件键（Python `subscription_added_event_key`）；通知键在其后加 `:notification`。
#[must_use]
pub fn added_event_key(subscribe_id: i64, info: &Map<String, Value>, occurrence: &str) -> String {
    format!(
        "subscribe.added:{subscribe_id}:{}:{}:{occurrence}:v1",
        key_part(info, "media_source"),
        key_part(info, "media_id")
    )
}

/// 完成事件键（Python `completion_event_key`）；通知键在其后加 `:notification`。
#[must_use]
pub fn completion_event_key(
    subscribe_id: i64,
    info: &Map<String, Value>,
    occurrence: &str,
) -> String {
    format!(
        "subscribe.complete:{subscribe_id}:{}:{}:{occurrence}:v1",
        key_part(info, "media_source"),
        key_part(info, "media_id")
    )
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `SubscribeModified` 事件载荷：`fields` 为新旧快照真实变化的字段，按名称排序。
fn modified_payload(
    subscribe_id: i64,
    scene: &str,
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    event_key: &str,
) -> Map<String, Value> {
    let mut fields: Vec<&String> = new
        .iter()
        .filter(|(name, value)| old.get(*name) != Some(value))
        .map(|(name, _)| name)
        .collect();
    fields.sort_unstable();
    object(json!({
        "subscribe_id": subscribe_id,
        "old_subscribe_info": old,
        "subscribe_info": new,
        "scene": scene,
        "fields": fields,
        "idempotency_key": event_key,
    }))
}

fn deleted_intent(snapshot: &SubscriptionSnapshot) -> OutboxIntent {
    let event_key = format!("subscribe.deleted:{}:{}:v1", snapshot.id, new_hex());
    let payload = object(json!({
        "subscribe_id": snapshot.id,
        "subscribe_info": snapshot.to_dict(),
        "idempotency_key": event_key,
    }));
    OutboxIntent::new(event_key, SUBSCRIBE_DELETED_TOPIC, payload)
}

fn notification_intent(event_key: &str, topic: &str, message: &Map<String, Value>) -> OutboxIntent {
    let key = format!("{event_key}:notification");
    let payload = object(json!({"idempotency_key": key, "message": message}));
    OutboxIntent::new(key, topic, payload)
}

/// 展开质量、分辨率、特效的短标签（Python `normalize_filter_payload`）。
fn normalize_filters(values: &mut Map<String, Value>) {
    for field in ["quality", "resolution", "effect"] {
        if let Some(slot) = values.get_mut(field)
            && let Some(text) = slot.as_str().filter(|text| !text.is_empty())
            && let Some(pattern) = normalize_filter_pattern(field, Some(text))
        {
            *slot = Value::from(pattern);
        }
    }
}

/// 订阅写命令的依赖。
#[derive(Clone)]
pub struct SubscriptionService {
    pool: PgPool,
    store: OutboxStore,
    clock: Arc<dyn Clock>,
    publish: PublishEvent,
    policy: PolicySource,
}

impl std::fmt::Debug for SubscriptionService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionService")
            .finish_non_exhaustive()
    }
}

impl SubscriptionService {
    /// 装配依赖。
    #[must_use]
    pub fn new(
        pool: PgPool,
        clock: Arc<dyn Clock>,
        publish: PublishEvent,
        policy: PolicySource,
    ) -> Self {
        Self {
            store: OutboxStore::new(pool.clone()),
            pool,
            clock,
            publish,
            policy,
        }
    }

    /// 当前时刻（截断到微秒）。
    pub(crate) fn now(&self) -> Timestamp {
        truncate_micros(self.clock.now())
    }

    /// 数据库连接池。
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 当前活动的二级分类策略；没有时为 `None`。
    pub(crate) fn active_policy(&self) -> Option<Policy> {
        (self.policy)()
    }

    /// 直接发布事件（提交后的编排用，不经 Outbox 认领）。
    pub(crate) fn publish_event(
        &self,
        kind: EventType,
        payload: &Map<String, Value>,
    ) -> Result<(), String> {
        (self.publish)(kind, payload)
    }

    /// 认领事件键并执行副作用；返回是否已确认完成。
    async fn deliver<F, Fut>(&self, event_key: &str, effect: F) -> SubscribeResult<bool>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<bool, String>>,
    {
        match deliver_outbox_effect(&self.store, event_key, self.clock.as_ref(), effect).await {
            Ok(outcome) => Ok(outcome == DeliverOutcome::Completed),
            Err(Ok(text)) => Err(SubscribeError::Effect(text)),
            Err(Err(error)) => Err(error.into()),
        }
    }

    async fn deliver_event(&self, kind: EventType, intent: &OutboxIntent) -> SubscribeResult<bool> {
        self.deliver(&intent.event_key, || async {
            (self.publish)(kind, &intent.payload).map(|()| true)
        })
        .await
    }

    // -----------------------------------------------------------------------
    // 新增
    // -----------------------------------------------------------------------

    /// 新增订阅：身份已存在时返回既有主键且不提交任何意图；实际新建时订阅、`created` 活动、事件意图与通知
    /// 意图在同一事务提交。返回订阅主键与结果说明。
    ///
    /// # Errors
    ///
    /// 写入失败（整个事务回滚），或提交后编排失败（业务已提交，意图转入可重试）。
    pub async fn create(&self, request: CreateRequest<'_>) -> SubscribeResult<(i64, &'static str)> {
        let CreateRequest {
            identity,
            patch,
            username,
            notification,
            occurrence_id,
            after_commit,
        } = request;
        let occurrence = occurrence_id.unwrap_or_else(new_hex);
        let notification = notification.filter(|message| !message.is_empty());
        let now = self.now();
        let mut tx = self.pool.begin().await?;
        let staged =
            repository::stage_add(&mut tx, &identity, &patch, username.as_deref(), now).await?;
        let subscribe_id = staged.subscribe_id;
        let event_key = added_event_key(subscribe_id, patch.values(), &occurrence);
        let mut keys = vec![event_key.clone()];
        let notification = notification.map(|message| {
            notification_intent(&event_key, SUBSCRIBE_ADDED_NOTIFICATION_TOPIC, &message)
        });
        keys.extend(notification.as_ref().map(|intent| intent.event_key.clone()));
        if staged.created {
            let payload = object(json!({
                "subscribe_id": subscribe_id,
                "idempotency_key": event_key,
                "username": username,
                "mediainfo": patch.values(),
            }));
            let event = OutboxIntent::new(event_key, SUBSCRIBE_ADDED_TOPIC, payload);
            mp_outbox::stage(&mut tx, &event, now).await?;
            if let Some(intent) = &notification {
                mp_outbox::stage(&mut tx, intent, now).await?;
            }
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        if subscribe_id != 0
            && let Some(after_commit) = after_commit
        {
            self.deliver_added(&keys, || after_commit(subscribe_id))
                .await?;
        }
        Ok((subscribe_id, staged.message))
    }

    /// 全量认领组合副作用；竞争丢失时释放已取得的租约（Python `_claim_added_effects`）。
    async fn claim_all(
        &self,
        keys: &[String],
        now: Timestamp,
    ) -> SubscribeResult<Option<Vec<ClaimedOutboxMessage>>> {
        let lease = now
            .checked_add(SignedDuration::from_secs(OUTBOX_LEASE_SECONDS))
            .unwrap_or(now);
        let mut claimed = Vec::new();
        for key in keys {
            if let Some(message) = self.store.claim_by_event_key(key, now, lease).await? {
                claimed.push(message);
                continue;
            }
            self.release(&claimed, now, "组合副作用由其他 owner 接管")
                .await?;
            return Ok(None);
        }
        Ok(Some(claimed))
    }

    async fn release(
        &self,
        claimed: &[ClaimedOutboxMessage],
        now: Timestamp,
        reason: &str,
    ) -> SubscribeResult<()> {
        for message in claimed {
            self.store
                .retry(message.message_id, message.attempt, now, reason, false)
                .await?;
        }
        Ok(())
    }

    /// 认领组合副作用，执行成功后逐条结算，失败时全部转入重试（Python `_deliver_added_effects`）。
    async fn deliver_added<F, Fut>(&self, keys: &[String], effect: F) -> SubscribeResult<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let now = self.now();
        let Some(claimed) = self.claim_all(keys, now).await? else {
            return Ok(());
        };
        if let Err(error) = effect().await {
            self.release(&claimed, now, truncate_chars(&error, 4000))
                .await?;
            return Err(SubscribeError::Effect(error));
        }
        for message in &claimed {
            if !self
                .store
                .complete(message.message_id, message.attempt, now)
                .await?
            {
                return Err(OutboxError::LeaseLost("订阅新增完成凭证已失效".into()).into());
            }
        }
        Ok(())
    }

    /// 把识别结果与订阅设置翻译为新增请求（Python `_translate`）：媒体字段以识别结果为准，
    /// `owner_scope` 为真时按 `username` 限定查重范围。媒体身份不完整时为 `None`。
    ///
    /// # Errors
    ///
    /// 分类引用无效，或设置含订阅表外的字段。
    pub fn translate(
        &self,
        media: &MediaInfo,
        mut settings: Map<String, Value>,
    ) -> SubscribeResult<Option<CreateRequest<'static>>> {
        let owner_scope = truthy(settings.shift_remove("owner_scope").as_ref());
        let username = settings
            .get("username")
            .and_then(Value::as_str)
            .filter(|_| owner_scope)
            .map(str::to_owned);
        let given = |field: &str| settings.get(field).filter(|value| !value.is_null());
        let resolved = if given("media_source").is_some() || given("media_id").is_some() {
            resolve_values(given("media_source"), given("media_id"))
        } else {
            resolve_values(media.get("media_source"), media.get("media_id"))
        };
        let Some((media_source, media_id)) = resolved else {
            return Ok(None);
        };
        let of_media = |field: &str| media.get(field).cloned().unwrap_or(Value::Null);
        let media_type = of_media("type");
        let episode_group = of_media("episode_group");
        let identity = SubscriptionIdentity {
            media_source: media_source.clone(),
            media_id: media_id.clone(),
            media_type: media_type.as_str().map(str::to_owned),
            season: settings.get("season").and_then(Value::as_i64),
            episode_group: episode_group.as_str().map(str::to_owned),
        };
        let mut values = self.normalize_payload(&settings, Some(&media_type))?;
        for (field, value) in [
            ("name", of_media("title")),
            ("year", of_media("year")),
            ("type", Value::from(media_type.as_str().unwrap_or(""))),
            ("media_source", Value::from(media_source)),
            ("media_id", Value::from(media_id)),
            ("episode_group", episode_group),
            ("poster", Value::from(poster_image(media))),
            ("backdrop", Value::from(backdrop_image(media))),
            ("vote", of_media("vote_average")),
            ("description", of_media("overview")),
        ] {
            values.insert(field.to_owned(), value);
        }
        Ok(Some(CreateRequest {
            identity,
            patch: SubscriptionPatch::new(values)?,
            username,
            notification: None,
            occurrence_id: None,
            after_commit: None,
        }))
    }

    fn normalize_payload(
        &self,
        payload: &Map<String, Value>,
        media_type: Option<&Value>,
    ) -> SubscribeResult<Map<String, Value>> {
        let policy = truthy(payload.get("media_category_id"))
            .then(|| (self.policy)())
            .flatten();
        let mut values = normalize_reference_payload(policy.as_ref(), payload, media_type)
            .map_err(SubscribeError::Invalid)?;
        normalize_filters(&mut values);
        Ok(values)
    }

    // -----------------------------------------------------------------------
    // 修改
    // -----------------------------------------------------------------------

    /// 规范化人工分类引用与筛选短标签并构造补丁；身份变化时同事务清除旧目标的下载与洗版事实
    /// （Python `_normalized_subscription_patch`）。
    fn update_patch(
        &self,
        current: &SubscriptionSnapshot,
        payload: &Map<String, Value>,
    ) -> SubscribeResult<SubscriptionPatch> {
        let old = current.to_dict();
        let mut values = self.normalize_payload(payload, old.get("type"))?;
        let identity_changed = [
            "type",
            "media_source",
            "media_id",
            "season",
            "episode_group",
        ]
        .iter()
        .any(|field| {
            payload
                .get(*field)
                .is_some_and(|v| old.get(*field) != Some(v))
        });
        if identity_changed {
            let total = payload
                .get("total_episode")
                .cloned()
                .unwrap_or_else(|| Value::from(current.total_episode));
            for (field, value) in [
                ("note", json!([])),
                ("episode_priority", json!({})),
                ("current_priority", Value::Null),
                ("lack_episode", total),
                ("last_update", Value::Null),
                ("last_search", Value::Null),
            ] {
                values.insert(field.to_owned(), value);
            }
        }
        SubscriptionPatch::new(values)
    }

    /// 修改订阅，并在同一事务暂存 `SubscribeModified` 意图（Python `SubscriptionMutationService.update`）。
    ///
    /// `build` 在取得行锁后以当前快照推导载荷，返回 `Err` 时放弃修改。
    ///
    /// # Errors
    ///
    /// 目标身份已属于另一订阅（[`SubscribeError::IdentityConflict`]）、分类引用无效、数据库错误（以上均回滚），
    /// 或提交后发布失败（业务已提交，意图转入可重试）。
    pub async fn update<R>(
        &self,
        subscribe_id: i64,
        actor: &SubscriptionActor,
        scene: &str,
        build: impl FnOnce(&SubscriptionSnapshot) -> Result<Map<String, Value>, R> + Send,
    ) -> SubscribeResult<UpdateOutcome<R>> {
        let now = self.now();
        let mut tx = self.pool.begin().await?;
        let Some(current) = repository::lock(&mut tx, subscribe_id)
            .await?
            .filter(|row| actor.can_access(row.username.as_deref()))
        else {
            return Ok(UpdateOutcome::Missing);
        };
        let payload = match build(&current) {
            Ok(payload) => payload,
            Err(reason) => return Ok(UpdateOutcome::Rejected(reason)),
        };
        let patch = self.update_patch(&current, &payload)?;
        let Some(updated) = repository::stage_update(&mut tx, &current, &patch, now).await? else {
            return Ok(UpdateOutcome::Missing);
        };
        let (old, new) = (current.to_dict(), updated.to_dict());
        let event_key = format!("subscribe.modified:{subscribe_id}:{scene}:{}:v1", new_hex());
        let intent = OutboxIntent::new(
            event_key.clone(),
            SUBSCRIBE_MODIFIED_TOPIC,
            modified_payload(subscribe_id, scene, &old, &new, &event_key),
        );
        mp_outbox::stage(&mut tx, &intent, now).await?;
        tx.commit().await?;

        let delivered = self
            .deliver_event(EventType::SubscribeModified, &intent)
            .await?;
        Ok(UpdateOutcome::Updated(Box::new(SubscriptionMutation {
            snapshot: updated,
            old,
            new,
            event_published: delivered,
            pending_effects: if delivered {
                Vec::new()
            } else {
                vec![event_key]
            },
        })))
    }

    /// 更新订阅状态（Python `update_status`）；订阅不存在或无权访问时为 `None`。
    ///
    /// # Errors
    ///
    /// 同 [`Self::update`]。
    pub async fn update_status(
        &self,
        subscribe_id: i64,
        state: &str,
        actor: &SubscriptionActor,
    ) -> SubscribeResult<Option<SubscriptionMutation>> {
        self.update_always(subscribe_id, actor, "status", |_| {
            object(json!({"state": state}))
        })
        .await
    }

    /// 重置订阅进度和手工集数标记（Python `reset`）；订阅不存在或无权访问时为 `None`，此时不写它的日志。
    ///
    /// # Errors
    ///
    /// 同 [`Self::update`]。
    pub async fn reset(
        &self,
        subscribe_id: i64,
        actor: &SubscriptionActor,
    ) -> SubscribeResult<Option<SubscriptionMutation>> {
        let run = async {
            let result = self
                .update_always(subscribe_id, actor, "reset", |current| {
                    object(json!({
                        "note": [],
                        "lack_episode": current.total_episode,
                        "current_priority": null,
                        "episode_priority": {},
                        "manual_total_episode": 0,
                        "state": "R",
                    }))
                })
                .await?;
            if result.is_some() {
                tracing::info!(
                    scope_only = true,
                    "订阅进度已重置，下次搜索将重新检查缺失内容"
                );
            }
            Ok(result)
        };
        subscription_log_scope(subscribe_id, "reset", None, run).await
    }

    async fn update_always(
        &self,
        subscribe_id: i64,
        actor: &SubscriptionActor,
        scene: &str,
        build: impl FnOnce(&SubscriptionSnapshot) -> Map<String, Value> + Send,
    ) -> SubscribeResult<Option<SubscriptionMutation>> {
        let outcome = self
            .update(subscribe_id, actor, scene, |row| {
                Ok::<_, Infallible>(build(row))
            })
            .await?;
        Ok(match outcome {
            UpdateOutcome::Updated(mutation) => Some(*mutation),
            UpdateOutcome::Missing => None,
            UpdateOutcome::Rejected(never) => match never {},
        })
    }

    // -----------------------------------------------------------------------
    // 删除
    // -----------------------------------------------------------------------

    /// 按权限删除订阅，提交后发布 `SubscribeDeleted`（Python `DeleteSubscribeCommand`）。
    ///
    /// # Errors
    ///
    /// 数据库错误（回滚），或提交后发布失败（删除已提交，意图转入可重试）。
    pub async fn delete(
        &self,
        subscribe_id: i64,
        actor: &SubscriptionActor,
    ) -> SubscribeResult<DeletionStatus> {
        let mut tx = self.pool.begin().await?;
        let Some(current) = repository::lock(&mut tx, subscribe_id).await? else {
            return Ok(DeletionStatus::NotFound);
        };
        if !actor.can_access(current.username.as_deref()) {
            return Ok(DeletionStatus::Forbidden);
        }
        let intent = self.stage_deletion(&mut tx, &current).await?;
        tx.commit().await?;
        self.deliver_event(EventType::SubscribeDeleted, &intent)
            .await?;
        Ok(DeletionStatus::Deleted)
    }

    async fn stage_deletion(
        &self,
        conn: &mut PgConnection,
        current: &SubscriptionSnapshot,
    ) -> SubscribeResult<OutboxIntent> {
        repository::stage_delete(conn, current.id).await?;
        let intent = deleted_intent(current);
        mp_outbox::stage(conn, &intent, self.now()).await?;
        Ok(intent)
    }

    /// 按媒体身份删除当前主体可访问的全部订阅，返回删除数量
    /// （Python `DeleteSubscriptionsByIdentityCommand`）。季号为 `None` 时不限季；
    /// 全部删除在同一事务提交，之后逐条发布，单条发布失败只记日志。
    ///
    /// # Errors
    ///
    /// 数据库错误（全部回滚）。
    pub async fn delete_by_identity(
        &self,
        media_source: &str,
        media_id: &str,
        season: Option<i64>,
        actor: &SubscriptionActor,
    ) -> SubscribeResult<usize> {
        let mut tx = self.pool.begin().await?;
        let rows =
            repository::lock_by_media_identity(&mut tx, media_source, media_id, season).await?;
        let mut intents = Vec::new();
        for row in rows
            .iter()
            .filter(|row| actor.can_access(row.username.as_deref()))
        {
            intents.push((row.id, self.stage_deletion(&mut tx, row).await?));
        }
        tx.commit().await?;
        for (subscribe_id, intent) in &intents {
            if let Err(error) = self
                .deliver_event(EventType::SubscribeDeleted, intent)
                .await
            {
                tracing::error!("发送订阅删除事件失败：{subscribe_id} - {error}");
            }
        }
        Ok(intents.len())
    }

    /// 删除当前主体可访问的订阅历史（Python `delete_history_with_status`）；不发布事件。
    ///
    /// # Errors
    ///
    /// 数据库错误（回滚）。
    pub async fn delete_history(
        &self,
        history_id: i64,
        actor: &SubscriptionActor,
    ) -> SubscribeResult<DeletionStatus> {
        let mut tx = self.pool.begin().await?;
        let Some(current) = history::lock(&mut tx, history_id).await? else {
            return Ok(DeletionStatus::NotFound);
        };
        if !actor.can_access(current.username.as_deref()) {
            return Ok(DeletionStatus::Forbidden);
        }
        history::stage_delete(&mut tx, history_id).await?;
        tx.commit().await?;
        Ok(DeletionStatus::Deleted)
    }

    // -----------------------------------------------------------------------
    // 完成
    // -----------------------------------------------------------------------

    /// 完成订阅（Python `CompleteSubscriptionCommand`）：同一事务写历史、删除订阅、暂存完成事件与通知；
    /// 提交后先执行通知，再发布 `SubscribeComplete`。
    ///
    /// `info` 为完成判定时的订阅快照，`notify` 发送通知；`notification` 给出时通知经 Outbox 认领后执行。
    ///
    /// # Errors
    ///
    /// 订阅已删除或活动归属键已变化（[`SubscribeError::CompletionConflict`]）、数据库错误（以上均回滚），
    /// 或提交后的通知、发布失败（完成已提交；通知失败时事件意图留给恢复流程）。
    pub async fn complete<F, Fut>(
        &self,
        subscribe_id: i64,
        info: &Map<String, Value>,
        media: &Map<String, Value>,
        notification: Option<&Map<String, Value>>,
        classification: Option<&ClassificationSnapshot>,
        notify: F,
    ) -> SubscribeResult<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let mut tx = self.pool.begin().await?;
        let facts = CompletionFacts {
            media,
            notification,
            classification,
        };
        let staged = self
            .stage_complete(&mut tx, subscribe_id, info.clone(), &facts)
            .await?;
        tx.commit().await?;
        self.deliver_completion(&staged, notify).await
    }

    /// 在行锁内按当前行完成订阅：`confirm` 以当前行复核完成判定，不成立时不写入并返回 `false`。
    ///
    /// 历史与完成事件取删除前的当前行；并发的重复完成只有先取得行锁的一方生效。
    ///
    /// # Errors
    ///
    /// 同 [`Self::complete`]；订阅已被删除或已由其他流程完成时为 [`SubscribeError::CompletionConflict`]。
    pub async fn complete_current<F, Fut>(
        &self,
        subscribe_id: i64,
        confirm: impl FnOnce(&SubscriptionSnapshot) -> bool + Send,
        facts: &CompletionFacts<'_>,
        notify: F,
    ) -> SubscribeResult<bool>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let mut tx = self.pool.begin().await?;
        let Some(current) = repository::lock(&mut tx, subscribe_id).await? else {
            return Err(SubscribeError::CompletionConflict(subscribe_id));
        };
        if !confirm(&current) {
            return Ok(false);
        }
        let staged = self
            .stage_complete(&mut tx, subscribe_id, current.to_dict(), facts)
            .await?;
        tx.commit().await?;
        self.deliver_completion(&staged, notify).await?;
        Ok(true)
    }

    /// 在调用方事务里写历史、删除订阅并暂存完成事件与通知意图。
    async fn stage_complete(
        &self,
        conn: &mut PgConnection,
        subscribe_id: i64,
        mut info: Map<String, Value>,
        facts: &CompletionFacts<'_>,
    ) -> SubscribeResult<StagedCompletion> {
        if let Some(snapshot) = facts.classification {
            info.extend(object(json!({
                "media_category_id": snapshot.category_id,
                "media_category": snapshot.path,
                "classification_rule_id": snapshot.rule_id,
                "classification_policy_revision": snapshot.policy_revision,
                "classification_source": snapshot.source,
            })));
        }
        let event_key = completion_event_key(subscribe_id, &info, &new_hex());
        let event = OutboxIntent::new(
            event_key.clone(),
            SUBSCRIBE_COMPLETED_TOPIC,
            object(json!({
                "subscribe_id": subscribe_id,
                "subscribe_info": info,
                "mediainfo": facts.media,
                "idempotency_key": event_key,
            })),
        );
        let notification = facts
            .notification
            .filter(|message| !message.is_empty())
            .map(|message| {
                notification_intent(&event_key, SUBSCRIBE_COMPLETED_NOTIFICATION_TOPIC, message)
            });
        let now = self.now();
        let patch = SubscriptionHistoryPatch::from_subscription(&info);
        history::stage_completion(conn, subscribe_id, &patch, now).await?;
        repository::stage_delete(conn, subscribe_id).await?;
        mp_outbox::stage(conn, &event, now).await?;
        if let Some(intent) = &notification {
            mp_outbox::stage(conn, intent, now).await?;
        }
        Ok(StagedCompletion {
            event,
            notification,
        })
    }

    /// 提交后先执行通知，再发布 `SubscribeComplete`。
    async fn deliver_completion<F, Fut>(
        &self,
        staged: &StagedCompletion,
        notify: F,
    ) -> SubscribeResult<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        if let Some(intent) = &staged.notification {
            self.deliver(&intent.event_key, || async {
                notify().await.map(|()| true)
            })
            .await?;
        } else {
            notify().await.map_err(SubscribeError::Effect)?;
        }
        self.deliver_event(EventType::SubscribeComplete, &staged.event)
            .await?;
        Ok(())
    }
}
