//! 站点子系统的错误。

/// 站点仓储与用例的错误。
#[derive(Debug, thiserror::Error)]
pub enum SiteError {
    /// 数据库错误。
    #[error("数据库错误：{0}")]
    Db(#[from] sqlx::Error),
    /// JSON 列无法解析。
    #[error("JSON 列解析失败：{0}")]
    Json(String),
    /// 行值不能通过接口模型校验（Python pydantic `ValidationError`）。
    #[error("站点数据校验失败：{0}")]
    Validation(String),
    /// 地址无法切分（Python `urlparse` 的 `ValueError`）。
    #[error("{0}")]
    Url(#[from] mp_torrent::pyurl::UrlError),
    /// 已有另一站点占用域名（Python `SiteDomainConflictError`）。
    #[error("站点已存在")]
    DomainConflict,
    /// 写入字段不在站点模型内（Python `SiteMutation` 的 `ValueError`）。
    #[error("站点写入包含未知字段: {0}")]
    UnknownField(String),
}

/// 站点子系统的结果。
pub type SiteResult<T> = Result<T, SiteError>;
