//! 队列与检查点的错误。

/// 队列、检查点与站点预算的错误。
#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    /// 数据库错误。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
    /// 不是终态的任务状态。
    #[error("不支持的订阅搜索终态：{0}")]
    Outcome(String),
    /// 检查点载荷或 JSON 列的结构不对。
    #[error("搜索检查点无法解析：{0}")]
    Payload(String),
    /// 订阅活动读写失败；只记日志，不影响队列变更。
    #[error(transparent)]
    Activity(#[from] mp_subscribe::SubscribeError),
}

/// 队列操作的结果。
pub type QueueResult<T> = Result<T, QueueError>;
