//! 订阅抓取与站点 RSS 链接生成（Python `RssHelper`）。

use mp_http::decode::{decode_xml, requests_encoding};
use mp_resource::fetch::mask_url_credentials;
use mp_site::throttle::SiteRateConfig;
use mp_site_access::connection::RenderRequest;
use mp_site_access::{HttpError, SiteAccess, SiteBody, SiteRequest, SiteResponse};
use mp_torrent::pyurl::normalize_http_url;

use crate::feed::{self, RssItem};
use crate::link;

/// 报文大小上限（50 MB）。
const MAX_SIZE: usize = 50 * 1024 * 1024;

/// 一次抓取的结论（Python 返回列表、`None` 与 `False`）。
#[derive(Debug, Clone, PartialEq)]
pub enum Fetched {
    /// 有效订阅的条目，可以为空
    Items(Vec<RssItem>),
    /// 站点明确提示链接已过期
    Expired,
    /// 其他失败（已记录日志）
    Failed,
}

/// 请求订阅或生成链接用到的站点设置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchOptions {
    /// 是否使用系统代理
    pub proxy: bool,
    /// 超时秒数；没有配置时用各请求的默认值
    pub timeout: Option<i64>,
    /// User-Agent
    pub ua: Option<String>,
    /// 站点的访问频率设置；没有对应站点时为 `None`
    pub rate: Option<SiteRateConfig>,
}

impl FetchOptions {
    fn timeout(&self, default: u64) -> u64 {
        self.timeout
            .and_then(|t| u64::try_from(t).ok())
            .filter(|t| *t > 0)
            .unwrap_or(default)
    }

    /// 等待站点额度；没有对应站点时不等。
    async fn wait(&self, access: &SiteAccess) -> Result<(), String> {
        match &self.rate {
            Some(rate) => access.wait_for_site(rate).await,
            None => Ok(()),
        }
    }

    /// 站点返回 429 时暂停后续访问并返回说明。
    fn throttled(&self, access: &SiteAccess, response: &SiteResponse) -> Option<String> {
        access.throttled(self.rate.as_ref()?, response)
    }

    fn request(&self, access: &SiteAccess, url: &str) -> SiteRequest {
        SiteRequest {
            url: url.to_owned(),
            ua: self.ua.clone(),
            proxy: access.settings().proxy.filter(|_| self.proxy),
            timeout: Some(self.timeout(30)),
            follow_redirects: true,
            ..SiteRequest::default()
        }
    }
}

/// `RssHelper.parse`：抓取并解析订阅。
pub async fn fetch(access: &SiteAccess, url: &str, options: &FetchOptions) -> Fetched {
    let Some(url) = normalize_http_url(url) else {
        return Fetched::Failed;
    };
    let shown = mask_url_credentials(&url);
    if let Err(reason) = options.wait(access).await {
        tracing::warn!("暂不获取RSS：{reason}，URL: {shown}");
        return Fetched::Failed;
    }
    let response = match access.http().send(options.request(access, &url)).await {
        Ok(response) => response,
        Err(HttpError::NoResponse) => {
            tracing::error!("获取RSS失败：请求返回空值，URL: {shown}");
            return Fetched::Failed;
        }
        Err(error) => {
            tracing::error!("获取RSS失败：{error}");
            return Fetched::Failed;
        }
    };
    if let Some(reason) = options.throttled(access, &response) {
        tracing::warn!("RSS请求失败，{reason}，URL: {shown}");
        return Fetched::Failed;
    }
    let detect = access.settings().detect;
    let tz = access.tz().clone();
    // 解码与解析可能处理几十兆报文，放到阻塞线程。
    tokio::task::spawn_blocking(move || interpret(&response, &shown, detect, &tz))
        .await
        .unwrap_or(Fetched::Failed)
}

fn interpret(
    response: &SiteResponse,
    shown: &str,
    detect: mp_http::DetectMode,
    tz: &jiff::tz::TimeZone,
) -> Fetched {
    let size = response.content.len();
    if size > MAX_SIZE {
        tracing::warn!("RSS文件过大: {}MB，跳过解析", size / 1024 / 1024);
        return Fetched::Failed;
    }
    let ok = response.status == 200;
    // 过期提示可能随错误状态码返回，先于状态码判断。
    if (ok || response.text.to_lowercase().contains("rss")) && link::is_expired(&response.text) {
        return Fetched::Expired;
    }
    if !ok {
        tracing::error!("RSS请求失败，状态码: {}, URL: {shown}", response.status);
        return Fetched::Failed;
    }
    let encoding = requests_encoding(response.header("content-type"));
    let mut xml = decode_xml(&response.content, encoding.as_deref(), detect);
    if xml.is_empty() {
        xml.clone_from(&response.text);
    }
    if mp_config::py_strip(&xml).is_empty() {
        tracing::error!("RSS内容为空");
        return Fetched::Failed;
    }
    if !feed::is_rss_document(&xml) {
        tracing::error!("RSS内容不是有效的订阅文档，可能是登录页或错误页");
        return Fetched::Failed;
    }
    feed::parse_items(&xml, tz).map_or_else(
        || {
            tracing::error!("无法解析RSS内容");
            Fetched::Failed
        },
        Fetched::Items,
    )
}

/// 配方要求用 `FlareSolverr` 打开，却没有配置时的说明。
const NEEDS_SOLVER: &str = "该站点的 RSS 页面只能用 FlareSolverr 打开，请在「设定 → 站点」填写 FlareSolverr 服务地址，或手工填写 RSS 地址";

/// `RssHelper.get_rss_link`：按站点配方生成 RSS 链接。
///
/// `render` 为真或配方要求时用 `FlareSolverr` 打开；没有配置时返回说明，不改用普通请求。
///
/// # Errors
///
/// 不含凭据的失败原因。
pub async fn site_link(
    access: &SiteAccess,
    url: &str,
    cookie: &str,
    render: bool,
    options: &FetchOptions,
) -> Result<String, String> {
    let hide = |error: &str| {
        let message = mask_url_credentials(&format!("获取 {url} RSS链接失败：{error}"));
        if cookie.is_empty() {
            message
        } else {
            message.replace(cookie, "<REDACTED>")
        }
    };
    let recipe = link::recipe(url).map_err(|e| hide(&e.to_string()))?;
    let html = if recipe.render || render {
        let request = RenderRequest {
            url: recipe.url.clone(),
            cookie: cookie.to_owned(),
            ua: options.ua.clone().unwrap_or_default(),
            proxy: options.proxy,
            timeout: options.timeout(60),
        };
        options.wait(access).await.map_err(|reason| hide(&reason))?;
        let page = access.browser().render(request).await;
        page.map_err(|reason| {
            // 站点自己没有打开开关，关不掉，只能填地址或手工填写。
            hide(if render { &reason } else { NEEDS_SOLVER })
        })?
    } else {
        let send = async |request: SiteRequest| {
            options.wait(access).await.map_err(|reason| hide(&reason))?;
            match access.http().send(request).await {
                Ok(response) if response.status == 200 => Ok(response.text),
                Ok(response) => Err(match options.throttled(access, &response) {
                    Some(reason) => hide(&reason),
                    None => format!(
                        "获取 {url} RSS链接失败，错误码：{}，错误原因：{}",
                        response.status, response.reason
                    ),
                }),
                Err(HttpError::NoResponse) => Err(format!("获取RSS链接失败：无法连接 {url} ")),
                Err(error) => Err(hide(&error.to_string())),
            }
        };
        let open = || SiteRequest {
            headers: vec![("Cookie".to_owned(), cookie.to_owned())],
            ..options.request(access, &recipe.url)
        };
        if recipe.get {
            Some(send(open()).await?)
        } else {
            let mut form: Vec<(String, String)> = recipe
                .params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.to_string()))
                .collect();
            if let Some(token) = recipe.token {
                let value = link::extract_token(&send(open()).await?, token)
                    .ok_or_else(|| format!("获取RSS链接失败：{url}"))?;
                form.push((token.field.to_owned(), value));
            }
            let request = SiteRequest {
                post: true,
                cookie: Some(cookie.to_owned()),
                body: SiteBody::Form(form),
                ..options.request(access, &recipe.url)
            };
            Some(send(request).await?)
        }
    };
    html.filter(|html| !html.is_empty())
        .and_then(|html| link::extract_link(&html, &recipe))
        .ok_or_else(|| format!("获取RSS链接失败：{url}"))
}
