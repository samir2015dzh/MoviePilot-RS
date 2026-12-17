//! 整理执行的错误类型（Python `TransferExecutionError` 族与 `ValueError`）。

use mp_history::HistoryError;

/// 整理执行错误。
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// 数据库错误（含唯一约束冲突）。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
    /// 参数或持久数据不满足约束（Python `ValueError`）。
    #[error("{0}")]
    Invalid(String),
    /// 稳定操作身份、尝试身份或检查点证据冲突（Python `TransferExecutionConflictError`）。
    #[error("{0}")]
    Conflict(String),
    /// 写入时任务租约已失效或被接管（Python `TransferExecutionLeaseLostError`）。
    #[error("{0}")]
    LeaseLost(String),
    /// 不变量被破坏的运行时错误（Python `RuntimeError`，不参与结算重放）。
    #[error("{0}")]
    Runtime(String),
}

impl ExecError {
    /// 构造 [`ExecError::Invalid`]。
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    /// 构造 [`ExecError::Conflict`]。
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// 构造 [`ExecError::LeaseLost`]。
    pub fn lease_lost(message: impl Into<String>) -> Self {
        Self::LeaseLost(message.into())
    }

    /// Python 异常类名（契约记录用）。
    #[must_use]
    pub fn python_class(&self) -> &'static str {
        match self {
            Self::Db(_) => "IntegrityError",
            Self::Invalid(_) => "ValueError",
            Self::Conflict(_) => "TransferExecutionConflictError",
            Self::LeaseLost(_) => "TransferExecutionLeaseLostError",
            Self::Runtime(_) => "RuntimeError",
        }
    }

    /// 是否唯一约束冲突（Python `IntegrityError`）。
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        matches!(self, Self::Db(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505"))
    }
}

impl From<HistoryError> for ExecError {
    fn from(error: HistoryError) -> Self {
        match error {
            HistoryError::Db(error) => Self::Db(error),
            HistoryError::Invalid(message) => Self::Invalid(message),
            HistoryError::Conflict(message) | HistoryError::NotFound(message) => {
                Self::Conflict(message)
            }
        }
    }
}

/// 结果别名。
pub type ExecResult<T> = Result<T, ExecError>;
