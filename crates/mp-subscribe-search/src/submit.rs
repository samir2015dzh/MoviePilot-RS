//! 手动搜索的安排：按权限选取订阅、入队并给出提示，以及新订阅保存后的自动搜索
//! （Python `SearchSubscriptionsCommand` 与 `__queue_new_subscription_search`）。

use std::collections::HashMap;
use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_runtime::clock::Clock;
use mp_subscribe::chain::NewSubscriptionSearch;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::repository;
use mp_subscribe::service::SubscriptionActor;
use mp_subscribe_queue::queue::EnqueueRequest;
use mp_subscribe_queue::{SearchQueue, time};
use sqlx::PgPool;

use crate::error::SearchOutcome;
use crate::task::recent_retry_at;

/// 一次手动搜索的安排结果（Python `SubscriptionSearchSubmission`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchSubmission {
    /// 承接本次请求的批次；第一个最适合跟踪
    pub batch_ids: Vec<String>,
    /// 涉及的订阅
    pub targets: Vec<i64>,
    /// 新进入队列的任务数
    pub queued: usize,
    /// 已在队列中而没有重复提交的任务数
    pub ongoing: usize,
    /// 是否只针对一条订阅
    pub single: bool,
}

impl SearchSubmission {
    /// 给用户看的结果。
    #[must_use]
    pub fn message(&self) -> String {
        let (queued, ongoing) = (self.queued, self.ongoing);
        match (self.targets.is_empty(), queued, ongoing, self.single) {
            (true, ..) => "没有需要搜索的订阅".to_owned(),
            (_, 0, _, true) => "这个订阅已经在搜索中，请稍候".to_owned(),
            (_, 0, ..) => format!("{ongoing} 个订阅已经在搜索中，无需重复提交"),
            (_, _, 1.., _) => {
                format!("已安排 {queued} 个订阅搜索，另有 {ongoing} 个正在处理中")
            }
            (_, _, _, true) => "已安排搜索，很快开始".to_owned(),
            _ => format!("已安排 {queued} 个订阅搜索，系统会依次处理"),
        }
    }
}

/// 只写队列的搜索入口；执行交给消费者。
#[derive(Clone)]
pub struct SearchScheduler {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    tz: TimeZone,
}

impl std::fmt::Debug for SearchScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchScheduler").finish_non_exhaustive()
    }
}

impl SearchScheduler {
    /// 以连接池、时钟和宿主时区创建；时区用于解读订阅的添加时间。
    #[must_use]
    pub const fn new(pool: PgPool, clock: Arc<dyn Clock>, tz: TimeZone) -> Self {
        Self { pool, clock, tz }
    }

    fn queue(&self) -> SearchQueue {
        SearchQueue::new(self.pool.clone(), Arc::clone(&self.clock))
    }

    /// 安排一条订阅，或当前用户全部订阅中的订阅；指定的订阅不存在、无权访问或类型不符时为 `None`。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn submit(
        &self,
        actor: &SubscriptionActor,
        subscribe_id: Option<i64>,
        mtype: Option<&str>,
    ) -> SearchOutcome<Option<SearchSubmission>> {
        let mut conn = self.pool.acquire().await?;
        let single = subscribe_id.is_some();
        let targets = if let Some(id) = subscribe_id {
            let found = repository::get(&mut conn, id).await?.filter(|row| {
                actor.can_access(row.username.as_deref())
                    && !repository::is_music(row)
                    && mtype.is_none_or(|mtype| row.media_type.as_deref() == Some(mtype))
            });
            if found.is_none() {
                return Ok(None);
            }
            vec![id]
        } else {
            let username = (!actor.is_superuser).then_some(actor.name.as_str());
            repository::list_search_ids(&mut conn, username, "R", mtype).await?
        };
        drop(conn);
        if targets.is_empty() {
            return Ok(Some(SearchSubmission::default()));
        }
        let enqueued = self
            .queue()
            .enqueue(&EnqueueRequest {
                subscription_ids: &targets,
                source: "manual",
                priority: if single { 120 } else { 100 },
                ..EnqueueRequest::default()
            })
            .await?;
        Ok(Some(SearchSubmission {
            batch_ids: enqueued.active_batch_ids,
            targets,
            queued: enqueued.created_count,
            ongoing: enqueued.coalesced_count,
            single,
        }))
    }

    async fn queue_new(&self, subscribe_id: i64) -> SearchOutcome<()> {
        let mut conn = self.pool.acquire().await?;
        let subscribe = repository::get(&mut conn, subscribe_id).await?;
        drop(conn);
        let Some(subscribe) =
            subscribe.filter(|row| row.state == "N" && !repository::is_music(row))
        else {
            return Ok(());
        };
        let now = self.clock.now();
        let at = recent_retry_at(&subscribe, "new", now, &self.tz);
        let at = at.unwrap_or_else(|| time::text(now));
        let enqueued = self
            .queue()
            .enqueue(&EnqueueRequest {
                subscription_ids: &[subscribe_id],
                source: "new",
                priority: 50,
                available_at: HashMap::from([(subscribe_id, at)]),
                refresh_pending: false,
            })
            .await?;
        if enqueued.created_count > 0 {
            tracing::info!(
                "已安排新订阅《{}》自动搜索，保存好设置后会自动开始",
                subscribe.name
            );
        }
        Ok(())
    }
}

impl NewSubscriptionSearch for SearchScheduler {
    fn queue(&self, subscribe_id: i64) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.queue_new(subscribe_id)
                .await
                .map_err(|error| error.to_string())
        })
    }
}
