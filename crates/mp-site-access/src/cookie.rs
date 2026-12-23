//! 用账号密码更新站点 Cookie（Python `SiteChain.update_cookie`，工单 #70）。

use mp_site::{SiteMutation, SiteRecord, SiteResult, repository};
use mp_sitebridge::browser::BrowserCredentials;
use serde_json::Value;
use sqlx::PgPool;

use crate::browser::{LoginRequest, SiteLogin};

/// 默认超时秒数（站点没有配置时）。
const DEFAULT_TIMEOUT: u64 = 60;

/// 更新结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieUpdate {
    /// 是否已保存新的 Cookie
    pub success: bool,
    /// 失败说明；成功时为空
    pub message: String,
    /// 需要接着补全 RSS 链接的站点域名（Python 在这里调用 `ensure_site_rss`；由调用方经 `mp-rss` 完成）
    pub rss_domain: Option<String>,
}

impl CookieUpdate {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            rss_domain: None,
        }
    }
}

/// 登录站点并保存 Cookie 与 User-Agent。不发布站点事件（同 Python：直接写站点仓储，不经过站点写命令）。
///
/// `same_host` 见 [`LoginRequest::same_host`]。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_cookie(
    pool: &PgPool,
    login: &dyn SiteLogin,
    site: &SiteRecord,
    credentials: BrowserCredentials,
    same_host: bool,
) -> SiteResult<CookieUpdate> {
    if site.url.is_empty() {
        return Ok(CookieUpdate::fail("站点配置不完整"));
    }
    if credentials.username.is_empty() || credentials.password.is_empty() {
        return Ok(CookieUpdate::fail("参数错误"));
    }
    let request = LoginRequest {
        url: site.url.clone(),
        credentials,
        proxy: site.proxy.is_some_and(|proxy| proxy != 0),
        timeout: site
            .timeout
            .and_then(|timeout| u64::try_from(timeout).ok())
            .filter(|timeout| *timeout > 0)
            .unwrap_or(DEFAULT_TIMEOUT),
        same_host,
    };
    let Some(result) = login.login(request).await else {
        return Ok(CookieUpdate::fail("未知错误"));
    };
    let Some(cookie) = result.cookie.filter(|cookie| !cookie.is_empty()) else {
        return Ok(CookieUpdate::fail(result.message));
    };
    let mutation = SiteMutation::new([
        ("cookie".to_owned(), Value::from(cookie)),
        ("ua".to_owned(), Value::from(result.ua)),
    ])?;
    let mut tx = pool.begin().await?;
    let updated = if repository::update(&mut tx, site.id, &mutation).await? {
        repository::get(&mut tx, site.id).await?
    } else {
        None
    };
    tx.commit().await?;
    let Some(updated) = updated else {
        return Ok(CookieUpdate::fail("站点已删除，Cookie未保存"));
    };
    Ok(CookieUpdate {
        success: true,
        message: result.message,
        rss_domain: updated.domain.filter(|domain| !domain.is_empty()),
    })
}
