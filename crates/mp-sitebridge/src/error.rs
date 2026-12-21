//! 调用辅助进程的错误。

/// 调用辅助进程失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    /// 辅助进程不可用（未就绪、自检失败、已停止）；附最近一次失败原因。
    #[error("站点资源辅助进程不可用：{0}")]
    Unavailable(String),
    /// 调用超时（方法名）。
    #[error("站点资源辅助进程调用 {0} 超时")]
    Timeout(String),
    /// 调用过程中连接断开（辅助进程退出或被重启）。
    #[error("站点资源辅助进程连接已断开")]
    Closed,
    /// 扩展或替身抛出异常（异常类型与文本）。
    #[error("站点资源扩展出错（{kind}）：{message}")]
    Remote {
        /// Python 异常类名
        kind: String,
        /// 异常文本
        message: String,
    },
    /// 返回值形态不符合约定。
    #[error("站点资源辅助进程返回值无效：{0}")]
    Protocol(String),
}
