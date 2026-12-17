//! `transfersettlementreceipt` 表（Python `app/db/models/transfersettlementreceipt.py`）：按任务连续
//! 追加的终态结算回执，旧修订永不覆盖。

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::error::{HistoryError, HistoryResult};

macro_rules! select_receipts {
    ($tail:literal) => {
        concat!(
            "SELECT id, task_id, history_id, settlement_revision, outcome, execution_fingerprint, \
             lease_token, history_status, src, src_storage, pending_deleted, error, created_at, \
             updated_at FROM transfersettlementreceipt ",
            $tail
        )
    };
}

/// 一条结算回执。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub struct ReceiptRow {
    pub id: i32,
    pub task_id: String,
    pub history_id: i32,
    pub settlement_revision: i32,
    pub outcome: String,
    pub execution_fingerprint: String,
    pub lease_token: String,
    pub history_status: bool,
    pub src: Option<String>,
    pub src_storage: Option<String>,
    pub pending_deleted: bool,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ReceiptRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            task_id: row.try_get("task_id")?,
            history_id: row.try_get("history_id")?,
            settlement_revision: row.try_get("settlement_revision")?,
            outcome: row.try_get("outcome")?,
            execution_fingerprint: row.try_get("execution_fingerprint")?,
            lease_token: row.try_get("lease_token")?,
            history_status: row.try_get("history_status")?,
            src: row.try_get("src")?,
            src_storage: row.try_get("src_storage")?,
            pending_deleted: row.try_get("pending_deleted")?,
            error: row.try_get("error")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// `get_latest_by_task_id`：结算版本最大的一条。
pub async fn get_latest_by_task_id(
    conn: &mut PgConnection,
    task_id: &str,
) -> HistoryResult<Option<ReceiptRow>> {
    if task_id.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(select_receipts!(
        "WHERE task_id = $1 ORDER BY settlement_revision DESC LIMIT 1"
    ))
    .bind(task_id)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(ReceiptRow::from_row).transpose()?)
}

/// `get_by_identity`：按原始执行身份读取。
pub async fn get_by_identity(
    conn: &mut PgConnection,
    task_id: &str,
    execution_fingerprint: &str,
    lease_token: &str,
    outcome: &str,
) -> HistoryResult<Option<ReceiptRow>> {
    if [task_id, execution_fingerprint, lease_token, outcome]
        .iter()
        .any(|v| v.is_empty())
    {
        return Ok(None);
    }
    let row = sqlx::query(select_receipts!(
        "WHERE task_id = $1 AND execution_fingerprint = $2 AND lease_token = $3 AND outcome = $4 \
         ORDER BY settlement_revision DESC LIMIT 1"
    ))
    .bind(task_id)
    .bind(execution_fingerprint)
    .bind(lease_token)
    .bind(outcome)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(ReceiptRow::from_row).transpose()?)
}

/// `stage_append` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct ReceiptAppend {
    pub task_id: String,
    pub history_id: i32,
    pub settlement_revision: i32,
    pub outcome: String,
    pub execution_fingerprint: String,
    pub lease_token: String,
    pub history_status: bool,
    pub src: Option<String>,
    pub src_storage: Option<String>,
    pub pending_deleted: bool,
    pub error: Option<String>,
    pub settled_at: String,
}

/// `stage_append`：修订从 1 开始且连续递增，同一执行身份只能追加一次。
pub async fn stage_append(
    conn: &mut PgConnection,
    append: &ReceiptAppend,
) -> HistoryResult<ReceiptRow> {
    if append.task_id.is_empty()
        || append.history_id == 0
        || append.settlement_revision == 0
        || append.outcome.is_empty()
        || append.execution_fingerprint.is_empty()
        || append.lease_token.is_empty()
        || append.settled_at.is_empty()
    {
        return Err(HistoryError::invalid("整理结算回执缺少稳定身份或结果证据"));
    }
    if append.outcome != "succeeded" && append.outcome != "failed" {
        return Err(HistoryError::invalid(format!(
            "不支持的整理结算结果：{}",
            append.outcome
        )));
    }
    if get_by_identity(
        &mut *conn,
        &append.task_id,
        &append.execution_fingerprint,
        &append.lease_token,
        &append.outcome,
    )
    .await?
    .is_some()
    {
        return Err(HistoryError::invalid(
            "同一整理执行身份不能追加多个结算修订",
        ));
    }
    match get_latest_by_task_id(&mut *conn, &append.task_id).await? {
        None if append.settlement_revision != 1 => {
            return Err(HistoryError::invalid("整理结算回执必须从修订 1 开始"));
        }
        Some(latest) if append.settlement_revision != latest.settlement_revision + 1 => {
            return Err(HistoryError::invalid("整理结算回执修订必须连续递增"));
        }
        _ => {}
    }
    let row = sqlx::query(
        "INSERT INTO transfersettlementreceipt (task_id, history_id, settlement_revision, outcome, \
         execution_fingerprint, lease_token, history_status, src, src_storage, pending_deleted, error, \
         created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12) \
         RETURNING id, task_id, history_id, settlement_revision, outcome, execution_fingerprint, \
         lease_token, history_status, src, src_storage, pending_deleted, error, created_at, updated_at",
    )
    .bind(&append.task_id)
    .bind(append.history_id)
    .bind(append.settlement_revision)
    .bind(&append.outcome)
    .bind(&append.execution_fingerprint)
    .bind(&append.lease_token)
    .bind(append.history_status)
    .bind(&append.src)
    .bind(&append.src_storage)
    .bind(append.pending_deleted)
    .bind(&append.error)
    .bind(&append.settled_at)
    .fetch_one(conn)
    .await?;
    Ok(ReceiptRow::from_row(&row)?)
}
