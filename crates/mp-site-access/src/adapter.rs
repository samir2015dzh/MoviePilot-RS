//! 专站爬虫注册表（Python `SPIDER_PARSER_CLASSES` 与各域名、协议绑定表）。
//!
//! 每个专站爬虫实现 [`SiteAdapter`]，用资源包声明的解析器名称登记到 [`AdapterRegistry`]。默认登记 `HDWing`
//! 与 [`spider`] 中的 API 型爬虫，覆盖 [`PARSER_NAMES`] 的全部名称。未登记时：搜索明确失败，连接测试返回“站点适配器未提供连接
//! 检测能力”，换票返回“站点换票响应解析器不可用”。

use std::collections::HashMap;
use std::sync::Arc;

use mp_indexer::hdwing::{self, PromotionPlan};
use mp_indexer::pyurl::urljoin;
use mp_indexer::{Keyword, SiteSpider, SpiderRequest};
use mp_meta::identity::MediaType;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value};

use crate::http::{SiteBody, SiteRequest};
use crate::module::{AccessSettings, SiteAccess, SpiderContext, rate_config};
use crate::spider;
use crate::value::site_name;

/// 资源包声明的专站解析器名称。
pub const PARSER_NAMES: [&str; 14] = [
    "TNodeSpider",
    "TorrentLeech",
    "mTorrent",
    "Yema",
    "Haidan",
    "HDDolby",
    "HDArea",
    "ColaPT",
    "HDWing",
    "RousiPro",
    "SunnyPT",
    "Piggo",
    "Milkie",
    "FluxTorrent",
];

/// 域名绑定的连接检测解析器。
const DOMAIN_CONNECTION_PARSERS: [(&str, &str); 10] = [
    ("zhuque.in", "TNodeSpider"),
    ("m-team.io", "mTorrent"),
    ("m-team.cc", "mTorrent"),
    ("yemapt.org", "Yema"),
    ("hddolby.com", "HDDolby"),
    ("hdarea.club", "HDArea"),
    ("rousi.pro", "RousiPro"),
    ("sunnypt.top", "SunnyPT"),
    ("piggo.me", "Piggo"),
    ("milkie.cc", "Milkie"),
];

/// 旧资源的资料协议名到解析器名。
pub(crate) fn canonical_parser(name: &str) -> &str {
    match name {
        "MTorrent" => "mTorrent",
        "TNode" => "TNodeSpider",
        other => other,
    }
}

/// 域名绑定的连接检测解析器名。
pub(crate) fn domain_parser(domain: &str) -> Option<&'static str> {
    DOMAIN_CONNECTION_PARSERS
        .iter()
        .find(|(d, _)| *d == domain)
        .map(|(_, parser)| *parser)
}

/// 是否为必须由专站适配器检测连接的协议。
pub(crate) fn is_connection_protocol(name: &str) -> bool {
    DOMAIN_CONNECTION_PARSERS.iter().any(|(_, p)| *p == name)
}

/// 连接检测时按域名附加的站点设置（`_DOMAIN_CONNECTION_SETTINGS`）。
pub(crate) fn connection_settings(domain: &str) -> Option<(&'static str, Value)> {
    (domain == "yemapt.org").then_some(("legacy_cookie_test", Value::Bool(true)))
}

/// 一次搜索的参数（关键词已按站点规则清洗）。适配器只取自己支持的项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchArguments {
    /// 关键词；为空时浏览最新种子
    pub keyword: Option<String>,
    /// 媒体类型
    pub mtype: Option<MediaType>,
    /// 逗号分隔的站点分类 ID
    pub cat: Option<String>,
    /// 从 0 开始的页码
    pub page: i64,
}

/// 爬虫返回的原始结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdapterSearch {
    /// 请求或页面解析失败
    pub is_error: bool,
    /// 种子记录
    pub torrents: Vec<Map<String, Value>>,
    /// 失败原因（状态码、页面摘要）
    pub error_detail: Option<String>,
    /// 站点报告的过滤前条数；`None` 表示以种子数量为准
    pub raw_count: Option<usize>,
    /// 站点是否明确报告仍有下一页；`None` 表示未知
    pub has_more: Option<bool>,
}

/// 搜索执行时的异常（Python 抛出的异常：类型、文本与状态码参与失败分类）。
#[derive(Debug, Clone, Default, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SearchFailure {
    /// 异常类型名
    pub kind: String,
    /// 异常文本
    pub message: String,
    /// HTTP 状态码
    pub status: Option<u16>,
    /// 限流异常
    pub rate_limited: bool,
    /// 超时异常
    pub timeout: bool,
    /// 出错前站点已报告的过滤前条数
    pub raw_count: Option<usize>,
    /// 出错前站点已报告的是否仍有下一页
    pub has_more: Option<bool>,
}

impl SearchFailure {
    /// `ValueError`。
    #[must_use]
    pub fn value_error(message: impl Into<String>) -> Self {
        Self {
            kind: "ValueError".into(),
            message: message.into(),
            ..Self::default()
        }
    }

    /// `RateLimitExceededException`。
    #[must_use]
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self {
            kind: "RateLimitExceededException".into(),
            message: message.into(),
            rate_limited: true,
            ..Self::default()
        }
    }
}

/// 专站爬虫。
pub trait SiteAdapter: Send + Sync {
    /// 是否自行在每次实际请求前申请站点额度（`manages_request_throttle`）。
    fn manages_request_throttle(&self) -> bool {
        false
    }

    /// 是否保留关键词原文，不做标点清洗（猪猪的作品链接）。
    fn keeps_keyword(&self, _keyword: &str) -> bool {
        false
    }

    /// 当前关键词下的单页容量；不支持可靠分页时为 `None`。
    fn search_page_size(&self, keyword: Option<&str>) -> Option<i64>;

    /// 专站 User-Agent 规则；`None` 表示沿用通用规则。
    fn user_agent(&self, _settings: &AccessSettings, _site_ua: Option<&str>) -> Option<String> {
        None
    }

    /// 搜索。
    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>>;

    /// 连接检测；`None` 表示没有该能力。`Err` 为检测过程的异常文本。
    fn test_connection<'a>(
        &'a self,
        _access: &'a SiteAccess,
        _site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        None
    }

    /// 连接检测是否真的核对了 Cookie 登录态；只核对 API Key 或 Token 时为 `false`。
    fn verifies_cookie(&self, _access: &SiteAccess, _site: &Value) -> bool {
        false
    }

    /// 按稳定种子 ID 重建下载地址；`None` 表示没有该能力。
    fn download_url(
        &self,
        _access: &SiteAccess,
        _site: &Value,
        _torrent_id: &str,
    ) -> Option<String> {
        None
    }

    /// 解释换票响应；`None` 表示没有该能力，`Err` 为拒绝原因。
    fn parse_download_response(
        &self,
        _status: Option<u16>,
        _payload: &Value,
        _params: &Map<String, Value>,
    ) -> Option<Result<String, String>> {
        None
    }
}

/// 专站爬虫注册表。
#[derive(Clone)]
pub struct AdapterRegistry {
    adapters: HashMap<&'static str, Arc<dyn SiteAdapter>>,
}

impl std::fmt::Debug for AdapterRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<_> = self.adapters.keys().collect();
        names.sort_unstable();
        f.debug_tuple("AdapterRegistry").field(&names).finish()
    }
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self::empty()
            .with("HDWing", Arc::new(HdWingAdapter))
            .with("ColaPT", Arc::new(spider::colapt::ColaPt))
            .with("FluxTorrent", Arc::new(spider::fluxtorrent::FluxTorrent))
            .with("Haidan", Arc::new(spider::haidan::Haidan))
            .with("HDArea", Arc::new(spider::hdarea::HdArea))
            .with("HDDolby", Arc::new(spider::hddolby::HdDolby))
            .with("Milkie", Arc::new(spider::milkie::Milkie))
            .with("mTorrent", Arc::new(spider::mtorrent::MTorrent))
            .with("TNodeSpider", Arc::new(spider::tnode::TNode::default()))
            .with("TorrentLeech", Arc::new(spider::torrentleech::TorrentLeech))
            .with("RousiPro", Arc::new(spider::rousi::Rousi))
            .with("SunnyPT", Arc::new(spider::sunnypt::SunnyPt::default()))
            .with("Yema", Arc::new(spider::yema::Yema))
            .with("Piggo", Arc::new(spider::piggo::Piggo::default()))
    }
}

impl AdapterRegistry {
    /// 空注册表。
    #[must_use]
    pub fn empty() -> Self {
        Self {
            adapters: HashMap::new(),
        }
    }

    /// 登记一个专站爬虫（同名替换）。
    #[must_use]
    pub fn with(mut self, name: &'static str, adapter: Arc<dyn SiteAdapter>) -> Self {
        self.adapters.insert(name, adapter);
        self
    }

    /// 按解析器名称取爬虫。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Arc<dyn SiteAdapter>> {
        self.adapters.get(name)
    }
}

/// `HDWinG`：列表页不渲染促销标识，解析前按页面脚本的方式请求 `ajax_promotion.php` 补全。
#[derive(Debug, Clone, Copy, Default)]
pub struct HdWingAdapter;

impl HdWingAdapter {
    /// 补全促销标识；跳过或失败时返回原页面，不影响种子列表。
    async fn inject(
        access: &SiteAccess,
        site: &Value,
        context: &SpiderContext,
        html: String,
    ) -> String {
        let name = site_name(site);
        let (torrent_ids, csrf) = match hdwing::promotion_plan(&html) {
            PromotionPlan::NoPlaceholder => return html,
            PromotionPlan::TurnstileGated => {
                tracing::warn!("{name} 促销状态接口受 Turnstile 验证保护，跳过促销状态补全");
                return html;
            }
            PromotionPlan::MissingToken => {
                tracing::warn!("{name} 页面缺少促销占位符或 CSRF 令牌，跳过促销状态补全");
                return html;
            }
            PromotionPlan::Request { torrent_ids, csrf } => (torrent_ids, csrf),
        };
        let limit = rate_config(site);
        // 列表页和促销接口是两次实际请求，要申请同一站点的共享额度。
        if let Err(error) = access.wait_for_site(&limit).await {
            tracing::warn!("{name} 促销状态补全失败，按无促销页面解析：{error}");
            return html;
        }
        let mut form: Vec<(String, String)> = torrent_ids
            .into_iter()
            .map(|id| ("ids[]".to_owned(), id))
            .collect();
        form.push(("csrf".to_owned(), csrf));
        let response = access
            .http()
            .send(SiteRequest {
                post: true,
                url: urljoin(&context.domain, hdwing::PROMOTION_PAGE),
                extra_headers: vec![("X-Requested-With".into(), "XMLHttpRequest".into())],
                referer: Some(urljoin(&context.domain, hdwing::TORRENTS_PAGE)),
                body: SiteBody::Form(form),
                follow_redirects: true,
                ..context.request()
            })
            .await
            .ok();
        let Some(response) = response else {
            tracing::warn!("{name} 促销状态请求失败，HTTP 无响应");
            return html;
        };
        if response.status != 200 {
            if response.status == 429 {
                access.defer_site(&limit, "触发站点流控，请稍后重试");
            }
            tracing::warn!("{name} 促销状态请求失败，HTTP {}", response.status);
            return html;
        }
        let Ok(payload) = serde_json::from_slice::<Value>(&response.content) else {
            tracing::warn!("{name} 促销状态响应不是有效 JSON，跳过促销状态补全");
            return html;
        };
        let promotions = hdwing::parse_promotion_response(&payload);
        if promotions.is_empty() {
            tracing::warn!("{name} 促销状态响应没有可见的促销标识");
            return html;
        }
        hdwing::inject_promotions(&html, &promotions)
    }
}

impl SiteAdapter for HdWingAdapter {
    fn search_page_size(&self, _keyword: Option<&str>) -> Option<i64> {
        Some(100)
    }

    fn search<'a>(
        &'a self,
        access: &'a SiteAccess,
        site: &'a Value,
        arguments: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        Box::pin(async move {
            let mut spider = page_spider(site, arguments)?;
            if !spider.can_search() {
                return Ok(AdapterSearch::default());
            }
            let context = access.spider_context(site, &spider);
            let mut page = access
                .fetch_page(&mut spider, &context, &rate_config(site))
                .await?;
            if !page.html.is_empty() {
                page.html = Self::inject(access, site, &context, page.html).await;
            }
            SiteAccess::parse_page(spider, page).await
        })
    }
}

/// 以搜索参数构造通用爬虫。
pub(crate) fn page_spider(
    site: &Value,
    arguments: &SearchArguments,
) -> Result<SiteSpider, SearchFailure> {
    SiteSpider::new(
        site,
        SpiderRequest {
            keyword: arguments
                .keyword
                .clone()
                .filter(|k| !k.is_empty())
                .map(Keyword::Single),
            mtype: arguments.mtype,
            cat: arguments.cat.clone(),
            page: arguments.page,
        },
    )
    .map_err(spider_failure)
}

/// 爬虫配置错误转为搜索异常。
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn spider_failure(error: mp_indexer::SpiderError) -> SearchFailure {
    SearchFailure {
        kind: "ValueError".into(),
        message: error.to_string(),
        ..SearchFailure::default()
    }
}
