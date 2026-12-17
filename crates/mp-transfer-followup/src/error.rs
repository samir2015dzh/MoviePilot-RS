//! AI 队列错误。

use mp_history::HistoryError;
use mp_outbox::OutboxError;
use mp_transfer::error::TransferError;

/// AI 队列操作错误（Python `TransferAiQueueError` 及其子类；存储故障单独归类）。
#[derive(Debug, thiserror::Error)]
pub enum AiQueueError {
    /// 指定条目不存在（`TransferAiQueueNotFoundError`）。
    #[error("{0}")]
    NotFound(String),
    /// 已被认领、租约失效或状态不允许当前操作（`TransferAiQueueConflictError`）。
    #[error("{0}")]
    Conflict(String),
    /// 数据库、Outbox 暂存或持久整理任务操作失败。
    #[error("{0}")]
    Storage(String),
}

impl AiQueueError {
    /// 构造冲突错误。
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// 构造未找到错误。
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }
}

impl From<HistoryError> for AiQueueError {
    fn from(error: HistoryError) -> Self {
        match error {
            HistoryError::NotFound(message) => Self::NotFound(message),
            HistoryError::Conflict(message) => Self::Conflict(message),
            other => Self::Storage(other.to_string()),
        }
    }
}

impl From<sqlx::Error> for AiQueueError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(format!("数据库错误：{error}"))
    }
}

impl From<OutboxError> for AiQueueError {
    fn from(error: OutboxError) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<TransferError> for AiQueueError {
    /// 持久整理任务的读取、授权失败不属于队列错误（Python 原样抛出，接口按内部错误处理）。
    fn from(error: TransferError) -> Self {
        Self::Storage(error.to_string())
    }
}

/// 结果别名。
pub type AiQueueResult<T> = Result<T, AiQueueError>;
