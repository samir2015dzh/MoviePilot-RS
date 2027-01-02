//! 整理工作流的错误类型。

use mp_history::HistoryError;
use mp_transfer::error::TransferError;

use crate::format::FormatError;

/// 媒体数据源连不上时的说明。
pub const SOURCE_OFFLINE_MESSAGE: &str = "连接不上媒体数据源，稍后自动重试，不计入失败次数";

/// 工作流错误。
#[derive(Debug, thiserror::Error)]
pub enum FlowError {
    /// 系统停止或调用方取消（Python `OperationInterrupted`）。
    #[error("操作已中断")]
    Interrupted,
    /// 集数定位模板无效（Python `ValueError`）。
    #[error(transparent)]
    Format(#[from] FormatError),
    /// 准入、规划或租约错误。
    #[error(transparent)]
    Transfer(#[from] TransferError),
    /// 历史仓储错误。
    #[error(transparent)]
    History(#[from] HistoryError),
    /// 数据库错误。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
    /// 媒体数据源连不上，任务留待稍后重试。
    #[error("{}", SOURCE_OFFLINE_MESSAGE)]
    SourceOffline,
    /// 其他运行期错误。
    #[error("{0}")]
    Runtime(String),
}

/// 工作流结果。
pub type FlowResult<T> = Result<T, FlowError>;
