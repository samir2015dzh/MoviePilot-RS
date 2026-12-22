//! 脱离连接使用的批次、任务与检查点快照。

use sqlx::Row as _;
use sqlx::postgres::PgRow;

use crate::error::{QueueError, QueueResult};

/// 搜索批次（Python `SearchBatchSnapshot`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSnapshot {
    /// 批次标识
    pub batch_id: String,
    /// 触发入口：`manual`、`targeted`、`new` 或 `automatic` 等
    pub source: String,
    /// `queued`、`running`、`cancelling` 或终态
    pub state: String,
    /// 优先级
    pub priority: i64,
    /// 任务总数
    pub total_count: i64,
    /// 正常完成的任务数
    pub finished_count: i64,
    /// 失败的任务数
    pub failed_count: i64,
    /// 已取消的任务数
    pub cancelled_count: i64,
    /// 已跳过的任务数
    pub skipped_count: i64,
    /// 是否已请求取消
    pub cancel_requested: bool,
    /// 创建时间
    pub created_at: String,
    /// 更新时间
    pub updated_at: String,
    /// 首个任务开始的时间
    pub started_at: Option<String>,
    /// 全部任务结束的时间
    pub finished_at: Option<String>,
    /// 最近一次任务失败的原因
    pub last_error: Option<String>,
}

/// 批次快照读取的列。
pub(crate) const BATCH_COLUMNS: &str = "batch_id, source, state, priority, total_count, finished_count, \
     failed_count, cancelled_count, skipped_count, cancel_requested, created_at, updated_at, started_at, \
     finished_at, last_error";

/// 任务快照读取的列；查询须把任务表命名为 `t`。
pub(crate) const TASK_COLUMNS: &str = "t.task_id, t.batch_id, t.subscription_id, t.source, t.priority, \
     t.position, t.state, t.phase, t.current_site_id, t.pending_site_ids::text AS pending_site_ids, \
     t.attempt_count, t.cancel_requested, t.lease_token, t.lease_expires_at, t.available_at, t.created_at, \
     t.updated_at, t.started_at, t.finished_at, t.last_error";

fn int(row: &PgRow, name: &str) -> Result<i64, sqlx::Error> {
    row.try_get::<i32, _>(name).map(i64::from)
}

impl BatchSnapshot {
    pub(crate) fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            batch_id: row.try_get("batch_id")?,
            source: row.try_get("source")?,
            state: row.try_get("state")?,
            priority: int(row, "priority")?,
            total_count: int(row, "total_count")?,
            finished_count: int(row, "finished_count")?,
            failed_count: int(row, "failed_count")?,
            cancelled_count: int(row, "cancelled_count")?,
            skipped_count: int(row, "skipped_count")?,
            cancel_requested: int(row, "cancel_requested")? != 0,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            started_at: row.try_get("started_at")?,
            finished_at: row.try_get("finished_at")?,
            last_error: row.try_get("last_error")?,
        })
    }
}

/// 搜索任务（Python `SearchTaskSnapshot`，不含活动记录里的下载摘要）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnapshot {
    /// 任务标识
    pub task_id: String,
    /// 所属批次
    pub batch_id: String,
    /// 订阅
    pub subscription_id: i64,
    /// 触发入口
    pub source: String,
    /// 优先级
    pub priority: i64,
    /// 批内次序
    pub position: i64,
    /// `queued`、`running` 或终态
    pub state: String,
    /// 用户可见的阶段
    pub phase: String,
    /// 正在访问的站点
    pub current_site_id: Option<i64>,
    /// 恢复时仍待查询的站点；`None` 表示完整搜索
    pub pending_site_ids: Option<Vec<i64>>,
    /// 认领次数
    pub attempt_count: i64,
    /// 是否已请求取消
    pub cancel_requested: bool,
    /// 当前租约令牌
    pub lease_token: Option<String>,
    /// 当前租约到期时间
    pub lease_expires_at: Option<String>,
    /// 最早可执行时间
    pub available_at: Option<String>,
    /// 创建时间
    pub created_at: String,
    /// 更新时间
    pub updated_at: String,
    /// 首次开始时间
    pub started_at: Option<String>,
    /// 结束时间
    pub finished_at: Option<String>,
    /// 等待说明或失败原因
    pub last_error: Option<String>,
}

impl TaskSnapshot {
    pub(crate) fn from_row(row: &PgRow) -> QueueResult<Self> {
        let pending: Option<String> = row.try_get("pending_site_ids")?;
        let pending_site_ids = pending
            .map(|text| serde_json::from_str::<Option<Vec<i64>>>(&text))
            .transpose()
            .map_err(|e| QueueError::Payload(format!("待搜站点：{e}")))?
            .flatten();
        Ok(Self {
            task_id: row.try_get("task_id")?,
            batch_id: row.try_get("batch_id")?,
            subscription_id: int(row, "subscription_id")?,
            source: row.try_get("source")?,
            priority: int(row, "priority")?,
            position: int(row, "position")?,
            state: row.try_get("state")?,
            phase: row.try_get("phase")?,
            current_site_id: row
                .try_get::<Option<i32>, _>("current_site_id")?
                .map(i64::from),
            pending_site_ids,
            attempt_count: int(row, "attempt_count")?,
            cancel_requested: int(row, "cancel_requested")? != 0,
            lease_token: row.try_get("lease_token")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            available_at: row.try_get("available_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            started_at: row.try_get("started_at")?,
            finished_at: row.try_get("finished_at")?,
            last_error: row.try_get("last_error")?,
        })
    }
}

/// 任务终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOutcome {
    /// 正常完成
    Completed,
    /// 失败
    Failed,
    /// 已取消
    Cancelled,
    /// 本轮无需执行
    Skipped,
}

impl TaskOutcome {
    /// 列里保存的文本。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }
}

impl std::str::FromStr for TaskOutcome {
    type Err = QueueError;

    fn from_str(state: &str) -> Result<Self, Self::Err> {
        [
            Self::Completed,
            Self::Failed,
            Self::Cancelled,
            Self::Skipped,
        ]
        .into_iter()
        .find(|outcome| outcome.as_str() == state)
        .ok_or_else(|| QueueError::Outcome(state.to_owned()))
    }
}
