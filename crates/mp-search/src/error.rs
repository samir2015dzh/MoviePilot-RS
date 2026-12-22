//! 结束整次搜索的错误；单个站点的失败不在此列。

/// 搜索错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    /// 订阅搜索已取消或服务正在停止
    #[error("搜索已停止")]
    Cancelled,
    /// 站点目录不可用
    #[error("{0}")]
    Sites(String),
    /// 系统配置无法读取
    #[error("读取搜索配置失败：{0}")]
    Config(String),
    /// 站点预算状态无法读写
    #[error("站点预算不可用：{0}")]
    Budget(String),
    /// 媒体识别出错
    #[error("媒体识别失败：{0}")]
    Recognize(String),
    /// 一页请求失败；只在来源的首页出现时结束搜索
    #[error("{0}")]
    Page(String),
    /// 后台任务异常退出
    #[error("搜索任务异常退出：{0}")]
    Task(String),
}
