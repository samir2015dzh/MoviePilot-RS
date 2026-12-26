//! 把 `CookieCloud` 的 Cookie 同步到站点表（Python `SiteChain.sync_cookies`）。
//!
//! 每个域名：已启用的站点先做连接测试，连通则不动，否则更新 Cookie；没有启用的站点且资源包支持时，用 Cookie 探测
//! 登录状态（直连失败且配置了代理时经代理重试），成功则新增站点。Python 不更新站点的 User-Agent，这里相同。

use std::fmt::Write as _;
use std::sync::Arc;

use mp_site::repository::{self, SiteMutation};
use mp_site::{SiteError, SiteRecord, domain::site_domain};
use mp_site_access::http::{RedirectPolicy, open_get};
use mp_site_access::{SiteAccess, SiteRequest, SiteResponse, page};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use crate::client::{CookieCloudSettings, download};
use crate::value::{py_str, truthy};

/// 系统消息级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageLevel {
    /// 成功
    Success,
    /// 失败
    Error,
}

impl MessageLevel {
    /// Python 级别名。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

/// 同步过程依赖的宿主能力。
pub trait SyncHost: Send + Sync {
    /// 系统是否正在停止；停止时不再处理后续域名。
    fn stopped(&self) -> bool;
    /// 更新任务进度。
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>);
    /// 站点提交后的更新事件（`SiteUpdated`）。
    fn site_updated(&self, domain: &str);
    /// 发送系统消息（只在手动同步时）。
    fn message(&self, title: &str, text: &str, level: MessageLevel);
    /// 补全缺失的站点 RSS 地址（工单 #69）。
    fn ensure_site_rss<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, ()>;
}

/// 读取当前同步配置。
pub type SettingsSource = Arc<dyn Fn() -> CookieCloudSettings + Send + Sync>;

/// 单个域名的处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// 没有变化，也不发更新事件
    Unchanged,
    /// 资源包不支持的域名：没有变化，仍报告进度
    Unsupported,
    Updated,
    Added,
    Failed,
}

/// `CookieCloud` 站点同步。
#[derive(Clone)]
pub struct CookieCloudSync {
    access: Arc<SiteAccess>,
    settings: SettingsSource,
}

fn percent(finished: usize, total: usize) -> f64 {
    // 域名数量远小于 2^32，转换无精度损失。
    let float = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    if total == 0 {
        100.0
    } else {
        float(finished) / float(total) * 100.0
    }
}

fn data(items: Value) -> Option<Map<String, Value>> {
    match items {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// `_cookiecloud_indexer_domain`：与 Cookie 域名对应的主域名或扩展域名地址，都不对应时为域名本身。
fn indexer_address(indexer: &Value, domain: &str) -> Result<String, String> {
    let main = indexer.get("domain").into_iter();
    let extra = indexer
        .get("ext_domains")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for address in main.chain(extra).filter_map(Value::as_str) {
        if site_domain(Some(address)).map_err(|e| e.to_string())? == domain {
            return Ok(address.to_owned());
        }
    }
    Ok(domain.to_owned())
}

/// `_cookiecloud_blacklisted`：域名是否在黑名单中。
fn blacklisted(blacklist: Option<&str>, domain: &str) -> Result<bool, String> {
    let Some(blacklist) = blacklist.filter(|b| !b.is_empty()) else {
        return Ok(false);
    };
    let key = |value: &str| site_domain(Some(value)).map_err(|e| e.to_string());
    let domain = key(domain)?;
    for item in blacklist.split(',') {
        if key(item)? == domain {
            return Ok(true);
        }
    }
    Ok(false)
}

impl CookieCloudSync {
    /// 组合。
    #[must_use]
    pub fn new(access: Arc<SiteAccess>, settings: SettingsSource) -> Self {
        Self { access, settings }
    }

    /// 同步一轮，返回是否成功与说明。
    ///
    /// # Errors
    ///
    /// 数据结构不符合预期、资源包不可用或数据库错误（Python 抛出异常，任务记为执行失败）；此前处理完的域名已保存。
    pub async fn sync(&self, manual: bool, host: &dyn SyncHost) -> Result<(bool, String), String> {
        tracing::info!("开始同步CookieCloud站点 ...");
        host.progress(0.0, "开始下载 CookieCloud 数据 ...", None);
        let settings = (self.settings)();
        let result = download(&settings, self.access.http()).await?;
        let cookies = result.cookies.unwrap_or_default();
        if cookies.is_empty() {
            let message = result.message;
            tracing::error!("CookieCloud同步失败：{message}");
            host.progress(100.0, &format!("CookieCloud同步失败：{message}"), None);
            if manual {
                host.message("CookieCloud同步失败", &message, MessageLevel::Error);
            }
            return Ok((false, message));
        }
        let total = cookies.len();
        let (mut updated, mut added, mut failed) = (0_usize, 0_usize, 0_usize);
        for (finished, (domain, cookie)) in cookies.iter().enumerate() {
            if host.stopped() {
                tracing::info!("系统正在停止，中断CookieCloud同步");
                return Ok((false, "系统正在停止，同步被中断".to_owned()));
            }
            let index = finished + 1;
            host.progress(
                percent(finished, total),
                &format!("正在同步 CookieCloud 站点（{index}/{total}）{domain} ..."),
                data(json!({"total": total, "finished": finished, "current": domain})),
            );
            let indexer = self
                .access
                .sites()?
                .indexer(domain)
                .await
                .map_err(|e| format!("站点资源不可用：{e}"))?;
            match self
                .sync_domain(domain, cookie, &indexer, &settings, host)
                .await?
            {
                Outcome::Unchanged => continue,
                Outcome::Failed => {
                    failed += 1;
                    continue;
                }
                Outcome::Unsupported => {}
                Outcome::Updated => updated += 1,
                Outcome::Added => added += 1,
            }
            if truthy(&indexer) {
                host.site_updated(domain);
            }
            host.progress(
                percent(index, total),
                &format!("CookieCloud 站点（{index}/{total}）同步完成"),
                data(json!({"total": total, "finished": index})),
            );
        }
        let mut message = format!("更新了{updated}个站点，新增了{added}个站点");
        if failed > 0 {
            let _ = write!(
                message,
                "，{failed}个站点添加失败，下次同步时将重试，也可以手动添加"
            );
        }
        if manual {
            host.message("CookieCloud同步成功", &message, MessageLevel::Success);
        }
        tracing::info!("CookieCloud同步成功：{message}");
        host.progress(100.0, &format!("CookieCloud同步成功：{message}"), None);
        Ok((true, message))
    }

    async fn site(&self, domain: &str) -> Result<Option<SiteRecord>, String> {
        let mut conn = self
            .access
            .pool()
            .acquire()
            .await
            .map_err(|e| e.to_string())?;
        repository::get_by_domain(&mut conn, domain)
            .await
            .map_err(|e| e.to_string())
    }

    async fn sync_domain(
        &self,
        domain: &str,
        cookie: &str,
        indexer: &Value,
        settings: &CookieCloudSettings,
        host: &dyn SyncHost,
    ) -> Result<Outcome, String> {
        if let Some(site) = self
            .site(domain)
            .await?
            .filter(|site| site.is_active == Some(true))
        {
            return self.refresh(domain, cookie, &site, host).await;
        }
        if !truthy(indexer) {
            return Ok(Outcome::Unsupported);
        }
        if blacklisted(settings.blacklist.as_deref(), domain)? {
            tracing::warn!("站点 {domain} 已在黑名单中，不添加站点");
            return Ok(Outcome::Unchanged);
        }
        let name = indexer.get("name").cloned().unwrap_or(Value::Null);
        let label = py_str(&name);
        let public = indexer.get("public").is_some_and(truthy);
        let address = indexer_address(indexer, domain)?;
        let login_path = indexer
            .get("login_path")
            .filter(|path| truthy(path))
            .map(py_str)
            .unwrap_or_default();
        let login_url = page::resolve_page_url(&address, &login_path).map_err(|e| e.to_string())?;
        let (proxy, response) = self.connect(login_url, cookie, indexer, &label).await;
        let Some(response) = response else {
            return Ok(Outcome::Failed);
        };
        if !matches!(response.status, 200 | 500 | 403) {
            tracing::warn!("站点 {label} 连接状态码：{}，无法添加站点", response.status);
            return Ok(Outcome::Failed);
        }
        if !public && !page::is_logged_in(&response.text) {
            tracing::warn!("站点 {label} 登录失败，无法添加站点");
            return Ok(Outcome::Failed);
        }
        let mutation = SiteMutation::new([
            ("name".to_owned(), name),
            ("url".to_owned(), address.into()),
            ("domain".to_owned(), domain.into()),
            ("cookie".to_owned(), cookie.into()),
            ("rss".to_owned(), Value::Null),
            ("proxy".to_owned(), i64::from(proxy).into()),
            ("public".to_owned(), i64::from(public).into()),
        ])
        .map_err(|e| e.to_string())?;
        if !self.add(&mutation).await? {
            tracing::warn!("站点 {domain} 添加失败：站点已存在");
            return Ok(Outcome::Failed);
        }
        host.ensure_site_rss(domain).await;
        Ok(Outcome::Added)
    }

    /// 已启用的站点：连通且 Cookie 有效则不动，否则更新 Cookie。
    async fn refresh(
        &self,
        domain: &str,
        cookie: &str,
        site: &SiteRecord,
        host: &dyn SyncHost,
    ) -> Result<Outcome, String> {
        let probe = self
            .access
            .probe_site(domain)
            .await
            .map_err(|e| e.to_string())?;
        // 只核对过 API Key 或 Token 的站点，Cookie 可能早已失效，有新的就要更新。
        let keep = probe.success
            && (site.public.unwrap_or(0) != 0
                || probe.cookie_verified
                || same_cookie(site.cookie.as_deref(), cookie));
        if keep {
            tracing::info!("站点【{}】连通性正常，不同步CookieCloud数据", site.name);
            let has_rss = site
                .rss
                .as_deref()
                .is_some_and(|rss| !mp_config::py_strip(rss).is_empty());
            if site.public.unwrap_or(0) == 0 && !has_rss {
                host.ensure_site_rss(domain).await;
            }
            return Ok(Outcome::Unchanged);
        }
        tracing::info!("更新站点 {domain} Cookie ...");
        let mut conn = self
            .access
            .pool()
            .acquire()
            .await
            .map_err(|e| e.to_string())?;
        let (success, _) = repository::update_cookie(&mut conn, domain, cookie)
            .await
            .map_err(|e| e.to_string())?;
        drop(conn);
        if success {
            host.ensure_site_rss(domain).await;
        }
        Ok(Outcome::Updated)
    }

    /// 在独立事务中新增站点；域名已存在（例如已停用的站点）时为 `false`。
    async fn add(&self, mutation: &SiteMutation) -> Result<bool, String> {
        let mut tx = self
            .access
            .pool()
            .begin()
            .await
            .map_err(|e| e.to_string())?;
        let now = jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        match repository::insert(&mut tx, mutation, &now).await {
            Ok(_) => {
                tx.commit().await.map_err(|e| e.to_string())?;
                Ok(true)
            }
            Err(SiteError::DomainConflict) => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }

    /// `_cookiecloud_connect`：直连没有响应且配置了代理时经代理重试；返回是否用了代理与响应。
    async fn connect(
        &self,
        url: String,
        cookie: &str,
        indexer: &Value,
        label: &str,
    ) -> (bool, Option<SiteResponse>) {
        let settings = self.access.settings();
        let mut request = SiteRequest {
            url,
            cookie: Some(cookie.to_owned()),
            ua: settings.site_ua(indexer.get("ua").and_then(Value::as_str)),
            timeout: Some(20),
            ..SiteRequest::default()
        };
        let http = self.access.http();
        let response = open_get(http, request.clone(), RedirectPolicy::Page).await;
        if response.is_some() || settings.proxy.is_none() {
            return (false, response);
        }
        tracing::info!("站点 {label} 初次连接失败，尝试通过代理重试...");
        request.proxy = settings.proxy;
        (true, open_get(http, request, RedirectPolicy::Page).await)
    }
}

/// 新 Cookie 为空，或与现有的只差空白与顺序。
fn same_cookie(current: Option<&str>, incoming: &str) -> bool {
    let pairs = |text: &str| {
        let mut pairs: Vec<(String, String)> = text
            .split(';')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| {
                let (name, value) = item.split_once('=').unwrap_or((item, ""));
                (name.trim().to_owned(), value.trim().to_owned())
            })
            .collect();
        pairs.sort();
        pairs
    };
    incoming.trim().is_empty() || pairs(current.unwrap_or_default()) == pairs(incoming)
}
