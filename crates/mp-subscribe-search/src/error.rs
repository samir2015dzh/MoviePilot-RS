//! 订阅搜索一轮执行的结束原因，以及写入日志、任务和活动前的脱敏。

use mp_search::error::SearchError;
use mp_subscribe::SubscribeError;
use mp_subscribe::missing::MissingError;
use mp_subscribe::round::{RoundEnd, RoundError};
use mp_subscribe_queue::{QueueError, SearchDeferred};

/// 一轮搜索没有正常走完的原因。
#[derive(Debug, thiserror::Error)]
pub enum SearchFailure {
    /// 已取消、正在停机，或自动搜索期间订阅被暂停、删除。
    #[error("搜索已停止")]
    Cancelled,
    /// 超过协作执行时限。
    #[error("这次搜索用时过长，已停止")]
    Expired,
    /// 任务租约已不属于本执行者；不能再写结果或提交下载。
    #[error("搜索检查点所有权已失效")]
    LostLease,
    /// 站点暂时不可用或时间片用完，稍后继续。
    #[error("{}", .0.message)]
    Deferred(SearchDeferred),
    /// 所有站点都没有搜成。
    #[error("{0}")]
    Sites(String),
    /// 媒体库对账或订阅操作失败；其中缺集未知见 [`MissingError::is_unknown`]。
    #[error(transparent)]
    Missing(#[from] MissingError),
    /// 搜索依赖出错。
    #[error("{0}")]
    Search(SearchError),
    /// 队列或检查点读写失败。
    #[error(transparent)]
    Queue(#[from] QueueError),
}

impl From<SearchError> for SearchFailure {
    fn from(error: SearchError) -> Self {
        match error {
            SearchError::Cancelled => Self::Cancelled,
            error => Self::Search(error),
        }
    }
}

impl From<SubscribeError> for SearchFailure {
    fn from(error: SubscribeError) -> Self {
        Self::Missing(MissingError::Subscribe(error))
    }
}

impl From<sqlx::Error> for SearchFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::from(SubscribeError::from(error))
    }
}

impl RoundError for SearchFailure {
    fn round_end(&self) -> RoundEnd {
        match self {
            Self::Deferred(deferred) => deferred.round_end(),
            Self::Cancelled => RoundEnd::Cancelled,
            _ => RoundEnd::Failed,
        }
    }
}

/// 一轮搜索各步骤的结果。
pub type SearchOutcome<T> = Result<T, SearchFailure>;
