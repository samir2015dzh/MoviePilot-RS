//! 派发器（Python `OutboxDispatcher`、`deliver_outbox_effect`）。

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use mp_core::pyjson::truncate_chars;
use mp_runtime::clock::Clock;
use mp_runtime::event::BoxFuture;
use tracing::warn;

use crate::model::{
    ClaimedOutboxMessage, LAST_ERROR_MAX_CHARS, OUTBOX_LEASE_SECONDS, OUTBOX_MAX_ATTEMPTS,
    OutboxError,
};
use crate::store::{ClaimFilter, HandledTopics, OutboxStore};

/// 处理器失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandlerFailure {
    /// 普通失败：按退避重试，达到上限进入死信。
    Error(String),
    /// 认领序号失效：不得写入重试或完成（Python 处理器抛出 `OutboxLeaseLostError`）。
    LeaseLost(String),
}

impl HandlerFailure {
    /// 普通失败。
    pub fn error(message: impl fmt::Display) -> Self {
        Self::Error(message.to_string())
    }
}

impl From<OutboxError> for HandlerFailure {
    fn from(error: OutboxError) -> Self {
        match error {
            OutboxError::LeaseLost(message) => Self::LeaseLost(message),
            other => Self::Error(other.to_string()),
        }
    }
}

/// 主题处理器。
pub type OutboxHandler = Arc<
    dyn Fn(ClaimedOutboxMessage) -> BoxFuture<'static, Result<(), HandlerFailure>> + Send + Sync,
>;

/// 把异步闭包包装成处理器。
pub fn handler<F, Fut>(func: F) -> OutboxHandler
where
    F: Fn(ClaimedOutboxMessage) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), HandlerFailure>> + Send + 'static,
{
    Arc::new(move |message| Box::pin(func(message)))
}

/// 当前可以派发的主题，每次认领前取一次。
pub type TopicSource = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// 主题到处理器的登记表：精确主题优先，其次按前缀匹配（Python `handlers` + `fallback_handler`），最后是随时变化的主题。
#[derive(Clone, Default)]
pub struct HandlerRegistry {
    exact: HashMap<String, OutboxHandler>,
    prefixes: Vec<(String, OutboxHandler)>,
    sources: Vec<(TopicSource, OutboxHandler)>,
}

impl fmt::Debug for HandlerRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandlerRegistry")
            .field("topics", &self.handled())
            .finish()
    }
}

impl HandlerRegistry {
    /// 空登记表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记精确主题。
    #[must_use]
    pub fn with_topic(mut self, topic: impl Into<String>, handler: OutboxHandler) -> Self {
        self.exact.insert(topic.into(), handler);
        self
    }

    /// 登记主题前缀（如 [`EVENT_HANDLER_TOPIC_PREFIX`](crate::EVENT_HANDLER_TOPIC_PREFIX)）。
    #[must_use]
    pub fn with_prefix(mut self, prefix: impl Into<String>, handler: OutboxHandler) -> Self {
        self.prefixes.push((prefix.into(), handler));
        self
    }

    /// 登记一组随时变化的主题；不在其中的留在表里，等它出现。
    #[must_use]
    pub fn with_source(mut self, topics: TopicSource, handler: OutboxHandler) -> Self {
        self.sources.push((topics, handler));
        self
    }

    /// 查找主题的处理器。
    #[must_use]
    pub fn get(&self, topic: &str) -> Option<&OutboxHandler> {
        let prefix = || {
            let mut prefixes = self.prefixes.iter();
            prefixes.find(|(prefix, _)| topic.starts_with(prefix.as_str()))
        };
        let source = || {
            let mut sources = self.sources.iter();
            sources.find(|(topics, _)| topics().iter().any(|known| known == topic))
        };
        self.exact
            .get(topic)
            .or_else(|| prefix().map(|(_, handler)| handler))
            .or_else(|| source().map(|(_, handler)| handler))
    }

    /// 是否没有任何处理器。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.prefixes.is_empty() && self.sources.is_empty()
    }

    /// 有处理器的主题集合（认领过滤条件）。
    #[must_use]
    pub fn handled(&self) -> HandledTopics {
        let mut exact: Vec<String> = self.exact.keys().cloned().collect();
        exact.extend(self.sources.iter().flat_map(|(topics, _)| topics()));
        exact.sort();
        HandledTopics {
            exact,
            prefixes: self.prefixes.iter().map(|(p, _)| p.clone()).collect(),
        }
    }

    /// 缺少的必需主题（Python `validate_durable_event_handlers`）；全部具备时返回空。
    #[must_use]
    pub fn missing_required(&self) -> Vec<&'static str> {
        crate::model::required_outbox_topics()
            .into_iter()
            .filter(|topic| !self.exact.contains_key(*topic))
            .collect()
    }
}

/// 重试或死信的观察回调，参数为是否进入死信。
pub type FailureObserver = Arc<dyn Fn(bool) + Send + Sync>;

/// 有限退避重试的派发器（Python `OutboxDispatcher`）。
#[derive(Clone)]
pub struct OutboxDispatcher {
    store: OutboxStore,
    handlers: HandlerRegistry,
    max_attempts: i32,
    lease: SignedDuration,
    clock: Arc<dyn Clock>,
    failure_observer: Option<FailureObserver>,
}

impl fmt::Debug for OutboxDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutboxDispatcher")
            .field("handlers", &self.handlers)
            .field("max_attempts", &self.max_attempts)
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

/// 退避秒数：`min(3600, 2 ** min(12, max(0, attempt - 1)))`。
#[must_use]
pub fn retry_delay_seconds(attempt: i32) -> i64 {
    let exponent = (attempt - 1).clamp(0, 12);
    (1_i64 << exponent).min(3600)
}

impl OutboxDispatcher {
    /// 以默认策略（5 次、60 秒租约）创建。
    #[must_use]
    pub fn new(store: OutboxStore, handlers: HandlerRegistry, clock: Arc<dyn Clock>) -> Self {
        Self {
            store,
            handlers,
            max_attempts: OUTBOX_MAX_ATTEMPTS,
            lease: SignedDuration::from_secs(OUTBOX_LEASE_SECONDS),
            clock,
            failure_observer: None,
        }
    }

    /// 设置最大尝试次数。
    #[must_use]
    pub const fn with_max_attempts(mut self, max_attempts: i32) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// 设置租约时长。
    #[must_use]
    pub const fn with_lease(mut self, lease: SignedDuration) -> Self {
        self.lease = lease;
        self
    }

    /// 设置失败观察回调。
    #[must_use]
    pub fn with_failure_observer(mut self, observer: FailureObserver) -> Self {
        self.failure_observer = Some(observer);
        self
    }

    /// 存储。
    #[must_use]
    pub const fn store(&self) -> &OutboxStore {
        &self.store
    }

    /// 处理器登记表。
    #[must_use]
    pub const fn handlers(&self) -> &HandlerRegistry {
        &self.handlers
    }

    fn lease_until(&self, now: Timestamp) -> Timestamp {
        now.checked_add(self.lease).unwrap_or(now)
    }

    /// 认领一条消息；只认领有处理器的主题（没有处理器时什么也不认领）。
    pub async fn claim_one(
        &self,
        topic: Option<&str>,
        exclude_topics: &[String],
    ) -> Result<Option<ClaimedOutboxMessage>, OutboxError> {
        if self.handlers.is_empty() {
            return Ok(None);
        }
        let now = self.clock.now();
        let filter = ClaimFilter {
            event_key: None,
            topic: topic.map(str::to_owned),
            exclude_topics: exclude_topics.to_vec(),
            handled: Some(self.handlers.handled()),
        };
        self.store.claim(now, self.lease_until(now), &filter).await
    }

    /// 续租在途消息。
    pub async fn renew(&self, message: &ClaimedOutboxMessage) -> Result<bool, OutboxError> {
        let until = self.lease_until(self.clock.now());
        self.store
            .renew(message.message_id, message.attempt, until)
            .await
    }

    /// 处理一条到期消息；没有消息返回 `false`。
    pub async fn dispatch_one(&self) -> Result<bool, OutboxError> {
        let Some(message) = self.claim_one(None, &[]).await? else {
            return Ok(false);
        };
        self.dispatch_claimed(&message).await?;
        Ok(true)
    }

    /// 执行已认领消息：成功写完成，失败写退避重试或死信。
    ///
    /// # Errors
    ///
    /// 处理器报告认领失效、完成时认领已失效（`Outbox 完成凭证已失效`）或数据库错误。
    pub async fn dispatch_claimed(
        &self,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), OutboxError> {
        let outcome = match self.handlers.get(&message.topic) {
            None => Err(HandlerFailure::Error(format!("'{}'", message.topic))),
            Some(handler) => {
                // 在独立任务中执行，处理器 panic 也按失败重试，不影响派发器。
                match tokio::spawn(handler(message.clone())).await {
                    Ok(result) => result,
                    Err(join) => Err(HandlerFailure::Error(format!("处理器异常退出：{join}"))),
                }
            }
        };
        match outcome {
            Ok(()) => {
                if !self
                    .store
                    .complete(message.message_id, message.attempt, self.clock.now())
                    .await?
                {
                    return Err(OutboxError::LeaseLost("Outbox 完成凭证已失效".into()));
                }
                Ok(())
            }
            Err(HandlerFailure::LeaseLost(text)) => Err(OutboxError::LeaseLost(text)),
            Err(HandlerFailure::Error(text)) => {
                self.retry_claimed(message, &text).await?;
                Ok(())
            }
        }
    }

    /// 当前认领者写入退避或死信，并记录消息身份。
    pub async fn retry_claimed(
        &self,
        message: &ClaimedOutboxMessage,
        error: &str,
    ) -> Result<(), OutboxError> {
        let dead = message.attempt >= self.max_attempts;
        let delay = retry_delay_seconds(message.attempt);
        let next = self
            .clock
            .now()
            .checked_add(SignedDuration::from_secs(delay))
            .unwrap_or_else(|_| self.clock.now());
        let settled = self
            .store
            .retry(
                message.message_id,
                message.attempt,
                next,
                truncate_chars(error, LAST_ERROR_MAX_CHARS),
                dead,
            )
            .await?;
        if settled {
            warn!(
                "Outbox {} ({}) 第 {} 次派发失败，{}：{error}",
                message.message_id,
                message.topic,
                message.attempt,
                if dead { "进入死信" } else { "等待重试" }
            );
            if let Some(observer) = &self.failure_observer {
                observer(dead);
            }
        }
        Ok(())
    }
}

/// 副作用执行结果：`Ok(true)` 已确认，`Ok(false)` 未确认（留待恢复重试），`Err` 执行失败。
pub type EffectResult = Result<bool, String>;

/// 投递结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliverOutcome {
    /// 未能认领（未到期、已完成或被其他执行者持有）。
    NotClaimed,
    /// 副作用未确认，已释放租约等待重试。
    Unconfirmed,
    /// 已完成。
    Completed,
}

/// 先认领再执行副作用，并以同一认领序号结算（Python `deliver_outbox_effect`）。
///
/// 副作用失败时释放租约（`next_retry_at` 为当前时间，可立即被恢复流程重试）并返回错误文本；
/// 返回 `false` 时记录“副作用未确认”。
///
/// # Errors
///
/// 副作用失败返回 `Err(Ok(text))`；数据库错误或完成时认领失效返回 `Err(Err(error))`。
pub async fn deliver_outbox_effect<F, Fut>(
    store: &OutboxStore,
    event_key: &str,
    clock: &dyn Clock,
    effect: F,
) -> Result<DeliverOutcome, Result<String, OutboxError>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = EffectResult>,
{
    let now = clock.now();
    let lease_until = now
        .checked_add(SignedDuration::from_secs(OUTBOX_LEASE_SECONDS))
        .unwrap_or(now);
    let claimed = store
        .claim_by_event_key(event_key, now, lease_until)
        .await
        .map_err(Err)?;
    let Some(claimed) = claimed else {
        return Ok(DeliverOutcome::NotClaimed);
    };
    match effect().await {
        Err(text) => {
            store
                .retry(
                    claimed.message_id,
                    claimed.attempt,
                    now,
                    truncate_chars(&text, LAST_ERROR_MAX_CHARS),
                    false,
                )
                .await
                .map_err(Err)?;
            Err(Ok(text))
        }
        Ok(false) => {
            store
                .retry(
                    claimed.message_id,
                    claimed.attempt,
                    now,
                    "副作用未确认",
                    false,
                )
                .await
                .map_err(Err)?;
            Ok(DeliverOutcome::Unconfirmed)
        }
        Ok(true) => {
            if !store
                .complete(claimed.message_id, claimed.attempt, now)
                .await
                .map_err(Err)?
            {
                return Err(Err(OutboxError::LeaseLost("Outbox 完成凭证已失效".into())));
            }
            Ok(DeliverOutcome::Completed)
        }
    }
}
