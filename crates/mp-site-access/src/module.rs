//! 索引器模块（Python `IndexerModule`）：单站搜索与浏览、单页容量、检查点恢复与换票响应分发。

use std::sync::Arc;
use std::time::Instant;

use jiff::tz::TimeZone;
use mp_http::DetectMode;
use mp_indexer::{DEFAULT_RESULT_NUM, SiteSpider, describe_unusable_response};
use mp_resource::service::SitesApi;
use mp_site::throttle::{self, RequestRateLimiter, SiteRateConfig};
use mp_site::{domain, repository};
use mp_torrent::helper::Sleeper;
use mp_torrent::identity::ResourceRef;
use mp_torrent::resource::resolve_site_user_agent;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::adapter::{
    AdapterRegistry, AdapterSearch, PARSER_NAMES, SearchArguments, SearchFailure, SiteAdapter,
    canonical_parser, page_spider, spider_failure,
};
use crate::connection::SiteBrowser;
use crate::http::{SiteHttp, SiteRequest};
use crate::protocol;
use crate::value::{int, py_str, site_name, text, truthy};

const UNKNOWN_SEARCH_FAILURE: &str = "站点请求或页面解析失败";
/// 换票协议没有登记解析器时的失败原因。
pub(crate) const DOWNLOAD_PARSER_UNAVAILABLE: &str = "站点换票响应解析器不可用";

/// 站点访问用到的部署配置（每次访问时读取，支持热更新）。
#[derive(Debug, Clone)]
pub struct AccessSettings {
    /// `SITE_USER_AGENT`
    pub site_user_agent: Option<String>,
    /// 系统默认 User-Agent
    pub user_agent: String,
    /// 默认浏览器 User-Agent（`NORMAL_USER_AGENT`）
    pub normal_user_agent: String,
    /// 系统代理地址
    pub proxy: Option<String>,
    /// 页面编码探测方式
    pub detect: DetectMode,
    /// 是否读取站点消息（`SITE_MESSAGE`）
    pub site_message: bool,
}

impl AccessSettings {
    /// 从部署配置读取；`app_version` 为带前缀的发布版本。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, app_version: &str) -> Self {
        Self {
            site_user_agent: settings.site_user_agent.clone(),
            user_agent: settings.user_agent(app_version),
            normal_user_agent: mp_config::NORMAL_USER_AGENT.to_owned(),
            proxy: mp_http::proxy_from_settings(settings),
            detect: DetectMode::from_performance_flag(settings.encoding_detection_performance_mode),
            site_message: settings.site_message,
        }
    }

    /// 三级优先级的站点 User-Agent；都为空时为 `None`。
    #[must_use]
    pub fn site_ua(&self, site_ua: Option<&str>) -> Option<String> {
        Some(resolve_site_user_agent(
            site_ua,
            self.site_user_agent.as_deref(),
            &self.user_agent,
            None,
        ))
        .filter(|ua| !ua.is_empty())
    }
}

/// 读取当前部署配置。
pub type SettingsSource = Arc<dyn Fn() -> AccessSettings + Send + Sync>;

/// [`SiteAccess`] 的部件。
#[derive(Clone)]
pub struct AccessDeps {
    /// 资源包的站点目录与流控检查；资源服务没有启动时为 `None`
    pub sites: Option<Arc<dyn SitesApi>>,
    /// 数据库（站点与访问统计）
    pub pool: PgPool,
    /// 站点 HTTP
    pub http: Arc<dyn SiteHttp>,
    /// 用 `FlareSolverr` 打开页面
    pub browser: Arc<dyn SiteBrowser>,
    /// 专站爬虫
    pub adapters: AdapterRegistry,
    /// 站点请求额度（全进程共用）
    pub limiter: Arc<RequestRateLimiter>,
    /// 宿主本地时区
    pub tz: TimeZone,
    /// 部署配置
    pub settings: SettingsSource,
    /// 重试退避
    pub sleeper: Arc<dyn Sleeper>,
}

/// 索引器模块与站点访问。克隆共享部件。
#[derive(Clone)]
pub struct SiteAccess {
    pub(crate) deps: AccessDeps,
    reject_error_status: bool,
}

impl std::fmt::Debug for SiteAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteAccess")
            .field("adapters", &self.deps.adapters)
            .finish_non_exhaustive()
    }
}

/// 一次搜索的结论（Python 站点观察的 `outcome`，供站点预算冷却）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchOutcome {
    /// 成功（包括没有匹配结果）
    Success,
    /// 未分类的失败
    Error,
    /// 站点限流
    RateLimited,
    /// 站点拒绝访问
    Forbidden,
    /// 登录失效
    LoginInvalid,
    /// 超时
    Timeout,
    /// 额度未到或处于冷却，没有发出请求
    Deferred,
    /// 不满足搜索条件，没有发出请求
    Skipped,
}

impl SearchOutcome {
    /// Python 取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
            Self::RateLimited => "rate_limited",
            Self::Forbidden => "forbidden",
            Self::LoginInvalid => "login_invalid",
            Self::Timeout => "timeout",
            Self::Deferred => "deferred",
            Self::Skipped => "skipped",
        }
    }
}

/// 一次搜索的结果与站点观察。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchReport {
    /// 种子（`TorrentInfo` 字段，已补站点凭据、优先级与媒体身份）
    pub torrents: Vec<Map<String, Value>>,
    /// 是否实际请求了站点
    pub attempted: bool,
    /// 结论
    pub outcome: SearchOutcome,
    /// 失败或推迟的原因
    pub error: Option<String>,
    /// 过滤前的种子数量；没有请求时为 `None`
    pub raw_count: Option<usize>,
    /// 站点是否明确报告仍有下一页；`None` 表示未知
    pub has_more: Option<bool>,
}

impl SearchReport {
    fn idle(outcome: SearchOutcome, error: Option<String>) -> Self {
        Self {
            torrents: Vec::new(),
            attempted: false,
            outcome,
            error,
            raw_count: None,
            has_more: None,
        }
    }
}

/// 通用爬虫的请求上下文。
#[derive(Debug, Clone)]
pub struct SpiderContext {
    /// 站点根地址，以 `/` 结尾
    pub domain: String,
    /// User-Agent
    pub ua: Option<String>,
    /// Cookie
    pub cookie: Option<String>,
    /// 代理（站点启用代理时）
    pub proxy: Option<String>,
    /// 超时秒数
    pub timeout: Option<u64>,
    /// 页面编码探测方式
    pub detect: DetectMode,
}

impl SpiderContext {
    /// 带凭据、代理与超时的请求模板。
    #[must_use]
    pub fn request(&self) -> SiteRequest {
        SiteRequest {
            cookie: self.cookie.clone(),
            ua: self.ua.clone(),
            proxy: self.proxy.clone(),
            timeout: self.timeout,
            ..SiteRequest::default()
        }
    }
}

/// 站点配置中的流控字段。
#[must_use]
pub fn rate_config(site: &Value) -> SiteRateConfig {
    SiteRateConfig {
        id: int(site.get("id")),
        domain: text(site, "domain"),
        limit_seconds: int(site.get("limit_seconds")),
        limit_interval: int(site.get("limit_interval")),
        limit_count: int(site.get("limit_count")),
    }
}

/// `remove_punctuation(text, replacement=" ", allow_space=True)`：标点换成空格，再合并空白。
#[must_use]
pub fn clear_search_text(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}'))
        .map(|c| {
            // 单个标点清洗后为空，空白也归一成空格。
            if mp_media::text::remove_punctuation(c.encode_utf8(&mut [0; 4])).is_empty() {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split(' ')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `_classify_search_failure`。
#[must_use]
pub fn classify_failure(error: Option<&SearchFailure>) -> SearchOutcome {
    let Some(error) = error else {
        return SearchOutcome::Error;
    };
    let text = format!("{}: {}", error.kind, error.message).to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if error.rate_limited || error.status == Some(429) || has(&["429", "rate limit"]) {
        SearchOutcome::RateLimited
    } else if error.status == Some(403) || has(&["403", "forbidden"]) {
        SearchOutcome::Forbidden
    } else if has(&["未登录", "登录失效", "login", "cookie"]) {
        SearchOutcome::LoginInvalid
    } else if error.timeout || has(&["timeout", "timed out", "超时"]) {
        SearchOutcome::Timeout
    } else {
        SearchOutcome::Error
    }
}

/// 一次搜索请求得到的页面。
#[derive(Debug)]
pub struct SearchPage {
    /// 页面正文，没有可解析页面时为空。
    pub html: String,
    /// 没有拿到页面时的说明。
    pub detail: Option<String>,
    /// 响应状态码，没有响应时为空。
    pub status: Option<u16>,
}

/// 429 没有给出或给出过短、过长的等待时间时的取值（秒）。
const RETRY_AFTER: (i64, i64, i64) = (60, 300, 3600);

/// `Retry-After`（秒数或 HTTP 日期），限制在一分钟到一小时，缺失或无效时为五分钟。
fn retry_after(header: Option<&str>) -> i64 {
    let (least, default, most) = RETRY_AFTER;
    let Some(value) = header.map(str::trim) else {
        return default;
    };
    let seconds = value.parse::<i64>().ok().or_else(|| {
        let until = jiff::fmt::rfc2822::parse(value).ok()?.timestamp();
        Some(until.as_second() - jiff::Timestamp::now().as_second())
    });
    seconds.map_or(default, |seconds| seconds.clamp(least, most))
}

/// 没有解析出种子的页面是否为错误页或人机验证页。
fn unusable_page(status: Option<u16>, html: &str) -> Option<SearchFailure> {
    let failure = |status, message: String| {
        Some(SearchFailure {
            kind: "SiteResponseError".into(),
            message,
            status: Some(status),
            ..SearchFailure::default()
        })
    };
    if crate::page::under_challenge(html) {
        return failure(403, "站点要求人机验证，没有返回搜索结果".into());
    }
    // 404 之类可能只是翻过了最后一页。
    let status = status.filter(|status| matches!(status, 401 | 403) || *status >= 500)?;
    failure(status, format!("站点返回错误页面（HTTP {status}）"))
}

/// 种子记录中参与身份判定的字段。
#[must_use]
pub fn resource_ref(torrent: &Map<String, Value>) -> ResourceRef {
    let field = |name: &str| {
        torrent
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let label = |name: &str| match torrent.get(name) {
        Some(value @ (Value::String(_) | Value::Number(_))) if truthy(Some(value)) => {
            Some(py_str(value))
        }
        _ => None,
    };
    ResourceRef {
        site: torrent.get("site").and_then(Value::as_i64),
        site_name: field("site_name"),
        torrent_id: label("torrent_id"),
        info_hash: label("info_hash"),
        page_url: field("page_url"),
        enclosure: field("enclosure"),
    }
}

impl SiteAccess {
    /// 以部件创建。
    #[must_use]
    pub const fn new(deps: AccessDeps) -> Self {
        Self {
            deps,
            reject_error_status: false,
        }
    }

    /// 取回部件，用于替换其中一部分后重新组合。
    #[must_use]
    pub fn into_deps(self) -> AccessDeps {
        self.deps
    }

    /// 换成另一组专站爬虫。
    #[must_use]
    pub fn with_adapters(mut self, adapters: AdapterRegistry) -> Self {
        self.deps.adapters = adapters;
        self
    }

    /// 换成另一个打开页面的实现。
    #[must_use]
    pub fn with_browser(mut self, browser: Arc<dyn SiteBrowser>) -> Self {
        self.deps.browser = browser;
        self
    }

    /// 状态码不小于 400 的页面按请求失败处理。
    ///
    /// Python 的同步抓取路径（种子缓存刷新）因 `requests` 响应的真值规则丢弃这类页面，搜索所走的异步路径照常解析正文。
    #[must_use]
    pub const fn rejecting_error_status(mut self) -> Self {
        self.reject_error_status = true;
        self
    }

    /// 不使用资源包（资源服务没有启动）。
    #[must_use]
    pub fn without_sites(mut self) -> Self {
        self.deps.sites = None;
        self
    }

    /// 站点 HTTP。
    #[must_use]
    pub fn http(&self) -> &dyn SiteHttp {
        &*self.deps.http
    }

    /// 用 `FlareSolverr` 打开页面，站点开着 `render` 时用。
    #[must_use]
    pub fn browser(&self) -> &dyn SiteBrowser {
        &*self.deps.browser
    }

    /// 重试前休眠。
    pub async fn sleep(&self, seconds: u64) {
        self.deps.sleeper.sleep(seconds).await;
    }

    /// 宿主本地时区。
    #[must_use]
    pub const fn tz(&self) -> &TimeZone {
        &self.deps.tz
    }

    /// 当前部署配置。
    #[must_use]
    pub fn settings(&self) -> AccessSettings {
        (self.deps.settings)()
    }

    /// 数据库连接池。
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.deps.pool
    }

    /// 站点目录；资源服务没有启动时为说明文本。
    ///
    /// # Errors
    ///
    /// 站点资源服务没有启动。
    pub fn sites(&self) -> Result<&Arc<dyn SitesApi>, String> {
        self.deps
            .sites
            .as_ref()
            .ok_or_else(|| "站点资源不可用：资源服务未启动".to_owned())
    }

    /// 等待站点额度；处于冷却或等待过长时返回限流说明。
    ///
    /// # Errors
    ///
    /// 限流说明（Python `RateLimitExceededException`）。
    pub async fn wait_for_site(&self, site: &SiteRateConfig) -> Result<(), String> {
        throttle::wait_for_site_request(&self.deps.limiter, site, &self.deps.tz).await
    }

    /// 按站点额度放慢访问，只在站点要求暂停时返回原因（见 [`throttle::pace_site_request`]）。
    ///
    /// # Errors
    ///
    /// 站点仍在冷却时的说明。
    pub async fn pace(&self, site: &SiteRateConfig) -> Result<(), String> {
        throttle::pace_site_request(&self.deps.limiter, site).await
    }

    /// 站点返回 429 时按它要求的时长暂停后续访问，并返回说明；其他响应为 `None`。
    #[must_use]
    pub fn throttled(
        &self,
        site: &SiteRateConfig,
        response: &crate::SiteResponse,
    ) -> Option<String> {
        if response.status != 429 {
            return None;
        }
        let seconds = retry_after(response.header("retry-after"));
        let message = format!("站点要求放慢访问（HTTP 429），暂停访问 {seconds} 秒");
        #[allow(clippy::cast_precision_loss)]
        let duration = seconds as f64;
        self.deps.limiter.defer(&site.key(), duration, &message);
        Some(message)
    }

    /// 记录站点返回的明确限流，后续请求共用冷却。
    pub fn defer_site(&self, site: &SiteRateConfig, reason: &str) {
        throttle::defer_site_request(&self.deps.limiter, site, reason);
    }

    /// 站点远端冷却的剩余秒数；没有冷却时为 0。
    #[must_use]
    pub fn site_cooldown(&self, site: &Value) -> f64 {
        throttle::site_request_cooldown(&self.deps.limiter, &rate_config(site))
    }

    fn adapter(&self, site: &Value) -> Option<&Arc<dyn SiteAdapter>> {
        self.deps
            .adapters
            .get(&site.get("parser").map(py_str).unwrap_or_default())
    }

    /// 通用爬虫的请求上下文。
    #[must_use]
    pub fn spider_context(&self, site: &Value, spider: &SiteSpider) -> SpiderContext {
        let settings = self.settings();
        let mut domain = site.get("domain").map(py_str).unwrap_or_default();
        if !domain.ends_with('/') {
            domain.push('/');
        }
        SpiderContext {
            domain,
            ua: settings.site_ua(text(site, "ua").as_deref()),
            cookie: text(site, "cookie"),
            proxy: settings.proxy.filter(|_| truthy(site.get("proxy"))),
            timeout: u64::try_from(spider.timeout()).ok().filter(|t| *t > 0),
            detect: settings.detect,
        }
    }

    /// 请求搜索页并解码；没有可解析页面时正文为空并给出说明。站点返回 429 时全站共用冷却并报告限流。
    ///
    /// # Errors
    ///
    /// 站点配置的搜索路径或参数模板无效。
    pub async fn fetch_page(
        &self,
        spider: &mut SiteSpider,
        context: &SpiderContext,
        rate: &SiteRateConfig,
    ) -> Result<SearchPage, SearchFailure> {
        let url = spider.search_url().map_err(spider_failure)?;
        tracing::debug!(
            "开始请求：{}",
            mp_resource::fetch::mask_url_credentials(&url)
        );
        let response = self
            .http()
            .send(SiteRequest {
                url,
                follow_redirects: true,
                ..context.request()
            })
            .await
            .ok();
        let status = response.as_ref().map(|r| r.status);
        let throttled = response.as_ref().and_then(|r| self.throttled(rate, r));
        if let Some(message) = throttled {
            return Err(SearchFailure {
                status,
                ..SearchFailure::rate_limited(message)
            });
        }
        let usable = response
            .as_ref()
            .filter(|r| !self.reject_error_status || r.status < 400);
        let html = usable.map_or_else(String::new, |r| {
            mp_http::decode::decode_html(&r.content, r.header("content-type"), context.detect)
        });
        let detail = html.is_empty().then(|| {
            describe_unusable_response(
                response.as_ref().map(|r| r.status),
                response.as_ref().map_or("", |r| r.text.as_str()),
            )
        });
        Ok(SearchPage {
            html,
            detail,
            status,
        })
    }

    /// 在阻塞线程上解析页面。
    ///
    /// 有意差异：Python 把错误页、人机验证页解析出的空列表当成“搜索成功、没有结果”；这里报告失败，由调用方稍后再搜。
    /// 有的站点用错误状态码返回正常列表，所以解析出种子时不看状态码。
    ///
    /// # Errors
    ///
    /// 解析线程异常退出，或站点返回的是错误页、人机验证页。
    pub async fn parse_page(
        spider: SiteSpider,
        page: SearchPage,
    ) -> Result<AdapterSearch, SearchFailure> {
        let SearchPage {
            html,
            detail,
            status,
        } = page;
        let outcome = tokio::task::spawn_blocking(move || {
            let outcome = spider.parse(&html);
            if !outcome.torrents.is_empty() {
                return Ok(outcome);
            }
            unusable_page(status, &html).map_or(Ok(outcome), Err)
        })
        .await
        .map_err(|error| SearchFailure {
            kind: "RuntimeError".into(),
            message: format!("页面解析异常退出：{error}"),
            ..SearchFailure::default()
        })??;
        Ok(AdapterSearch {
            is_error: outcome.is_error,
            torrents: outcome.torrents,
            error_detail: outcome.error_detail.or(detail),
            ..AdapterSearch::default()
        })
    }

    async fn spider_search(
        &self,
        site: &Value,
        arguments: &SearchArguments,
    ) -> Result<AdapterSearch, SearchFailure> {
        let mut spider = page_spider(site, arguments)?;
        if !spider.can_search() {
            return Ok(AdapterSearch::default());
        }
        let context = self.spider_context(site, &spider);
        let page = self
            .fetch_page(&mut spider, &context, &rate_config(site))
            .await?;
        Self::parse_page(spider, page).await
    }

    /// `__search_check`：语言与资源包流控；不满足时返回没有请求的结论。
    async fn search_check(&self, site: &Value, keyword: &str) -> Result<(), SearchReport> {
        let name = site_name(site);
        if site.get("language").and_then(Value::as_str) == Some("en")
            && mp_media::text::contains_chinese(keyword)
        {
            tracing::warn!("{name} 不支持中文搜索");
            return Err(SearchReport::idle(SearchOutcome::Skipped, None));
        }
        let deferred = |message: String| {
            tracing::warn!("{message}");
            SearchReport::idle(SearchOutcome::Deferred, Some(message))
        };
        let key = domain::site_domain(site.get("domain").and_then(Value::as_str))
            .map_err(|e| deferred(e.to_string()))?;
        // 资源包不可用时不能确认站点额度，按推迟处理，不绕过流控。
        let checked = match self.sites() {
            Ok(sites) => sites
                .check(&key)
                .await
                .map_err(|e| format!("站点资源不可用：{e}")),
            Err(error) => Err(error),
        };
        match checked {
            Ok((false, _)) => Ok(()),
            Ok((true, message)) | Err(message) => Err(deferred(message)),
        }
    }

    /// 站点访问统计；写入失败只记日志，不影响搜索结果。
    pub async fn record_statistic(&self, domain: &str, success: bool, seconds: i64) {
        let now = jiff::Timestamp::now()
            .to_zoned_datetime(self.deps.tz.clone())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let result = async {
            let mut conn = self.deps.pool.acquire().await?;
            if success {
                repository::record_success(&mut conn, domain, Some(seconds), &now).await
            } else {
                repository::record_fail(&mut conn, domain, &now).await
            }
        }
        .await;
        if let Err(error) = result {
            tracing::warn!("记录站点 {domain} 的访问统计失败：{error}");
        }
    }

    /// 搜索一个站点（`search_torrents`；关键词为空时浏览最新种子，即 `refresh_torrents`）。
    pub async fn search_torrents(
        &self,
        site: &Value,
        keyword: Option<&str>,
        mtype: Option<mp_meta::identity::MediaType>,
        cat: Option<&str>,
        page: i64,
    ) -> SearchReport {
        let name = site_name(site);
        if let Err(report) = self.search_check(site, keyword.unwrap_or("")).await {
            return report;
        }
        let parser = site.get("parser").map(py_str).unwrap_or_default();
        let adapter = self.adapter(site);
        if adapter.is_none() && PARSER_NAMES.contains(&parser.as_str()) {
            let message = format!("{name} 的专用解析器 {parser} 尚不可用");
            tracing::warn!("{message}");
            return SearchReport::idle(SearchOutcome::Skipped, Some(message));
        }
        let arguments = SearchArguments {
            keyword: keyword.map(|k| {
                if adapter.is_some_and(|a| a.keeps_keyword(k)) {
                    k.to_owned()
                } else {
                    clear_search_text(k)
                }
            }),
            mtype,
            cat: cat.map(str::to_owned),
            page,
        };
        if !adapter.is_some_and(|a| a.manages_request_throttle())
            && let Err(message) = self.wait_for_site(&rate_config(site)).await
        {
            return SearchReport::idle(SearchOutcome::Deferred, Some(message));
        }
        let started = Instant::now();
        let result = match adapter {
            Some(adapter) => adapter.search(self, site, &arguments).await,
            None => self.spider_search(site, &arguments).await,
        };
        let seconds = i64::try_from(started.elapsed().as_secs()).unwrap_or(i64::MAX);
        let (search, error) = match result {
            Ok(search) => (search, None),
            Err(error) => {
                tracing::error!("{name} 搜索出错：{error}");
                let reported = AdapterSearch {
                    raw_count: error.raw_count,
                    has_more: error.has_more,
                    ..AdapterSearch::default()
                };
                (reported, Some(error))
            }
        };
        let failed = search.is_error || error.is_some();
        if let Ok(key) = domain::site_domain(site.get("domain").and_then(Value::as_str)) {
            self.record_statistic(&key, !failed, seconds).await;
        }
        let message = match (&error, &search.error_detail) {
            (Some(error), _) => Some(error.message.clone()),
            (None, Some(detail)) if failed && !detail.is_empty() => {
                Some(format!("{UNKNOWN_SEARCH_FAILURE}（{detail}）"))
            }
            (None, _) => failed.then(|| UNKNOWN_SEARCH_FAILURE.to_owned()),
        };
        let raw_count = search.torrents.len();
        if raw_count == 0 {
            tracing::warn!("{name} 未搜索到数据，耗时 {seconds} 秒");
        } else {
            tracing::info!("{name} 搜索完成，耗时 {seconds} 秒，返回数据：{raw_count}");
        }
        SearchReport {
            torrents: self.complete(site, search.torrents),
            attempted: true,
            outcome: if failed {
                classify_failure(error.as_ref())
            } else {
                SearchOutcome::Success
            },
            error: message,
            raw_count: Some(search.raw_count.unwrap_or(0).max(raw_count)),
            has_more: search.has_more,
        }
    }

    /// 站点下载上下文的 User-Agent（`__site_user_agent`）。
    fn download_ua(&self, site: &Value) -> Option<String> {
        let ua = text(site, "ua");
        let ua = ua.as_deref().map(mp_config::py_strip);
        self.adapter(site)
            .and_then(|adapter| adapter.user_agent(&self.settings(), ua))
            .or_else(|| self.settings().site_ua(ua))
    }

    /// `__parse_result`：补站点凭据、优先级与媒体身份。
    fn complete(&self, site: &Value, results: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
        let field = |name: &str| site.get(name).cloned().unwrap_or(Value::Null);
        let ua = self.download_ua(site).map_or(Value::Null, Value::from);
        results
            .into_iter()
            .map(|mut result| {
                let imdb = result.shift_remove("imdbid").filter(|v| truthy(Some(v)));
                let identity = mp_recognize::identity::resolve_values(
                    result.get("media_source"),
                    result.get("media_id"),
                )
                .or_else(|| imdb.map(|id| ("imdb".to_owned(), py_str(&id))));
                let (source, id) = identity.map_or((Value::Null, Value::Null), |(source, id)| {
                    (Value::from(source), Value::from(id))
                });
                let mut torrent = Map::new();
                torrent.insert("site".into(), field("id"));
                torrent.insert("site_name".into(), field("name"));
                torrent.insert("site_cookie".into(), field("cookie"));
                torrent.insert("site_ua".into(), ua.clone());
                torrent.insert("site_proxy".into(), truthy(site.get("proxy")).into());
                torrent.insert(
                    "site_order".into(),
                    int(site.get("pri")).unwrap_or(0).into(),
                );
                torrent.insert("site_downloader".into(), field("downloader"));
                torrent.extend(result);
                torrent.insert("media_source".into(), source);
                torrent.insert("media_id".into(), id);
                torrent
            })
            .collect()
    }

    /// `get_search_page_size`：单页容量；专站没有可靠分页能力（或尚未登记）时为 `None`。
    #[must_use]
    pub fn search_page_size(&self, site: &Value, keyword: Option<&str>) -> Option<i64> {
        if let Some(adapter) = self.adapter(site) {
            return adapter.search_page_size(keyword);
        }
        if PARSER_NAMES.contains(&site.get("parser").map(py_str).unwrap_or_default().as_str()) {
            return None;
        }
        let default = i64::try_from(DEFAULT_RESULT_NUM).unwrap_or(100);
        Some(
            int(site.get("result_num"))
                .filter(|n| *n > 0)
                .unwrap_or(default),
        )
    }

    /// `restore_search_torrent`：用当前站点凭据恢复检查点保存的候选；缺少下载地址且不允许缺失时为 `None`。
    #[must_use]
    pub fn restore_search_torrent(
        &self,
        site: &Value,
        record: &Map<String, Value>,
        allow_missing: bool,
    ) -> Option<Map<String, Value>> {
        let mut torrent = record.clone();
        if let Some(adapter) = self.adapter(site)
            && let Some((_, identity)) =
                protocol::torrent_resource_identity(&resource_ref(&torrent))
            && let Some(id) = identity.strip_prefix("id=")
            && let Some(url) = adapter.download_url(self, site, id)
        {
            torrent.insert("enclosure".into(), url.into());
        }
        if !truthy(torrent.get("enclosure")) && !allow_missing {
            return None;
        }
        let or_empty = |name: &str| text(site, name).unwrap_or_default();
        torrent.insert("site_cookie".into(), or_empty("cookie").into());
        torrent.insert(
            "site_ua".into(),
            self.download_ua(site).unwrap_or_default().into(),
        );
        torrent.insert("site_proxy".into(), truthy(site.get("proxy")).into());
        torrent.insert("site_downloader".into(), or_empty("downloader").into());
        Some(torrent)
    }

    /// `parse_torrent_download_response`：标注协议的响应交给专站解析，其余按旧配方提取。
    ///
    /// # Errors
    ///
    /// 解析器不可用，或专站拒绝该响应。
    pub fn parse_torrent_download_response(
        &self,
        params: &Map<String, Value>,
        status: Option<u16>,
        payload: &Value,
        response_text: Option<&str>,
    ) -> Result<Option<String>, String> {
        let protocol = crate::value::text_or_empty(params.get("protocol"));
        if protocol.is_empty() {
            return protocol::parse_download_response(params, status, payload, response_text)
                .map_err(|e| e.to_string());
        }
        self.deps
            .adapters
            .get(canonical_parser(&protocol))
            .and_then(|adapter| adapter.parse_download_response(status, payload, params))
            .unwrap_or_else(|| Err(DOWNLOAD_PARSER_UNAVAILABLE.to_owned()))
            .and_then(|url| {
                if url.is_empty() {
                    Err(DOWNLOAD_PARSER_UNAVAILABLE.to_owned())
                } else {
                    Ok(Some(url))
                }
            })
    }
}
