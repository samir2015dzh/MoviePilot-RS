//! 订阅子系统的错误。

/// 订阅仓储与用例的错误。
#[derive(Debug, thiserror::Error)]
pub enum SubscribeError {
    /// 数据库错误。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
    /// Outbox 错误。
    #[error("{0}")]
    Outbox(#[from] mp_outbox::OutboxError),
    /// JSON 列无法解析。
    #[error("JSON 列解析失败：{0}")]
    Json(String),
    /// 目标完整身份已属于另一订阅（Python `SubscriptionIdentityConflictError`）。
    #[error("目标身份已有订阅，未迁移旧目标进度")]
    IdentityConflict,
    /// 完成快照对应的订阅已删除或活动身份已变化（Python `SubscriptionCompletionConflictError`）。
    #[error("订阅已不存在或活动身份已变化，不能完成（id={0}）")]
    CompletionConflict(i64),
    /// 唯一键仲裁后找不到既有记录（Python `RuntimeError`）。
    #[error("订阅身份仲裁后未找到既有记录")]
    ArbitrationLost,
    /// 写入值不合法：未知字段、分类引用无效（Python `ValueError`）。
    #[error("{0}")]
    Invalid(String),
    /// 媒体识别或身份转换出错（识别不到媒体不算错误）。
    #[error("媒体识别失败：{0}")]
    Recognize(String),
    /// 系统配置或过滤规则无法读取、规则无法执行。
    #[error("{0}")]
    Config(String),
    /// 待确认下载核对或批量下载的结算失败。
    #[error("{0}")]
    Download(String),
    /// 提交后的副作用执行失败；业务已提交，意图留待恢复重试。
    #[error("{0}")]
    Effect(String),
}

/// 订阅子系统的结果。
pub type SubscribeResult<T> = Result<T, SubscribeError>;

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
    fn addresses_never_reach_the_log() {
        let error = "error sending request for url (https://pt.example/rss?passkey=k&uid=1)：超时";
        assert_eq!(
            redact(error),
            "error sending request for url (<地址>)：超时"
        );
        assert_eq!(redact("magnet:?xt=urn:btih:abc 无效"), "<地址> 无效");
        assert_eq!(
            redact("数据库错误：pool timed out"),
            "数据库错误：pool timed out"
        );
        assert_eq!(redact("失败：https://a/b?k=1"), "<地址>");
    }
}
