//! 历史仓储与用例的错误类型。

/// 仓储与历史用例错误。
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// 数据库错误（含唯一约束冲突）。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
    /// 参数或持久数据不满足约束（Python `ValueError`）。
    #[error("{0}")]
    Invalid(String),
    /// 状态冲突（Python `TransferExecutionConflictError`、`TransferAiQueueConflictError` 等）。
    #[error("{0}")]
    Conflict(String),
    /// 指定记录不存在（Python `TransferAiQueueNotFoundError`）。
    #[error("{0}")]
    NotFound(String),
}

impl HistoryError {
    /// 构造 [`HistoryError::Invalid`]。
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    /// 构造 [`HistoryError::Conflict`]。
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }
}

/// 结果别名。
pub type HistoryResult<T> = Result<T, HistoryError>;
