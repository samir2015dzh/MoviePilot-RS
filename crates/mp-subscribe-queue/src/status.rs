//! 执行状态与批次进度的投影（Python `app/application/subscription/status.py`）。

use std::collections::{BTreeMap, HashMap, HashSet};

use mp_media::text::is_py_space;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::view::ExecutionStatusSource;
use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, PgPool, Row as _};

use crate::error::{QueueError, QueueResult};
use crate::model::{BATCH_COLUMNS, BatchSnapshot, TASK_COLUMNS, TaskSnapshot};

/// 列表最多返回的批次数。
const MAX_BATCHES: i64 = 50;
/// 一个批次最多返回的下载摘要数；计数不受此限制。
const MAX_DOWNLOADS: usize = 100;
/// 失败说明的最大字符数。
const MAX_ERROR_CHARS: usize = 500;
const DOWNLOAD_COUNTS: [&str; 4] = [
    "submitted",
    "initial_submitted",
    "upgrade_submitted",
    "full_upgrade_submitted",
];
/// 可以取消、也可以直接作为状态展示的阶段。
const ACTIVE_STATES: [&str; 10] = [
    "queued",
    "running",
    "matching",
    "searching",
    "scheduled",
    "waiting_subscription",
    "waiting_site_budget",
    "preparing",
    "submitting",
    "cancelling",
];

/// 任务对应活动记录里的下载与过滤摘要。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityDigest {
    /// 各类下载计数
    pub download_counts: BTreeMap<String, i64>,
    /// 已提交下载的摘要，附订阅与任务标识
    pub downloads: Vec<Value>,
    /// 被过滤规则拒绝的资源数
    pub rejected_count: i64,
    /// 拒绝原因与次数，按次数从多到少
    pub rejection_reasons: Vec<(String, i64)>,
}

/// Python 的 `isinstance(value, int)`：布尔也算整数。
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        other => other.as_i64(),
    }
}

fn download_counts(counts: &Value) -> BTreeMap<String, i64> {
    DOWNLOAD_COUNTS
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), py_int(counts.get(key)?)?)))
        .collect()
}

/// 按次数从多到少排序，次数相同时按原因。
fn ranked(reasons: HashMap<String, i64>) -> Vec<(String, i64)> {
    let mut ranked: Vec<_> = reasons.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
}

fn reason_text(resource: &Value) -> String {
    match resource.get("reason") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(Value::Number(number)) if number.as_f64() != Some(0.0) => number.to_string(),
        _ => "不符合订阅筛选条件".to_owned(),
    }
}

impl ActivityDigest {
    /// 从活动的计数与明细提取；兼容只有资源明细、没有原因汇总的旧记录。
    #[must_use]
    pub fn new(task: &TaskSnapshot, counts: &Value, details: &Value) -> Self {
        let resources = details
            .get("resources")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let decided = |decision: &'static str| {
            resources.iter().filter(move |resource| {
                resource.get("decision").and_then(Value::as_str) == Some(decision)
            })
        };
        let mut reasons: HashMap<String, i64> = HashMap::new();
        if let Some(stored) = details.get("rejection_reasons").and_then(Value::as_object) {
            reasons.extend(stored.iter().filter_map(|(reason, count)| {
                let count = py_int(count).filter(|count| *count > 0 && !reason.is_empty())?;
                Some((reason.clone(), count))
            }));
        } else {
            for resource in decided("rejected") {
                *reasons.entry(reason_text(resource)).or_default() += 1;
            }
        }
        let rejection_reasons = ranked(reasons);
        let rejected_count = counts
            .get("rejected")
            .and_then(py_int)
            .filter(|count| *count >= 0)
            .unwrap_or_else(|| rejection_reasons.iter().map(|(_, count)| count).sum());
        let downloads = decided("submitted")
            .filter_map(Value::as_object)
            .map(|resource| {
                let mut resource = resource.clone();
                resource.insert("subscription_id".to_owned(), json!(task.subscription_id));
                resource.insert("task_id".to_owned(), json!(task.task_id));
                Value::Object(resource)
            })
            .collect();
        Self {
            download_counts: download_counts(counts),
            downloads,
            rejected_count,
            rejection_reasons,
        }
    }
}

/// 压平空白并截断的失败说明，避免把堆栈或超长响应带到界面。
fn safe_error(error: Option<&str>) -> Option<String> {
    let error = error.filter(|text| !text.is_empty())?;
    let words: Vec<&str> = error
        .split(is_py_space)
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return Some("订阅操作失败，请刷新后重试".to_owned());
    }
    Some(words.join(" ").chars().take(MAX_ERROR_CHARS).collect())
}

/// 单个任务的执行状态（`SubscriptionExecutionStatus`）。
#[must_use]
pub fn task_status(task: &TaskSnapshot, submitted: i64) -> Value {
    let queued = task.state == "queued";
    let state = if task.state == "running" {
        if task.cancel_requested {
            "cancelling"
        } else if task.phase.is_empty() {
            "running"
        } else {
            &task.phase
        }
    } else if queued && ACTIVE_STATES.contains(&task.phase.as_str()) {
        &task.phase
    } else {
        &task.state
    };
    json!({
        "state": state,
        "phase": state,
        "updated_at": task.updated_at,
        "source": task.source,
        "batch_id": task.batch_id,
        "task_id": task.task_id,
        "current_site_id": task.current_site_id,
        "next_run_at": task.available_at.as_ref().filter(|_| queued),
        "error": safe_error(task.last_error.as_deref()),
        "can_cancel": ACTIVE_STATES.contains(&state),
        "submitted_count": submitted,
    })
}

/// 批次进度（`SubscriptionBatchStatus`）；`tasks` 按批内次序给出。
#[must_use]
pub fn batch_status(batch: &BatchSnapshot, tasks: &[(TaskSnapshot, ActivityDigest)]) -> Value {
    let current = ["running", "queued"].iter().find_map(|state| {
        tasks
            .iter()
            .map(|(task, _)| task)
            .find(|t| t.state == *state)
    });
    let counts: Map<String, Value> = DOWNLOAD_COUNTS
        .iter()
        .map(|key| {
            let total: i64 = tasks
                .iter()
                .filter_map(|(_, digest)| digest.download_counts.get(*key))
                .sum();
            ((*key).to_owned(), json!(total))
        })
        .collect();
    let downloads: Vec<&Value> = tasks
        .iter()
        .flat_map(|(_, digest)| &digest.downloads)
        .take(MAX_DOWNLOADS)
        .collect();
    let omitted = counts["submitted"].as_i64().unwrap_or(0)
        - i64::try_from(downloads.len()).unwrap_or(i64::MAX);
    let mut reasons: HashMap<String, i64> = HashMap::new();
    for (reason, count) in tasks.iter().flat_map(|(_, d)| &d.rejection_reasons) {
        *reasons.entry(reason.clone()).or_default() += count;
    }
    let reasons: Map<String, Value> = ranked(reasons)
        .into_iter()
        .map(|(reason, count)| (reason, json!(count)))
        .collect();
    let rejected: i64 = tasks.iter().map(|(_, d)| d.rejected_count).sum();
    json!({
        "batch_id": batch.batch_id,
        "source": batch.source,
        "state": batch.state,
        "phase": current.map_or(&batch.state, |task| &task.phase),
        "total_count": batch.total_count,
        "processed_count":
            batch.finished_count + batch.failed_count + batch.cancelled_count + batch.skipped_count,
        "finished_count": batch.finished_count,
        "failed_count": batch.failed_count,
        "cancelled_count": batch.cancelled_count,
        "created_at": batch.created_at,
        "updated_at": batch.updated_at,
        "download_counts": counts,
        "downloads": downloads,
        "downloads_omitted": omitted.max(0),
        "rejected_count": rejected,
        "rejection_reasons": reasons,
        "skipped_count": batch.skipped_count,
        "current_subscription_id": current.map(|task| task.subscription_id),
        "current_site_id": current.and_then(|task| task.current_site_id),
        "error": safe_error(batch.last_error.as_deref()),
        "can_cancel": matches!(batch.state.as_str(), "queued" | "running" | "cancelling")
            && !batch.cancel_requested,
    })
}

/// 从数据库读取执行状态。
#[derive(Debug, Clone)]
pub struct ExecutionStatus {
    pool: PgPool,
}

/// `None` 表示不限制；否则批次内的订阅必须全部可访问，没有任务的批次也不可见。
fn accessible(tasks: &[(TaskSnapshot, ActivityDigest)], ids: Option<&HashSet<i64>>) -> bool {
    ids.is_none_or(|ids| {
        !tasks.is_empty() && tasks.iter().all(|(t, _)| ids.contains(&t.subscription_id))
    })
}

fn json_column(row: &PgRow, name: &str) -> QueueResult<Value> {
    let text: Option<String> = row.try_get(name)?;
    text.map_or(Ok(Value::Null), |text| {
        serde_json::from_str(&text).map_err(|e| QueueError::Payload(format!("{name}：{e}")))
    })
}

impl ExecutionStatus {
    /// 以连接池创建。
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 各订阅最近一次搜索任务的状态；没有任务的订阅不出现。
    pub async fn latest(&self, subscription_ids: &[i64]) -> QueueResult<HashMap<i64, Value>> {
        if subscription_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let sql = format!(
            "SELECT {TASK_COLUMNS}, a.counts::text AS counts FROM ( \
                 SELECT DISTINCT ON (subscription_id) * FROM subscriptionsearchtask \
                 WHERE subscription_id = ANY($1) ORDER BY subscription_id, updated_at DESC, id DESC) t \
             LEFT JOIN subscribeactivity a ON a.event_id = t.task_id"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(subscription_ids)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                let task = TaskSnapshot::from_row(row)?;
                let counts = download_counts(&json_column(row, "counts")?);
                let submitted = counts.get("submitted").copied().unwrap_or(0);
                Ok((task.subscription_id, task_status(&task, submitted)))
            })
            .collect()
    }

    /// 最近更新的批次，只含 `accessible_ids` 能完整覆盖的；先取最近 `limit` 个再筛选，结果可能更少。
    pub async fn list_batches(
        &self,
        accessible_ids: Option<&HashSet<i64>>,
        limit: i64,
    ) -> QueueResult<Vec<Value>> {
        let sql = format!(
            "SELECT {BATCH_COLUMNS} FROM subscriptionsearchbatch WHERE total_count > 0 \
             ORDER BY updated_at DESC, id DESC LIMIT $1"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(limit.clamp(1, MAX_BATCHES))
            .fetch_all(&self.pool)
            .await?;
        let batches = rows
            .iter()
            .map(BatchSnapshot::from_row)
            .collect::<Result<Vec<_>, _>>()?;
        self.project(&batches, accessible_ids).await
    }

    /// 一个批次；不存在或没有完整访问权时为 `None`。
    pub async fn get_batch(
        &self,
        batch_id: &str,
        accessible_ids: Option<&HashSet<i64>>,
    ) -> QueueResult<Option<Value>> {
        let sql =
            format!("SELECT {BATCH_COLUMNS} FROM subscriptionsearchbatch WHERE batch_id = $1");
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(batch_id)
            .fetch_optional(&self.pool)
            .await?;
        let batch = row.as_ref().map(BatchSnapshot::from_row).transpose()?;
        Ok(self.project(batch.as_slice(), accessible_ids).await?.pop())
    }

    async fn project(
        &self,
        batches: &[BatchSnapshot],
        accessible_ids: Option<&HashSet<i64>>,
    ) -> QueueResult<Vec<Value>> {
        let ids: Vec<&str> = batches.iter().map(|b| b.batch_id.as_str()).collect();
        let sql = format!(
            "SELECT {TASK_COLUMNS}, a.counts::text AS counts, a.details::text AS details \
             FROM subscriptionsearchtask t LEFT JOIN subscribeactivity a ON a.event_id = t.task_id \
             WHERE t.batch_id = ANY($1) ORDER BY t.position, t.id"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(&ids)
            .fetch_all(&self.pool)
            .await?;
        let mut tasks: HashMap<String, Vec<(TaskSnapshot, ActivityDigest)>> = HashMap::new();
        for row in &rows {
            let task = TaskSnapshot::from_row(row)?;
            let digest = ActivityDigest::new(
                &task,
                &json_column(row, "counts")?,
                &json_column(row, "details")?,
            );
            tasks
                .entry(task.batch_id.clone())
                .or_default()
                .push((task, digest));
        }
        Ok(batches
            .iter()
            .filter_map(|batch| {
                let tasks = tasks.remove(&batch.batch_id).unwrap_or_default();
                accessible(&tasks, accessible_ids).then(|| batch_status(batch, &tasks))
            })
            .collect())
    }
}

impl ExecutionStatusSource for ExecutionStatus {
    fn for_subscriptions<'a>(
        &'a self,
        subscribe_ids: &'a [i64],
    ) -> BoxFuture<'a, Result<HashMap<i64, Value>, String>> {
        Box::pin(async move { self.latest(subscribe_ids).await.map_err(|e| e.to_string()) })
    }
}
