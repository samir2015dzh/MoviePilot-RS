//! `transferexecutionstep` 表的读取与清理（Python `app/db/models/transferexecutionstep.py`）。
//!
//! 步骤的准备、尝试、完成与人工复核 CAS 属于整理状态机（#46/#47），这里只提供历史维护与
//! 放弃任务需要的部分。

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::error::HistoryResult;

macro_rules! select_steps {
    ($tail:literal) => {
        concat!(
            "SELECT id, task_id, operation_id, checkpoint_fingerprint, ordinal, phase, kind, state, \
             attempt_token, attempt_count, intent_version, intent_payload::text AS intent_payload, \
             result_version, result_payload::text AS result_payload, last_error, prepared_at, \
             started_at, completed_at, updated_at FROM transferexecutionstep ",
            $tail
        )
    };
}

/// 一行执行步骤（`json` 列保留原始文本）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub struct StepRow {
    pub id: i32,
    pub task_id: String,
    pub operation_id: String,
    pub checkpoint_fingerprint: String,
    pub ordinal: i32,
    pub phase: String,
    pub kind: String,
    pub state: String,
    pub attempt_token: Option<String>,
    pub attempt_count: i32,
    pub intent_version: i32,
    pub intent_payload: String,
    pub result_version: Option<i32>,
    pub result_payload: Option<String>,
    pub last_error: Option<String>,
    pub prepared_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub updated_at: String,
}

impl StepRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            task_id: row.try_get("task_id")?,
            operation_id: row.try_get("operation_id")?,
            checkpoint_fingerprint: row.try_get("checkpoint_fingerprint")?,
            ordinal: row.try_get("ordinal")?,
            phase: row.try_get("phase")?,
            kind: row.try_get("kind")?,
            state: row.try_get("state")?,
            attempt_token: row.try_get("attempt_token")?,
            attempt_count: row.try_get("attempt_count")?,
            intent_version: row.try_get("intent_version")?,
            intent_payload: row.try_get("intent_payload")?,
            result_version: row.try_get("result_version")?,
            result_payload: row.try_get("result_payload")?,
            last_error: row.try_get("last_error")?,
            prepared_at: row.try_get("prepared_at")?,
            started_at: row.try_get("started_at")?,
            completed_at: row.try_get("completed_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// `get_by_operation_id`。
pub async fn get_by_operation_id(
    conn: &mut PgConnection,
    operation_id: &str,
) -> HistoryResult<Option<StepRow>> {
    if operation_id.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(select_steps!("WHERE operation_id = $1 LIMIT 1"))
        .bind(operation_id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(StepRow::from_row).transpose()?)
}

/// `list_by_task_id`：按全局序号升序。
pub async fn list_by_task_id(
    conn: &mut PgConnection,
    task_id: &str,
) -> HistoryResult<Vec<StepRow>> {
    if task_id.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(select_steps!("WHERE task_id = $1 ORDER BY ordinal ASC"))
        .bind(task_id)
        .fetch_all(conn)
        .await?;
    Ok(rows
        .iter()
        .map(StepRow::from_row)
        .collect::<Result<_, sqlx::Error>>()?)
}

/// `delete_by_task_id`（`stage_delete_task`）。
pub async fn delete_by_task_id(conn: &mut PgConnection, task_id: &str) -> HistoryResult<u64> {
    if task_id.is_empty() {
        return Ok(0);
    }
    Ok(
        sqlx::query("DELETE FROM transferexecutionstep WHERE task_id = $1")
            .bind(task_id)
            .execute(conn)
            .await?
            .rows_affected(),
    )
}
