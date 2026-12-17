//! 整理准入与规划的错误类型（对应 Python 各异常类）。

use mp_history::HistoryError;

/// 准入、规划、租约与恢复错误。每个变体对应一个 Python 异常类，消息文字与 Python 相同。
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    /// 参数或持久载荷无效（Python `ValueError`）。
    #[error("{0}")]
    Invalid(String),
    /// 同一源文件以不同输入重复准入、指纹不一致（Python `TransferAdmissionConflictError`）。
    #[error("{0}")]
    Conflict(String),
    /// 检查点无法从当前状态推进（Python `TransferPlanningStateError`）。
    #[error("{0}")]
    PlanningState(String),
    /// 执行者失去租约（Python `TransferLeaseLostError`）。
    #[error("{0}")]
    LeaseLost(String),
    /// 持久登记无法投影为准入事实（Python `TransferAdmissionProjectionError`）。
    #[error("{0}")]
    Projection(String),
    /// 规划被业务规则拒绝（Python `TransferPlanningRejectedError`）。
    #[error("{0}")]
    Rejected(String),
    /// 执行记录不完整（Python `TransferExecutionConflictError`）。
    #[error("{0}")]
    ExecutionConflict(String),
    /// 其他运行期错误（Python `RuntimeError`、`OSError` 等）。
    #[error("{0}")]
    Runtime(String),
    /// 数据库错误。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
}

impl TransferError {
    /// 构造 [`TransferError::Invalid`]。
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    /// 构造 [`TransferError::Conflict`]。
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// 构造 [`TransferError::PlanningState`]。
    pub fn planning_state(message: impl Into<String>) -> Self {
        Self::PlanningState(message.into())
    }

    /// 构造 [`TransferError::LeaseLost`]。
    pub fn lease_lost(message: impl Into<String>) -> Self {
        Self::LeaseLost(message.into())
    }

    /// 构造 [`TransferError::Runtime`]。
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    /// 对应的 Python 异常类名（契约比较用）。
    #[must_use]
    pub fn python_type(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "ValueError",
            Self::Conflict(_) => "TransferAdmissionConflictError",
            Self::PlanningState(_) => "TransferPlanningStateError",
            Self::LeaseLost(_) => "TransferLeaseLostError",
            Self::Projection(_) => "TransferAdmissionProjectionError",
            Self::Rejected(_) => "TransferPlanningRejectedError",
            Self::ExecutionConflict(_) => "TransferExecutionConflictError",
            Self::Runtime(_) => "RuntimeError",
            Self::Db(_) => "DatabaseError",
        }
    }

    /// 是否为数据库唯一约束冲突（Python `IntegrityError`）。
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        matches!(self, Self::Db(sqlx::Error::Database(error)) if error.is_unique_violation())
    }
}

impl From<HistoryError> for TransferError {
    fn from(error: HistoryError) -> Self {
        match error {
            HistoryError::Db(error) => Self::Db(error),
            HistoryError::Invalid(message) => Self::Invalid(message),
            HistoryError::Conflict(message) => Self::ExecutionConflict(message),
            HistoryError::NotFound(message) => Self::Runtime(message),
        }
    }
}

/// 结果别名。
pub type TransferResult<T> = Result<T, TransferError>;
