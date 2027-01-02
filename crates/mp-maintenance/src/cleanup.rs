//! 历史数据分批清理（Python `app/application/maintenance.py` 的 `DataCleanupService` 与 `app/db/maintenance.py`）。
//!
//! 15 个清理项按固定顺序执行，每项循环删除一批直到没有满足条件的记录，每批一个事务。只删除：
//!
//! | 清理项 | 条件 |
//! | --- | --- |
//! | `message` | `reg_time` 早于截止日期 |
//! | `downloadhistory` | `date` 早于截止日期 |
//! | `downloadfiles` | 没有相同 `download_hash` 的下载历史 |
//! | `siteuserdata` | `updated_day` 早于截止日期 |
//! | `transferhistory` | `date` 早于截止日期，且不属于整理任务（`transfer_task_id` 为空） |
//! | `transferaiqueue` | 整理历史已不存在 |
//! | `downloadfailure` | 冷却结束时间 `next_retry_at` 早于截止时间 |
//! | `subscribehistory` | `date` 早于截止时间，同一事务回收无归属的订阅活动 |
//! | `subscribeactivity_orphans` | 既无订阅也无完成历史的活动（不看保留天数，每次都执行） |
//! | `subscriptionsearchtask` | 终态且 `updated_at` 早于截止时间；排队、运行、等待中的不动 |
//! | `subscriptionsearchbatch` | 终态、早于截止时间且没有剩余子任务 |
//! | `outbox_completed`、`outbox_dead` | 状态分别为已完成、死信，且早于截止时间；待处理、处理中的不动 |
//! | `subscribeactivity_empty`、`subscribeactivity_terminal` | 订阅搜索与刷新的轮次，结束时间早于截止时间：前者是没有新资源的空跑，后者是其他已结束的；排队中的搜索还要用的不动（官方 b169895e3）。保留天数为 0 时不出现在报告里 |
//!
//! 待确认下载（`downloadpending`）、待整理任务（`transferpending` 等）、订阅、站点、用户与配置表都不在范围内。
//!
//! 保留天数为 0 或负数时跳过该项；天数大到超出日期范围时整次运行失败，什么都不删（与 Python 相同）。每条删除语句
//! 在外层重复一遍条件：并发修改后不再满足条件的行会被跳过，而 Python 先查主键再按主键删除。

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp, civil::DateTime};
use mp_config::Settings;
use mp_runtime::clock::{truncate_micros, utc_isoformat};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};

use crate::StopSignal;

/// 默认每批删除的行数。
pub const DEFAULT_BATCH_SIZE: i64 = 500;

/// 一次运行使用的总开关与各表保留天数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CleanupPolicy {
    /// 是否执行清理。
    pub enabled: bool,
    /// 消息保留天数，0 不清理（下同）。
    pub message_days: i64,
    /// 下载历史保留天数。
    pub download_history_days: i64,
    /// 站点用户数据保留天数。
    pub site_userdata_days: i64,
    /// 整理历史保留天数。
    pub transfer_history_days: i64,
    /// 下载失败冷却记录保留天数。
    pub download_failure_days: i64,
    /// 订阅完成历史保留天数。
    pub subscribe_history_days: i64,
    /// 空跑订阅轮次保留天数。
    pub subscribe_activity_empty_days: i64,
    /// 其他已结束订阅轮次保留天数。
    pub subscribe_activity_days: i64,
    /// 已完成 Outbox 消息与订阅搜索记录保留天数。
    pub outbox_completed_days: i64,
    /// Outbox 死信保留天数。
    pub outbox_dead_days: i64,
}

impl CleanupPolicy {
    /// 从部署配置读取；负数按 0（不清理）处理。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            enabled: settings.data_cleanup_enable,
            message_days: settings.data_cleanup_message_days.max(0),
            download_history_days: settings.data_cleanup_download_history_days.max(0),
            site_userdata_days: settings.data_cleanup_site_userdata_days.max(0),
            transfer_history_days: settings.data_cleanup_transfer_history_days.max(0),
            download_failure_days: settings.data_cleanup_download_failure_days.max(0),
            subscribe_history_days: settings.data_cleanup_subscribe_history_days.max(0),
            subscribe_activity_empty_days: settings
                .data_cleanup_subscribe_activity_empty_days
                .max(0),
            subscribe_activity_days: settings.data_cleanup_subscribe_activity_days.max(0),
            outbox_completed_days: settings.data_cleanup_outbox_completed_days.max(0),
            outbox_dead_days: settings.data_cleanup_outbox_dead_days.max(0),
        }
    }
}

/// 清理失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CleanupError {
    /// 已有一次清理在执行。
    #[error("已有数据表清理任务正在执行")]
    InProgress,
    /// 保留天数算不出截止日期，没有删除任何记录。
    #[error("数据清理保留天数超出日期范围：{0}")]
    OutOfRange(i64),
    /// 系统正在停止；已提交的批次有效，下次运行从剩余记录继续。
    #[error("系统正在停止，数据表清理已中断")]
    Stopped,
    /// 部分清理项失败，其余已完成。文本为各项错误，以「；」连接。
    #[error("{message}")]
    Partial {
        /// 汇总错误。
        message: String,
        /// 完整报告。
        report: Value,
    },
}

/// 进度回调：百分比与文本。
pub type Progress<'a> = &'a (dyn Fn(f64, &str) + Send + Sync);

/// 清理项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Message,
    DownloadHistory,
    DownloadFiles,
    SiteUserData,
    TransferHistory,
    TransferAiQueue,
    DownloadFailure,
    SubscribeHistory,
    SubscribeActivityOrphans,
    SubscriptionSearchTask,
    SubscriptionSearchBatch,
    OutboxCompleted,
    OutboxDead,
    SubscribeActivityEmpty,
    SubscribeActivityTerminal,
}

struct Plan {
    name: &'static str,
    target: Target,
    retention_days: i64,
    cutoff: String,
    /// 保留天数不为正时是否跳过。
    retention_required: bool,
}

/// 分批清理服务。
#[derive(Debug)]
pub struct DataCleanupService {
    pool: PgPool,
    stop: StopSignal,
    timezone: TimeZone,
    running: tokio::sync::Mutex<()>,
}

impl DataCleanupService {
    /// 以连接池与停止信号创建；日期按进程本地时区计算（与写入这些字段时一致）。
    #[must_use]
    pub fn new(pool: PgPool, stop: StopSignal) -> Self {
        Self::with_timezone(pool, stop, TimeZone::system())
    }

    /// 指定本地时区。
    #[must_use]
    pub fn with_timezone(pool: PgPool, stop: StopSignal, timezone: TimeZone) -> Self {
        Self {
            pool,
            stop,
            timezone,
            running: tokio::sync::Mutex::new(()),
        }
    }

    /// 执行全部清理项，返回与 Python 相同结构的报告。`batch_size` 不为正时用默认值。
    ///
    /// # Errors
    ///
    /// 见 [`CleanupError`]。
    pub async fn execute(
        &self,
        policy: &CleanupPolicy,
        now: Timestamp,
        batch_size: Option<i64>,
        progress: Option<Progress<'_>>,
    ) -> Result<Value, CleanupError> {
        let _running = self
            .running
            .try_lock()
            .map_err(|_| CleanupError::InProgress)?;
        let now = truncate_micros(now);
        let started_at = DateTime::from(now.to_zoned_datetime(self.timezone.clone()));
        let batch_size = batch_size
            .filter(|size| *size > 0)
            .unwrap_or(DEFAULT_BATCH_SIZE);
        let mut report = Map::new();
        report.insert("started_at".into(), json!(civil_text(started_at)));
        report.insert("batch_size".into(), json!(batch_size));
        report.insert("enabled".into(), json!(policy.enabled));
        report.insert("tables".into(), json!({}));
        report.insert("total_deleted".into(), json!(0));
        if !policy.enabled {
            report.insert("skipped_reason".into(), json!("disabled"));
            tracing::info!("数据表清理总开关未开启，跳过执行");
            return Ok(Value::Object(report));
        }
        // 任何一项算不出截止时间都在删除之前失败。
        let plans = plans(policy, started_at, now)?;
        let progress = |value: f64, text: &str| {
            if let Some(progress) = progress {
                progress(value, text);
            }
        };
        progress(0.0, "开始清理数据表 ...");
        let (mut tables, mut errors, mut total) = (Map::new(), Vec::new(), 0_u64);
        #[allow(clippy::cast_precision_loss)] // 13 项
        let percent = |done: usize| done as f64 / plans.len() as f64 * 100.0;
        for (index, plan) in plans.iter().enumerate() {
            let name = plan.name;
            if self.stop.stopped() {
                return Err(Self::interrupted(total));
            }
            if plan.retention_required && plan.retention_days <= 0 {
                tables.insert(
                    name.into(),
                    json!({"deleted": 0, "batches": 0, "cutoff": null,
                           "retention_days": plan.retention_days, "skipped": true,
                           "reason": "retention_days<=0"}),
                );
                progress(percent(index + 1), &format!("数据表 {name} 跳过清理"));
                continue;
            }
            progress(percent(index), &format!("正在清理数据表 {name} ..."));
            let mut table = Map::new();
            match self.run_plan(plan, batch_size, total).await {
                Ok((deleted, batches)) => {
                    total += deleted;
                    table.insert("deleted".into(), json!(deleted));
                    table.insert("batches".into(), json!(batches));
                }
                Err(PlanError::Stopped(stopped)) => return Err(stopped),
                Err(PlanError::Database(error)) => {
                    // 与 Python 相同：失败前已提交的批次不计入报告。
                    tracing::error!("数据表 {name} 清理失败：{error}");
                    errors.push(format!("{name}: {error}"));
                    table.insert("deleted".into(), json!(0));
                    table.insert("batches".into(), json!(0));
                    table.insert("error".into(), json!(error));
                }
            }
            table.insert("cutoff".into(), json!(plan.cutoff));
            table.insert("retention_days".into(), json!(plan.retention_days));
            tables.insert(name.into(), Value::Object(table));
            progress(percent(index + 1), &format!("数据表 {name} 清理处理完成"));
        }
        report.insert("tables".into(), Value::Object(tables));
        report.insert("total_deleted".into(), json!(total));
        if errors.is_empty() {
            let report = Value::Object(report);
            tracing::info!("数据表清理完成：{report}");
            return Ok(report);
        }
        report.insert("errors".into(), json!(errors));
        let report = Value::Object(report);
        tracing::error!("数据表清理部分失败：{report}");
        Err(CleanupError::Partial {
            message: errors.join("；"),
            report,
        })
    }

    /// 等在途的清理结束（停机收尾用，先发出停止信号）。
    pub async fn idle(&self) {
        drop(self.running.lock().await);
    }

    fn interrupted(total: u64) -> CleanupError {
        tracing::info!("系统正在停止，数据表清理中断，本次已删除 {total} 条记录");
        CleanupError::Stopped
    }

    /// 循环删除一项，直到一批删除数为 0；每批单独提交。
    async fn run_plan(
        &self,
        plan: &Plan,
        batch_size: i64,
        before: u64,
    ) -> Result<(u64, u64), PlanError> {
        let (mut total, mut batches) = (0, 0);
        loop {
            if self.stop.stopped() {
                return Err(PlanError::Stopped(Self::interrupted(before + total)));
            }
            let mut tx = self.pool.begin().await.map_err(database)?;
            let deleted = delete_batch(&mut tx, plan.target, &plan.cutoff, batch_size)
                .await
                .map_err(PlanError::Database)?;
            if deleted == 0 {
                tx.rollback().await.map_err(database)?;
                return Ok((total, batches));
            }
            tx.commit().await.map_err(database)?;
            batches += 1;
            total += deleted;
            tracing::info!(
                "数据表 {} 清理第 {batches} 批完成，删除 {deleted} 条记录",
                plan.name
            );
        }
    }
}

enum PlanError {
    Stopped(CleanupError),
    Database(String),
}

#[allow(clippy::needless_pass_by_value)] // 用作 `map_err` 的函数
fn database(error: sqlx::Error) -> PlanError {
    PlanError::Database(error.to_string())
}

/// 固定顺序的清理计划（Python `_build_plans`）。
fn plans(
    policy: &CleanupPolicy,
    local: DateTime,
    now: Timestamp,
) -> Result<Vec<Plan>, CleanupError> {
    let day = |days: i64| Ok(civil_text(minus(local, days)?)[..10].to_owned());
    let second = |days: i64| Ok(civil_text(minus(local, days)?));
    let utc = |days: i64| utc_cutoff(now, days);
    let parent = || "follow-parent-history".to_owned();
    let items = [
        (
            "message",
            Target::Message,
            policy.message_days,
            day(policy.message_days)?,
        ),
        (
            "downloadhistory",
            Target::DownloadHistory,
            policy.download_history_days,
            day(policy.download_history_days)?,
        ),
        (
            "downloadfiles",
            Target::DownloadFiles,
            policy.download_history_days,
            parent(),
        ),
        (
            "siteuserdata",
            Target::SiteUserData,
            policy.site_userdata_days,
            day(policy.site_userdata_days)?,
        ),
        (
            "transferhistory",
            Target::TransferHistory,
            policy.transfer_history_days,
            day(policy.transfer_history_days)?,
        ),
        (
            "transferaiqueue",
            Target::TransferAiQueue,
            policy.transfer_history_days,
            parent(),
        ),
        (
            "downloadfailure",
            Target::DownloadFailure,
            policy.download_failure_days,
            second(policy.download_failure_days)?,
        ),
        (
            "subscribehistory",
            Target::SubscribeHistory,
            policy.subscribe_history_days,
            second(policy.subscribe_history_days)?,
        ),
        (
            "subscribeactivity_orphans",
            Target::SubscribeActivityOrphans,
            0,
            "unowned".to_owned(),
        ),
        (
            "subscriptionsearchtask",
            Target::SubscriptionSearchTask,
            policy.outbox_completed_days,
            utc(policy.outbox_completed_days)?,
        ),
        (
            "subscriptionsearchbatch",
            Target::SubscriptionSearchBatch,
            policy.outbox_completed_days,
            utc(policy.outbox_completed_days)?,
        ),
        (
            "outbox_completed",
            Target::OutboxCompleted,
            policy.outbox_completed_days,
            utc(policy.outbox_completed_days)?,
        ),
        (
            "outbox_dead",
            Target::OutboxDead,
            policy.outbox_dead_days,
            utc(policy.outbox_dead_days)?,
        ),
    ];
    Ok(items
        .into_iter()
        .map(|(name, target, retention_days, cutoff)| Plan {
            name,
            target,
            retention_days,
            cutoff,
            retention_required: target != Target::SubscribeActivityOrphans,
        })
        .chain(round_plans(policy, now)?)
        .collect())
}

/// 订阅搜索与刷新轮次的清理；保留天数为 0 的不列出来。
fn round_plans(policy: &CleanupPolicy, now: Timestamp) -> Result<Vec<Plan>, CleanupError> {
    let rounds = [
        (
            "subscribeactivity_empty",
            Target::SubscribeActivityEmpty,
            policy.subscribe_activity_empty_days,
        ),
        (
            "subscribeactivity_terminal",
            Target::SubscribeActivityTerminal,
            policy.subscribe_activity_days,
        ),
    ];
    let rounds = rounds.into_iter().filter(|(_, _, days)| *days > 0);
    rounds
        .map(|(name, target, retention_days)| {
            // 轮次的结束时间有的带毫秒、有的只到秒，截止时间取整到秒。
            let cutoff = utc_cutoff(now, retention_days)?[..19].to_owned();
            Ok(Plan {
                name,
                target,
                retention_days,
                cutoff,
                retention_required: true,
            })
        })
        .collect()
}

/// UTC 的截止时间。
fn utc_cutoff(now: Timestamp, days: i64) -> Result<String, CleanupError> {
    // UTC 没有时差变化，一天就是 24 小时；先按日历检查范围。
    minus(now.to_zoned_datetime(TimeZone::UTC).into(), days)?;
    now.checked_sub(SignedDuration::from_hours(24 * days))
        .map(utc_isoformat)
        .map_err(|_| CleanupError::OutOfRange(days))
}

/// 减去天数；结果早于公元 1 年（Python `datetime` 的下限）时失败，不能退回到任何会多删的截止时间。
fn minus(at: DateTime, days: i64) -> Result<DateTime, CleanupError> {
    Span::new()
        .try_days(days)
        .and_then(|span| at.checked_sub(span))
        .ok()
        .filter(|at| at.year() > 0)
        .ok_or(CleanupError::OutOfRange(days))
}

/// `%Y-%m-%d %H:%M:%S`，年份补足四位，保证文本比较有序。
fn civil_text(at: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        at.year(),
        at.month(),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

/// 终态的订阅搜索状态。
const FINISHED: &str = "state IN ('completed', 'failed', 'cancelled', 'skipped')";

/// 在当前事务里删除一批，返回行数。
async fn delete_batch(
    conn: &mut PgConnection,
    target: Target,
    cutoff: &str,
    limit: i64,
) -> Result<u64, String> {
    // 子查询决定删哪一批，外层条件在取得行锁后重新判断。
    let dated = |table: &str, condition: &str, order: &str| {
        format!(
            "DELETE FROM {table} t WHERE t.id IN (SELECT t.id FROM {table} t WHERE {condition} \
             ORDER BY {order} LIMIT $2) AND {condition}"
        )
    };
    let finished_rounds = |status: &str| {
        let condition = format!(
            "{status} AND t.kind IN ('search', 'refresh') AND t.finished_at < $1 AND NOT EXISTS \
             (SELECT 1 FROM subscriptionsearchtask c WHERE c.task_id = t.event_id \
             AND c.state NOT IN ('completed', 'failed', 'cancelled', 'skipped'))"
        );
        dated("subscribeactivity", &condition, "t.finished_at, t.id")
    };
    let sql = match target {
        Target::Message => dated("message", "t.reg_time < $1", "t.reg_time, t.id"),
        Target::DownloadHistory => dated("downloadhistory", "t.date < $1", "t.date, t.id"),
        Target::SiteUserData => dated("siteuserdata", "t.updated_day < $1", "t.updated_day, t.id"),
        Target::TransferHistory => dated(
            "transferhistory",
            "t.date < $1 AND t.transfer_task_id IS NULL",
            "t.date, t.id",
        ),
        Target::DownloadFiles => {
            return delete_orphans(
                conn,
                "downloadfiles",
                "NOT EXISTS (SELECT 1 FROM downloadhistory h WHERE h.download_hash = t.download_hash)",
                limit,
            )
            .await;
        }
        Target::TransferAiQueue => {
            return delete_orphans(
                conn,
                "transferaiqueue",
                "NOT EXISTS (SELECT 1 FROM transferhistory h WHERE h.id = t.history_id)",
                limit,
            )
            .await;
        }
        Target::DownloadFailure => {
            return mp_history::download_failure::delete_expired(conn, cutoff, limit)
                .await
                .map_err(|e| e.to_string());
        }
        Target::SubscribeHistory => return delete_subscribe_history(conn, cutoff, limit).await,
        Target::SubscribeActivityOrphans => {
            return mp_subscribe::activity::reclaim_orphans(conn, limit)
                .await
                .map_err(|e| e.to_string());
        }
        Target::SubscriptionSearchTask => dated(
            "subscriptionsearchtask",
            &format!("t.{FINISHED} AND t.updated_at < $1"),
            "t.id",
        ),
        Target::SubscriptionSearchBatch => dated(
            "subscriptionsearchbatch",
            &format!(
                "t.{FINISHED} AND t.updated_at < $1 AND NOT EXISTS \
                 (SELECT 1 FROM subscriptionsearchtask c WHERE c.batch_id = t.batch_id)"
            ),
            "t.id",
        ),
        Target::OutboxCompleted => dated(
            "outboxmessage",
            "t.status = 'completed' AND t.completed_at < $1",
            "t.id",
        ),
        Target::OutboxDead => dated(
            "outboxmessage",
            "t.status = 'dead' AND t.next_retry_at < $1",
            "t.id",
        ),
        Target::SubscribeActivityEmpty => finished_rounds("t.status = 'empty'"),
        Target::SubscribeActivityTerminal => {
            finished_rounds("t.status IN ('completed', 'cancelled', 'not_submitted', 'failed')")
        }
    };
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(cutoff)
        .bind(limit)
        .execute(conn)
        .await
        .map(|done| done.rows_affected())
        .map_err(|e| e.to_string())
}

/// 删除父记录已不存在的一批子记录。
async fn delete_orphans(
    conn: &mut PgConnection,
    table: &str,
    orphan: &str,
    limit: i64,
) -> Result<u64, String> {
    let sql = format!(
        "DELETE FROM {table} t WHERE t.id IN (SELECT t.id FROM {table} t WHERE {orphan} \
         ORDER BY t.id LIMIT $1) AND {orphan}"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .execute(conn)
        .await
        .map(|done| done.rows_affected())
        .map_err(|e| e.to_string())
}

/// 删除一批过期的订阅完成历史，并在同一事务回收因此失去归属的活动；返回历史行数。
async fn delete_subscribe_history(
    conn: &mut PgConnection,
    cutoff: &str,
    limit: i64,
) -> Result<u64, String> {
    let keys: Vec<Option<String>> = sqlx::query_scalar(
        "DELETE FROM subscribehistory WHERE id IN (SELECT id FROM subscribehistory \
         WHERE date < $1 ORDER BY date, id LIMIT $2) AND date < $1 RETURNING activity_key",
    )
    .bind(cutoff)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| e.to_string())?;
    let deleted = keys.len() as u64;
    let keys: Vec<String> = keys.into_iter().flatten().collect();
    if !keys.is_empty() {
        mp_subscribe::activity::reclaim_keys(conn, &keys)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(days: i64) -> CleanupPolicy {
        CleanupPolicy {
            enabled: true,
            message_days: days,
            outbox_dead_days: days,
            ..CleanupPolicy::default()
        }
    }

    #[test]
    fn cutoffs_keep_four_digit_years_and_reject_overflow() {
        let now: Timestamp = "2026-12-22T01:02:03.5Z".parse().unwrap();
        let local = now
            .to_zoned_datetime(TimeZone::fixed(jiff::tz::offset(8)))
            .into();
        let find = |days: i64, name: &str| {
            plans(&policy(days), local, now).map(|plans| {
                let plan = plans.into_iter().find(|p| p.name == name).unwrap();
                plan.cutoff
            })
        };
        assert_eq!(find(1, "message").unwrap(), "2026-12-21");
        assert_eq!(
            find(1, "outbox_dead").unwrap(),
            "2026-12-21T01:02:03.500000+00:00"
        );
        assert_eq!(find(400_000, "message").unwrap(), "0931-10-24");
        for days in [800_000, 4_000_000, i64::MAX] {
            assert_eq!(find(days, "message"), Err(CleanupError::OutOfRange(days)));
        }
    }
}
