//! 队列变更顺带写入的订阅活动，以及搜索核心与订阅活动之间的适配。
//!
//! 活动与队列变更在同一事务里提交，写入放在保存点中：失败只记日志并撤销活动部分，不影响任务的入队、收口与取消。
//!
//! 照搬 Python 的两处缺口：推迟任务时发现已请求取消、以及入队或认领时收口过期取消，都只改任务与批次，不结算
//! 活动；这类活动停在原状态，直到执行者自己的轮次收口。

use std::sync::Arc;

use jiff::Timestamp;
use mp_download::submission::TorrentInfo;
use mp_search::ports::{SearchActivity, SiteActivity};
use mp_search::rules::RuleRejection;
use mp_subscribe::activity::{self, SubscriptionActivity};
use mp_subscribe::round::{
    ActivityResource, ActivityRun, ActivitySite, RoundEnd, RoundError, queued_activity,
    settled_activity,
};
use serde_json::Value;
use sqlx::{AssertSqlSafe, Connection as _, PgConnection};

use crate::budget::SearchDeferred;
use crate::error::QueueResult;
use crate::model::{TASK_COLUMNS, TaskSnapshot};

/// 要结算活动的任务范围。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Settled<'a> {
    /// 单个任务
    Task(&'a str),
    /// 批次内的全部任务
    Batch(&'a str),
}

/// 入队时记录请求；合并只更新原等待计划，保留原事件与请求时间（Python `_stage_enqueued_activity`）。
pub(crate) async fn stage_enqueued(conn: &mut PgConnection, batch_ids: &[String], now: Timestamp) {
    if let Err(error) = save_enqueued(conn, batch_ids, now).await {
        tracing::error!("订阅搜索入队活动保存失败：{error}");
    }
}

/// 收口已停止的活动（Python `_settle_task_activity`）。
pub(crate) async fn settle(conn: &mut PgConnection, scope: Settled<'_>, now: Timestamp) {
    if let Err(error) = save_settled(conn, scope, now).await {
        tracing::error!("订阅搜索终态活动保存失败：{error}");
    }
}

async fn save_enqueued(
    conn: &mut PgConnection,
    batch_ids: &[String],
    now: Timestamp,
) -> QueueResult<()> {
    let mut savepoint = conn.begin().await?;
    for task in tasks(&mut savepoint, "t.batch_id = ANY($1)", batch_ids).await? {
        if task.state != "queued" {
            continue;
        }
        let Some(subscribe) =
            mp_subscribe::repository::get(&mut savepoint, task.subscription_id).await?
        else {
            continue;
        };
        let event = match activity::get_event(&mut savepoint, &task.task_id).await? {
            None => queued_activity(
                &subscribe,
                &task.task_id,
                &task.source,
                task.available_at.as_deref(),
                now,
            ),
            Some(previous)
                if Some(&previous.activity_key) == subscribe.activity_key.as_ref()
                    && previous.details.get("phase").and_then(Value::as_str) == Some("queued") =>
            {
                Some(rescheduled(previous, &task))
            }
            Some(_) => None,
        };
        if let Some(event) = event {
            activity::save(&mut savepoint, &event).await?;
        }
    }
    savepoint.commit().await?;
    Ok(())
}

/// 尚未开始处理的请求改用任务当前的来源与执行时间。
fn rescheduled(mut event: SubscriptionActivity, task: &TaskSnapshot) -> SubscriptionActivity {
    event.source.clone_from(&task.source);
    event.details.shift_remove("retry_at");
    if let Some(at) = task.available_at.as_deref().filter(|at| !at.is_empty()) {
        event.details.insert("retry_at".into(), at.into());
    }
    event
}

async fn save_settled(
    conn: &mut PgConnection,
    scope: Settled<'_>,
    now: Timestamp,
) -> QueueResult<()> {
    let mut savepoint = conn.begin().await?;
    let (filter, id) = match scope {
        Settled::Task(id) => ("t.task_id = ANY($1)", id),
        Settled::Batch(id) => ("t.batch_id = ANY($1)", id),
    };
    for task in tasks(&mut savepoint, filter, &[id.to_owned()]).await? {
        let settled = activity::get_event(&mut savepoint, &task.task_id)
            .await?
            .and_then(|event| {
                settled_activity(&event, &task.state, task.finished_at.as_deref(), now)
            });
        if let Some(event) = settled {
            activity::save(&mut savepoint, &event).await?;
        }
    }
    savepoint.commit().await?;
    Ok(())
}

/// 读取任务。按主键排序，使活动行的插入次序（即列表的次序）固定。
async fn tasks(
    conn: &mut PgConnection,
    filter: &str,
    ids: &[String],
) -> QueueResult<Vec<TaskSnapshot>> {
    let sql =
        format!("SELECT {TASK_COLUMNS} FROM subscriptionsearchtask t WHERE {filter} ORDER BY t.id");
    sqlx::query(AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(conn)
        .await?
        .iter()
        .map(TaskSnapshot::from_row)
        .collect()
}

/// 把搜索核心报告的站点与资源记到一轮订阅活动。
#[derive(Debug, Clone)]
pub struct RoundActivity(pub Arc<ActivityRun>);

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl SearchActivity for RoundActivity {
    fn plan_sites(&self, site_ids: &[i64]) {
        self.0.plan_sites(site_ids);
    }

    fn discovered(&self) -> i64 {
        self.0.count("discovered")
    }

    fn set_discovered(&self, count: i64) {
        self.0.set_count("discovered", count);
    }

    fn discover(&self, candidates: usize) {
        self.0.discover(count(candidates));
    }

    fn site(&self, activity: SiteActivity) {
        self.0.site(&ActivitySite {
            site_id: activity.site_id,
            name: &activity.name,
            candidates: count(activity.candidates),
            status: &activity.status,
            attempted: activity.attempted,
        });
    }

    fn resource(&self, torrent: &TorrentInfo, decision: &str, reason: Option<&str>) {
        self.0
            .resource(&ActivityResource::from(torrent), decision, reason);
    }

    fn rejected_by_rules(&self, torrent: &TorrentInfo, rejection: &RuleRejection) {
        self.0.rejected_by_rules(torrent, rejection);
    }
}

/// 站点推迟时活动转为等待，保留重试时间与待查站点。
impl RoundError for SearchDeferred {
    fn round_end(&self) -> RoundEnd {
        RoundEnd::Deferred {
            retry_at: self.retry_at.clone(),
            site_ids: self.site_ids.clone(),
        }
    }
}
