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

/// 日志用的错误文本：地址整体隐去，其中可能带有 passkey、RSS 密钥或下载链接。
#[must_use]
pub fn redact(error: &str) -> String {
    let secret = |text: &str| text.contains("://") || text.contains("magnet:");
    let boundary = |c: char| c.is_whitespace() || "\"'<>（）()，。；".contains(c);
    let mut out = String::with_capacity(error.len());
    let mut rest = error;
    while !rest.is_empty() {
        let end = rest.find(boundary).unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        out.push_str(if secret(word) { "<地址>" } else { word });
        let step = tail.chars().next().map_or(0, char::len_utf8);
        out.push_str(&tail[..step]);
        rest = &tail[step..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn addresses_are_hidden() {
        assert_eq!(
            redact("请求 (https://pt.example/download?id=1&passkey=k) 失败"),
            "请求 (<地址>) 失败"
        );
        assert_eq!(redact("magnet:?xt=urn:btih:abc 无效"), "<地址> 无效");
        assert_eq!(redact("数据库错误：超时"), "数据库错误：超时");
    }
}
