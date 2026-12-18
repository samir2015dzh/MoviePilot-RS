//! 资源种子获取（`app/chain/download/submission.py` 的 `_DownloadResourceOwner` 中
//! 站点凭据补齐、换票缓存、签名地址刷新与 `download_torrent`）。
//!
//! 换票与签名地址刷新只留端口，默认「不可用」，随 P6 接入；失败通知交给调用方。

use std::fmt::Write as _;
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use sqlx::{PgPool, Row};

use crate::helper::{DownloadRequest, TorrentContent, TorrentHelper};
use crate::identity::{ResourceRef, resource_identity};
use crate::parse::torrent_file_info;
use crate::pyurl::{self, Netloc};
use crate::ratelimit::rate_limit_cooldown;
use crate::transport::BoxFuture;

/// 待下载资源（`TorrentInfo` 中下载用到的字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentSource {
    /// 身份字段与下载地址
    pub resource: ResourceRef,
    /// 标题
    pub title: String,
    /// 站点 Cookie
    pub site_cookie: Option<String>,
    /// 站点 User-Agent
    pub site_ua: Option<String>,
    /// 是否使用代理
    pub site_proxy: bool,
}

impl TorrentSource {
    fn enclosure(&self) -> &str {
        self.resource.enclosure.as_deref().unwrap_or("")
    }
}

/// 站点表中下载凭据用到的列。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteCredential {
    /// 站点 ID
    pub id: i64,
    /// 站点地址
    pub url: String,
    /// Cookie
    pub cookie: Option<String>,
    /// User-Agent
    pub ua: Option<String>,
}

/// 只读站点凭据来源（Python `site_repository.get/list`）。错误只用于日志分类，不带连接信息。
pub trait SiteCredentialSource: Send + Sync {
    /// 按 ID 读取。
    fn get(&self, id: i64) -> BoxFuture<'_, Result<Option<SiteCredential>, String>>;
    /// 读取全部站点。
    fn list(&self) -> BoxFuture<'_, Result<Vec<SiteCredential>, String>>;
}

/// 基于 `site` 表的只读凭据来源。
#[derive(Debug, Clone)]
pub struct PgSiteCredentials {
    pool: PgPool,
}

impl PgSiteCredentials {
    /// 以连接池创建。
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn site_row(row: &sqlx::postgres::PgRow) -> Result<SiteCredential, sqlx::Error> {
    Ok(SiteCredential {
        id: i64::from(row.try_get::<i32, _>("id")?),
        url: row.try_get("url")?,
        cookie: row.try_get("cookie")?,
        ua: row.try_get("ua")?,
    })
}

fn error_kind(err: &sqlx::Error) -> String {
    // 只保留类型，避免把数据库连接信息写进日志。
    match err {
        sqlx::Error::Database(_) => "DatabaseError",
        sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => "PoolError",
        sqlx::Error::Io(_) | sqlx::Error::Tls(_) => "ConnectionError",
        _ => "QueryError",
    }
    .to_owned()
}

impl SiteCredentialSource for PgSiteCredentials {
    fn get(&self, id: i64) -> BoxFuture<'_, Result<Option<SiteCredential>, String>> {
        Box::pin(async move {
            let Ok(id) = i32::try_from(id) else {
                return Ok(None);
            };
            let row = sqlx::query("SELECT id, url, cookie, ua FROM site WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| error_kind(&err))?;
            row.as_ref()
                .map(site_row)
                .transpose()
                .map_err(|err| error_kind(&err))
        })
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<SiteCredential>, String>> {
        Box::pin(async move {
            let rows = sqlx::query("SELECT id, url, cookie, ua FROM site ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .map_err(|err| error_kind(&err))?;
            rows.iter()
                .map(site_row)
                .collect::<Result<_, _>>()
                .map_err(|err| error_kind(&err))
        })
    }
}

/// 换票失败（Python 分别为 `RateLimitExceededException` 与 `ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndirectError {
    /// 站点限流
    RateLimited(String),
    /// 换票失败
    Failed(String),
}

/// 换票端口（`_resolve_indirect_download_url`），随 P6 接入。
pub trait IndirectDownloadResolver: Send + Sync {
    /// 解析索引器编码的换票请求，返回临时下载地址或磁力链接。
    fn resolve<'a>(
        &'a self,
        enclosure: &'a str,
        ua: Option<&'a str>,
        cookie: Option<&'a str>,
        site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<String, IndirectError>>;
}

/// P6 接入前的换票端口：一律不可用。
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableIndirectResolver;

/// 换票能力未接入时的失败原因。
pub const INDIRECT_UNAVAILABLE: &str = "换票失败：站点换票能力不可用";

impl IndirectDownloadResolver for UnavailableIndirectResolver {
    fn resolve<'a>(
        &'a self,
        _enclosure: &'a str,
        _ua: Option<&'a str>,
        _cookie: Option<&'a str>,
        _site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<String, IndirectError>> {
        Box::pin(async { Err(IndirectError::Failed(INDIRECT_UNAVAILABLE.to_owned())) })
    }
}

/// 签名地址刷新端口（`_refresh_signed_torrent`），随 P6 接入。成功时就地更新
/// `enclosure`、`page_url`、`site_cookie`、`site_ua`、`site_proxy` 并返回 `true`。
pub trait SignedTorrentRefresher: Send + Sync {
    /// 查找同站同身份的新地址。
    fn refresh<'a>(&'a self, torrent: &'a mut TorrentSource) -> BoxFuture<'a, bool>;
}

/// P6 接入前的刷新端口：一律不可用。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSignedRefresh;

impl SignedTorrentRefresher for NoSignedRefresh {
    fn refresh<'a>(&'a self, _torrent: &'a mut TorrentSource) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// 资源身份端口（Python 优先使用索引器适配器路径里的 ID，随 P6 接入）；默认是通用规则。
pub trait ResourceIdentity: Send + Sync {
    /// 资源身份。
    fn identity(&self, torrent: &ResourceRef) -> Option<(String, String)> {
        resource_identity(torrent)
    }
}

/// 通用资源身份。
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultResourceIdentity;

impl ResourceIdentity for DefaultResourceIdentity {}

/// `resolve_site_user_agent`：站点配置 > 通用配置 > 默认值。
#[must_use]
pub fn resolve_site_user_agent(
    site_ua: Option<&str>,
    configured_ua: Option<&str>,
    default_ua: &str,
    host_default_ua: Option<&str>,
) -> String {
    let default = mp_config::py_strip(default_ua);
    let host_default = host_default_ua.map_or(default, mp_config::py_strip);
    let site = site_ua.map_or("", mp_config::py_strip);
    if !site.is_empty() && site != default && site != host_default {
        return site.to_owned();
    }
    let configured = configured_ua.map_or("", mp_config::py_strip);
    if !configured.is_empty() {
        return configured.to_owned();
    }
    if !site.is_empty() && site == default {
        return site.to_owned();
    }
    default.to_owned()
}

/// `_credential_origin`：仅返回无内嵌账号的 HTTP 来源。
#[must_use]
pub fn credential_origin(url: Option<&str>) -> Option<(String, String, u16)> {
    let parts = pyurl::urlsplit_raw(url.unwrap_or("")).ok()?;
    let scheme = parts.scheme?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let netloc = Netloc(parts.netloc.as_deref().unwrap_or(""));
    let host = netloc.hostname()?;
    if netloc.username().is_some() || netloc.password().is_some() {
        return None;
    }
    let port = match netloc.port().ok()? {
        Some(port) => port,
        None if scheme == "https" => 443,
        None => 80,
    };
    Some((scheme, host, port))
}

/// Python `json.dumps` 默认参数（`ensure_ascii=True`）的字符串编码。
fn py_json_str(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `_indirect_torrent_cache_key`：以资源身份和换票凭据隔离缓存，临时链接不参与键。
#[must_use]
pub fn indirect_torrent_cache_key(
    identity: Option<&(String, String)>,
    enclosure: &str,
    site_cookie: Option<&str>,
) -> Option<String> {
    let (kind, value) = identity?;
    if !enclosure.starts_with('[') {
        return None;
    }
    let mut scope = String::from("[[");
    py_json_str(&mut scope, kind);
    scope.push_str(", ");
    py_json_str(&mut scope, value);
    scope.push_str("], ");
    py_json_str(&mut scope, enclosure);
    scope.push_str(", ");
    match site_cookie {
        Some(cookie) => py_json_str(&mut scope, cookie),
        None => scope.push_str("null"),
    }
    scope.push(']');
    Some(format!(
        "resource-{}.torrent",
        hex::encode(Sha256::digest(scope.as_bytes()))
    ))
}

/// 站点 User-Agent 解析需要的运行时配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserAgentConfig {
    /// `SITE_USER_AGENT`
    pub site_user_agent: Option<String>,
    /// 系统默认 User-Agent
    pub user_agent: String,
}

/// 资源种子获取结果（Python `download_torrent` 的三元组加失败原因）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FetchOutcome {
    /// 种子内容或磁力链接；失败为 `None`
    pub content: Option<TorrentContent>,
    /// 根目录名
    pub folder: String,
    /// 文件清单
    pub files: Vec<String>,
    /// 失败原因（Python 传给 `on_failure` 与通知的文本）；成功为 `None`
    pub failure: Option<String>,
}

/// 资源种子获取服务（`_DownloadResourceOwner` 的种子获取部分）。
#[derive(Clone)]
pub struct ResourceFetcher {
    helper: TorrentHelper,
    sites: Arc<dyn SiteCredentialSource>,
    resolver: Arc<dyn IndirectDownloadResolver>,
    refresher: Arc<dyn SignedTorrentRefresher>,
    identity: Arc<dyn ResourceIdentity>,
    ua: UserAgentConfig,
}

impl std::fmt::Debug for ResourceFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceFetcher")
            .field("helper", &self.helper)
            .finish_non_exhaustive()
    }
}

/// 内部的四元组结果。
type ContentResult = (Option<TorrentContent>, String, Vec<String>, String);

impl ResourceFetcher {
    /// 以下载服务、站点凭据来源和 UA 配置创建；换票、刷新与身份取默认实现。
    #[must_use]
    pub fn new(
        helper: TorrentHelper,
        sites: Arc<dyn SiteCredentialSource>,
        ua: UserAgentConfig,
    ) -> Self {
        Self {
            helper,
            sites,
            resolver: Arc::new(UnavailableIndirectResolver),
            refresher: Arc::new(NoSignedRefresh),
            identity: Arc::new(DefaultResourceIdentity),
            ua,
        }
    }

    /// 替换换票端口。
    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn IndirectDownloadResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// 替换签名地址刷新端口。
    #[must_use]
    pub fn with_refresher(mut self, refresher: Arc<dyn SignedTorrentRefresher>) -> Self {
        self.refresher = refresher;
        self
    }

    /// 替换资源身份端口。
    #[must_use]
    pub fn with_identity(mut self, identity: Arc<dyn ResourceIdentity>) -> Self {
        self.identity = identity;
        self
    }

    /// 下载服务。
    #[must_use]
    pub fn helper(&self) -> &TorrentHelper {
        &self.helper
    }

    /// `_with_site_credentials`：为同来源的直接下载补齐 Cookie 和缺失 UA。
    pub async fn with_site_credentials(&self, torrent: &TorrentSource) -> TorrentSource {
        if torrent
            .site_cookie
            .as_deref()
            .is_some_and(|c| !c.is_empty())
        {
            return torrent.clone();
        }
        let Some(origin) = credential_origin(torrent.resource.enclosure.as_deref()) else {
            return torrent.clone();
        };
        let site = match torrent.resource.site {
            Some(id) => self.sites.get(id).await,
            None => self.sites.list().await.map(|items| {
                let mut matches = items
                    .into_iter()
                    .filter(|item| credential_origin(Some(&item.url)).as_ref() == Some(&origin));
                match (matches.next(), matches.next()) {
                    (Some(only), None) => Some(only),
                    _ => None,
                }
            }),
        };
        let site = match site {
            Ok(site) => site,
            Err(kind) => {
                tracing::warn!("读取种子下载站点凭据失败：{kind}");
                return torrent.clone();
            }
        };
        let Some(site) = site else {
            return torrent.clone();
        };
        let Some(cookie) = site.cookie.filter(|c| !c.is_empty()) else {
            return torrent.clone();
        };
        if credential_origin(Some(&site.url)).as_ref() != Some(&origin) {
            return torrent.clone();
        }
        let mut enriched = torrent.clone();
        enriched.site_cookie = Some(cookie);
        if torrent.site_ua.as_deref().is_none_or(str::is_empty)
            && let Some(ua) = site.ua.filter(|ua| !ua.is_empty())
        {
            enriched.site_ua = Some(ua);
        }
        enriched
    }

    /// 下载资源种子（`download_torrent`）：磁力链返回自身，换票种子按资源与凭据复用本地内容。
    ///
    /// `retry` 为 `false` 时不记忆失败地址。失败时 `failure` 给出原因，通知由调用方发送。
    pub async fn download_torrent(&self, torrent: &TorrentSource, retry: bool) -> FetchOutcome {
        let enclosure = torrent.enclosure();
        if enclosure.is_empty() {
            return FetchOutcome::default();
        }
        if enclosure.starts_with("magnet:") {
            return FetchOutcome {
                content: Some(TorrentContent::Magnet(enclosure.to_owned())),
                ..FetchOutcome::default()
            };
        }
        if self.helper.is_invalid(Some(enclosure)) {
            tracing::info!("{} 命中下载失败黑名单，跳过下载", torrent.title);
            return FetchOutcome {
                failure: Some("种子已加入下载失败黑名单（24小时）".to_owned()),
                ..FetchOutcome::default()
            };
        }
        let mut enriched = self.with_site_credentials(torrent).await;
        let (content, folder, files, error) =
            if let Some(result) = self.get_torrent_content(&mut enriched, retry).await {
                result
            } else {
                let reason = if enclosure.starts_with('[') {
                    "换票失败：未获取到下载地址"
                } else {
                    "无法获取下载地址"
                };
                (None, String::new(), Vec::new(), reason.to_owned())
            };
        match content {
            Some(TorrentContent::Magnet(magnet)) => FetchOutcome {
                content: Some(TorrentContent::Magnet(magnet)),
                ..FetchOutcome::default()
            },
            Some(TorrentContent::Bytes(bytes)) if !bytes.is_empty() => FetchOutcome {
                content: Some(TorrentContent::Bytes(bytes)),
                folder,
                files,
                failure: None,
            },
            _ => {
                if retry && !enclosure.starts_with('[') && error.contains("种子数据有误") {
                    self.helper.add_invalid(enclosure);
                }
                tracing::error!("下载种子文件失败：{}，{}", torrent.title, error);
                FetchOutcome {
                    failure: Some(if error.is_empty() {
                        "下载种子内容为空".to_owned()
                    } else {
                        error
                    }),
                    ..FetchOutcome::default()
                }
            }
        }
    }

    /// `_get_torrent_content`：先读取已验证的换票种子内容；失败与磁力链不缓存。
    async fn get_torrent_content(
        &self,
        torrent: &mut TorrentSource,
        retry: bool,
    ) -> Option<ContentResult> {
        let enclosure = torrent.enclosure().to_owned();
        if enclosure.is_empty() {
            return None;
        }
        let identity = self.identity.identity(&torrent.resource);
        let cache_key = indirect_torrent_cache_key(
            identity.as_ref(),
            &enclosure,
            torrent.site_cookie.as_deref(),
        );
        let cache = self.helper.cache();
        if let Some(key) = cache_key.as_deref() {
            match cache.get(key) {
                Ok(Some(cached)) if !cached.is_empty() => {
                    let (folder, files) = torrent_file_info(&cached);
                    if !files.is_empty() {
                        return Some((
                            Some(TorrentContent::Bytes(cached)),
                            folder,
                            files,
                            String::new(),
                        ));
                    }
                    if let Err(err) = cache.delete(key) {
                        tracing::error!("删除换票种子缓存 {key} 失败：{err}");
                    }
                }
                Ok(_) => {}
                Err(err) => tracing::error!("读取换票种子缓存 {key} 失败：{err}"),
            }
        }
        let mut site_cookie = torrent.site_cookie.clone();
        let indirect = enclosure.starts_with('[');
        let torrent_url = if indirect {
            let resolved = self
                .resolver
                .resolve(
                    &enclosure,
                    torrent.site_ua.as_deref(),
                    site_cookie.as_deref(),
                    torrent.resource.site,
                )
                .await;
            match resolved {
                Ok(url) => {
                    // 涉及解析地址的不使用 Cookie 下载种子，否则 MT 会出错。
                    site_cookie = None;
                    url
                }
                Err(IndirectError::RateLimited(reason)) => {
                    return Some((None, String::new(), Vec::new(), reason));
                }
                Err(IndirectError::Failed(reason)) => {
                    let reason = if reason.starts_with("换票失败：") {
                        reason
                    } else {
                        format!("换票失败：{reason}")
                    };
                    return Some((None, String::new(), Vec::new(), reason));
                }
            }
        } else {
            enclosure.clone()
        };
        if torrent_url.is_empty() {
            let reason = if indirect {
                "换票失败：未获取到下载地址"
            } else {
                "无法获取下载地址"
            };
            return Some((None, String::new(), Vec::new(), reason.to_owned()));
        }
        let (content, folder, files, mut error) = self
            .download_torrent_content(torrent, torrent_url, site_cookie, indirect, retry)
            .await;
        if indirect && content.is_none() && rate_limit_cooldown(Some(&error)).is_none() {
            // 临时票据的错误页或失效不证明原种子损坏，下一次调用仍应重新换票。
            let reason = if error.contains("种子数据有误") {
                "返回内容不是有效种子，请重新换票".to_owned()
            } else {
                error
            };
            let reason = if reason.is_empty() {
                "未下载到种子数据".to_owned()
            } else {
                reason
            };
            error = format!("临时下载地址失效：{reason}");
        }
        if let (Some(key), Some(TorrentContent::Bytes(bytes))) = (cache_key.as_deref(), &content)
            && !files.is_empty()
            && let Err(err) = cache.set(key, bytes)
        {
            tracing::error!("写入换票种子缓存 {key} 失败：{err}");
        }
        Some((content, folder, files, error))
    }

    /// `_download_torrent_content`：短时签名失效时刷新同一资源并重试一次。
    async fn download_torrent_content(
        &self,
        torrent: &mut TorrentSource,
        mut url: String,
        mut cookie: Option<String>,
        indirect: bool,
        retry: bool,
    ) -> ContentResult {
        let mut attempt = 0;
        loop {
            let expiring = self.helper.protocol().is_expiring_download_url(&url);
            let ua = resolve_site_user_agent(
                torrent.site_ua.as_deref(),
                self.ua.site_user_agent.as_deref(),
                &self.ua.user_agent,
                None,
            );
            let outcome = self
                .helper
                .download_torrent(DownloadRequest {
                    url: url.clone(),
                    cookie: cookie.clone(),
                    ua: Some(ua),
                    referer: None,
                    proxy: torrent.site_proxy,
                    cache_invalid: retry && !(indirect || expiring),
                    site_id: torrent.resource.site,
                })
                .await;
            let result = (
                outcome.content,
                outcome.folder,
                outcome.files,
                outcome.error,
            );
            if result.0.is_some() || attempt > 0 || indirect || !expiring {
                return result;
            }
            if !is_refreshable_status_error(&result.3) {
                return result;
            }
            if !self.refresher.refresh(torrent).await {
                return result;
            }
            if torrent.enclosure().is_empty() {
                return result;
            }
            url = torrent.enclosure().to_owned();
            cookie.clone_from(&torrent.site_cookie);
            attempt += 1;
        }
    }
}

/// `下载种子出错，状态码：(401|403|404|410)`。
fn is_refreshable_status_error(error: &str) -> bool {
    matches!(
        error.strip_prefix("下载种子出错，状态码："),
        Some("401" | "403" | "404" | "410")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_priority() {
        assert_eq!(
            resolve_site_user_agent(Some(" site "), Some("conf"), "def", None),
            "site"
        );
        assert_eq!(
            resolve_site_user_agent(Some("def"), Some("conf"), "def", None),
            "conf"
        );
        assert_eq!(
            resolve_site_user_agent(Some("def"), None, "def", None),
            "def"
        );
        assert_eq!(
            resolve_site_user_agent(None, Some(" "), " def ", None),
            "def"
        );
        assert_eq!(
            resolve_site_user_agent(Some("host"), None, "def", Some("host")),
            "def"
        );
    }

    #[test]
    fn origin() {
        assert_eq!(
            credential_origin(Some("https://Pt.Example.com/dl?id=1")),
            Some(("https".to_owned(), "pt.example.com".to_owned(), 443))
        );
        assert_eq!(
            credential_origin(Some("http://a.b:8080/")),
            Some(("http".to_owned(), "a.b".to_owned(), 8080))
        );
        assert_eq!(credential_origin(Some("http://u@a.b/")), None);
        assert_eq!(credential_origin(Some("ftp://a.b/")), None);
        assert_eq!(credential_origin(Some("http://a.b:99999/")), None);
        assert_eq!(credential_origin(None), None);
    }

    #[test]
    fn indirect_key() {
        let identity = ("id".to_owned(), "1:42".to_owned());
        assert!(indirect_torrent_cache_key(Some(&identity), "https://x", None).is_none());
        assert!(indirect_torrent_cache_key(None, "[a]b", None).is_none());
        let mut scope = String::new();
        py_json_str(&mut scope, "中\u{1F600}\"\\\n\u{1}");
        assert_eq!(scope, "\"\\u4e2d\\ud83d\\ude00\\\"\\\\\\n\\u0001\"");
        let key =
            indirect_torrent_cache_key(Some(&identity), "[e30=]https://x", Some("c=1")).unwrap();
        assert!(key.starts_with("resource-") && key.ends_with(".torrent"));
    }

    #[test]
    fn refreshable() {
        assert!(is_refreshable_status_error("下载种子出错，状态码：410"));
        assert!(!is_refreshable_status_error("下载种子出错，状态码：500"));
        assert!(!is_refreshable_status_error("下载种子出错，状态码：4100"));
    }
}
