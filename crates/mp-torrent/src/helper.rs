//! 种子下载（`app/application/torrent/download.py` 的 `TorrentHelper.download_torrent` 及其请求、重定向、
//! 重试、确认页与缓存处理）。

use std::sync::Arc;

use md5::{Digest as _, Md5};

use crate::cache::{InvalidTorrentCache, TorrentFileCache};
use crate::confirmation::{self, Confirmation};
use crate::identity;
use crate::parse::torrent_file_info;
use crate::pyurl::{self, Netloc, UrlError};
use crate::ratelimit::torrent_rate_limit_error;
use crate::transport::{
    BoxFuture, TorrentMethod, TorrentRequest, TorrentResponse, TorrentTransport,
};

/// 站点流控的定位依据（Python `site_request_config(url, site_id)` 的入参：原始下载地址与站点 ID）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SiteRequestKey {
    /// 原始下载地址
    pub url: String,
    /// 资源所属站点 ID
    pub site_id: Option<i64>,
}

/// 站点请求额度（Python `wait_for_site_request`/`defer_site_request`）。站点限流随 P6 接入。
pub trait SiteThrottle: Send + Sync {
    /// 实际请求前等待额度；站点处于冷却时返回限流说明（Python `RateLimitExceededException`）。
    fn wait<'a>(&'a self, site: &'a SiteRequestKey) -> BoxFuture<'a, Result<(), String>>;
    /// 记录站点返回的明确限流，后续请求共用冷却。
    fn defer(&self, site: &SiteRequestKey, error: &str);
}

/// P6 接入前的站点额度：不等待、不记录。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSiteThrottle;

impl SiteThrottle for NoSiteThrottle {
    fn wait<'a>(&'a self, _site: &'a SiteRequestKey) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn defer(&self, _site: &SiteRequestKey, _error: &str) {}
}

/// 站点协议端口（Python `get_site_protocol_port()` 中下载用到的三项）；默认是通用规则，
/// 专站适配器随 P6 接入。
pub trait SiteProtocol: Send + Sync {
    /// 短时签名下载地址。
    fn is_expiring_download_url(&self, url: &str) -> bool {
        identity::is_expiring_download_url(Some(url))
    }

    /// 首次下载确认响应。
    fn is_download_confirmation(&self, content: &[u8]) -> bool {
        confirmation::is_download_confirmation(content)
    }

    /// 解析确认表单。
    fn parse_download_confirmation(
        &self,
        text: &str,
        url: &str,
    ) -> Result<Option<Confirmation>, UrlError> {
        confirmation::parse_download_confirmation(text, url)
    }
}

/// 通用站点协议。
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultSiteProtocol;

impl SiteProtocol for DefaultSiteProtocol {}

/// 重试退避（Python `time.sleep`）。
pub trait Sleeper: Send + Sync {
    /// 休眠指定秒数。
    fn sleep(&self, seconds: u64) -> BoxFuture<'_, ()>;
}

/// 基于 tokio 的休眠。
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, seconds: u64) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_secs(seconds)))
    }
}

/// 种子内容：磁力链接文本或种子二进制。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentContent {
    /// 磁力链接
    Magnet(String),
    /// 种子文件内容
    Bytes(Vec<u8>),
}

/// `download_torrent` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    /// 种子下载地址
    pub url: String,
    /// 站点 Cookie
    pub cookie: Option<String>,
    /// User-Agent
    pub ua: Option<String>,
    /// Referer
    pub referer: Option<String>,
    /// 是否使用系统代理
    pub proxy: bool,
    /// 是否记忆失败地址并启用普通 GET 重试
    pub cache_invalid: bool,
    /// 资源所属站点 ID
    pub site_id: Option<i64>,
}

impl DownloadRequest {
    /// 只有地址、其他参数取 Python 默认值。
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            cookie: None,
            ua: None,
            referer: None,
            proxy: false,
            cache_invalid: true,
            site_id: None,
        }
    }
}

/// `download_torrent` 的结果（Python 五元组）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DownloadOutcome {
    /// `torrents` 区域内的缓存键（`<md5>.torrent`）
    pub cache_path: Option<String>,
    /// 种子内容或磁力链接
    pub content: Option<TorrentContent>,
    /// 种子根目录名
    pub folder: String,
    /// 种子文件清单
    pub files: Vec<String>,
    /// 失败原因或说明；成功为空
    pub error: String,
}

impl DownloadOutcome {
    fn failed(cache_path: Option<&str>, error: impl Into<String>) -> Self {
        Self {
            cache_path: cache_path.map(str::to_owned),
            error: error.into(),
            ..Self::default()
        }
    }
}

/// 请求失败的分类（Python 分别为 `RateLimitExceededException`、`TorrentRequestError`、`ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchError {
    RateLimited(String),
    Transport(String),
    Invalid(String),
}

impl FetchError {
    fn into_message(self) -> String {
        match self {
            Self::RateLimited(m) | Self::Transport(m) | Self::Invalid(m) => m,
        }
    }
}

impl From<UrlError> for FetchError {
    fn from(err: UrlError) -> Self {
        Self::Invalid(err.0)
    }
}

/// `_is_transient_torrent_status`：403 与 5xx 可能来自站点前置代理。
#[must_use]
pub fn is_transient_torrent_status(status: u16) -> bool {
    status == 403 || (500..=599).contains(&status)
}

/// `_torrent_magnet_link`：从最终跳转地址或响应正文提取磁力链接。
fn torrent_magnet_link(response: Option<&TorrentResponse>, url: &str) -> Option<String> {
    if url.starts_with("magnet:") {
        return Some(url.to_owned());
    }
    response
        .filter(|r| r.status == 200 && r.content.starts_with(b"magnet:"))
        .map(|r| r.text.clone())
}

/// 下载地址的缓存键：`md5(url).hexdigest() + ".torrent"`。
#[must_use]
pub fn torrent_cache_key(url: &str) -> String {
    format!("{}.torrent", hex::encode(Md5::digest(url.as_bytes())))
}

/// 种子下载服务（Python `TorrentHelper` 的下载部分）。
#[derive(Clone)]
pub struct TorrentHelper {
    transport: Arc<dyn TorrentTransport>,
    throttle: Arc<dyn SiteThrottle>,
    protocol: Arc<dyn SiteProtocol>,
    sleeper: Arc<dyn Sleeper>,
    cache: TorrentFileCache,
    invalid: InvalidTorrentCache,
    proxy: Option<String>,
}

impl std::fmt::Debug for TorrentHelper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentHelper")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl TorrentHelper {
    /// 以传输端口、`TEMP_PATH` 缓存与共享的无效地址记忆创建；站点额度与协议取默认实现。
    #[must_use]
    pub fn new(
        transport: Arc<dyn TorrentTransport>,
        cache: TorrentFileCache,
        invalid: InvalidTorrentCache,
    ) -> Self {
        Self {
            transport,
            throttle: Arc::new(NoSiteThrottle),
            protocol: Arc::new(DefaultSiteProtocol),
            sleeper: Arc::new(TokioSleeper),
            cache,
            invalid,
            proxy: None,
        }
    }

    /// 系统代理（Python `config.proxy`），`proxy=True` 的请求使用。
    #[must_use]
    pub fn with_proxy(mut self, proxy: Option<String>) -> Self {
        self.proxy = proxy;
        self
    }

    /// 替换站点额度端口。
    #[must_use]
    pub fn with_throttle(mut self, throttle: Arc<dyn SiteThrottle>) -> Self {
        self.throttle = throttle;
        self
    }

    /// 替换站点协议端口。
    #[must_use]
    pub fn with_protocol(mut self, protocol: Arc<dyn SiteProtocol>) -> Self {
        self.protocol = protocol;
        self
    }

    /// 替换退避休眠。
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// 种子文件缓存。
    #[must_use]
    pub fn cache(&self) -> &TorrentFileCache {
        &self.cache
    }

    /// 站点协议端口。
    #[must_use]
    pub fn protocol(&self) -> &dyn SiteProtocol {
        self.protocol.as_ref()
    }

    /// `is_invalid`。
    #[must_use]
    pub fn is_invalid(&self, url: Option<&str>) -> bool {
        self.invalid.is_invalid(url)
    }

    /// `add_invalid`。
    pub fn add_invalid(&self, url: &str) {
        self.invalid.add_invalid(url);
    }

    /// `async_remove_invalid`。
    pub fn remove_invalid(&self, url: Option<&str>) {
        self.invalid.remove_invalid(url);
    }

    /// `_request_torrent`：每次实际请求前共享站点额度。
    async fn request_torrent(
        &self,
        site: &SiteRequestKey,
        request: TorrentRequest,
    ) -> Result<Option<TorrentResponse>, FetchError> {
        self.throttle
            .wait(site)
            .await
            .map_err(FetchError::RateLimited)?;
        let response = self
            .transport
            .request(request)
            .await
            .map_err(|err| FetchError::Transport(err.0))?;
        if let Some(error) = torrent_rate_limit_error(response.as_ref()) {
            self.throttle.defer(site, &error);
        }
        Ok(response)
    }

    /// `_should_retry_torrent_response`。
    fn should_retry(&self, response: Option<&TorrentResponse>) -> bool {
        let Some(response) = response else {
            return true;
        };
        if torrent_rate_limit_error(Some(response)).is_some() {
            return false;
        }
        if response.status != 200 {
            return is_transient_torrent_status(response.status);
        }
        if response.content.starts_with(b"magnet:") {
            return false;
        }
        if !torrent_file_info(&response.content).1.is_empty() {
            return false;
        }
        !self.protocol.is_download_confirmation(&response.content)
    }

    /// `_request_torrent_get`：普通 GET 瞬时失败时退避 1、2 秒。
    async fn request_torrent_get(
        &self,
        retry: bool,
        site: &SiteRequestKey,
        request: &TorrentRequest,
    ) -> Result<Option<TorrentResponse>, FetchError> {
        let attempts = if retry { 3 } else { 1 };
        for attempt in 0..attempts {
            match self.request_torrent(site, request.clone()).await {
                Err(FetchError::Transport(message)) => {
                    if !retry || attempt == 2 {
                        return Err(FetchError::Transport(message));
                    }
                }
                Err(other) => return Err(other),
                Ok(response) => {
                    if !retry || attempt == 2 || !self.should_retry(response.as_ref()) {
                        return Ok(response);
                    }
                }
            }
            tracing::warn!("种子下载遇到瞬时失败，将进行第 {} 次重试", attempt + 1);
            self.sleeper.sleep(attempt + 1).await;
        }
        Ok(None)
    }

    /// `_request_torrent_redirects`：有界处理跳转，跨来源后永久移除凭据和 Referer。
    ///
    /// POST 收到 301/302/303 后改用 GET；307/308 仅在同来源保留表单。确认 POST 不自动重试，
    /// 后续 GET 沿用原下载地址的重试策略。返回最终响应、最终地址及允许在该地址使用的 Cookie。
    async fn request_redirects(
        &self,
        start: RedirectStart,
        ua: Option<&str>,
        proxy: Option<&str>,
        retry: bool,
        site: &SiteRequestKey,
    ) -> Result<(Option<TorrentResponse>, String, Option<String>), FetchError> {
        let RedirectStart {
            mut url,
            mut cookie,
            mut referer,
            mut method,
            mut data,
        } = start;
        let mut seen: Vec<(TorrentMethod, String)> = Vec::new();
        for _hop in 0..9 {
            if seen.iter().any(|(m, u)| *m == method && *u == url) {
                return Err(FetchError::Invalid("种子下载重定向出现环路".to_owned()));
            }
            seen.push((method, url.clone()));
            let request = TorrentRequest {
                method,
                url: url.clone(),
                cookie: cookie.clone(),
                ua: ua.map(str::to_owned),
                referer: referer.clone(),
                proxy: proxy.map(str::to_owned),
                follow_redirects: false,
                data: if method == TorrentMethod::Post {
                    data.clone()
                } else {
                    None
                },
            };
            let response = if method == TorrentMethod::Post {
                self.request_torrent(site, request).await?
            } else {
                let retry_get = retry && !self.protocol.is_expiring_download_url(&url);
                self.request_torrent_get(retry_get, site, &request).await?
            };
            if let Some(response) = &response {
                cookie = with_issued_cookies(cookie, response);
            }
            let response = match response {
                Some(r) if matches!(r.status, 301 | 302 | 303 | 307 | 308) => r,
                other => return Ok((other, url, cookie)),
            };
            let location = response
                .header("Location")
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let Some(location) = location else {
                return Err(FetchError::Invalid("种子下载重定向缺少目标地址".to_owned()));
            };
            let destination = pyurl::urljoin(&url, &location)?;
            if destination.starts_with("magnet:") {
                return Ok((None, destination, None));
            }
            let target = pyurl::urlsplit_raw(&destination)?;
            let netloc = Netloc(target.netloc.as_deref().unwrap_or(""));
            let valid = matches!(target.scheme.as_deref(), Some("http" | "https"))
                && netloc.hostname().is_some_and(|h| !h.is_empty())
                && netloc.username().is_none_or(str::is_empty)
                && netloc.password().is_none_or(str::is_empty);
            if !valid {
                return Err(FetchError::Invalid("种子下载重定向目标无效".to_owned()));
            }
            if matches!(response.status, 301..=303) {
                method = TorrentMethod::Get;
                data = None;
            }
            if !pyurl::same_origin(&url, &destination) {
                if method == TorrentMethod::Post {
                    return Err(FetchError::Invalid(
                        "首次下载确认重定向不能向其他来源提交表单".to_owned(),
                    ));
                }
                cookie = None;
                referer = None;
            }
            url = destination;
        }
        Err(FetchError::Invalid("种子下载重定向次数超过上限".to_owned()))
    }

    /// `_cached_torrent_content`：读取并校验已缓存的种子文件，损坏内容回退到实际下载。
    fn cached_content(&self, cache_path: &str) -> Option<(Vec<u8>, String, Vec<String>)> {
        let content = match self.cache.get(cache_path) {
            Ok(Some(content)) if !content.is_empty() => content,
            Ok(_) => return None,
            Err(err) => {
                // Python 读失败直接抛出；这里记日志后按未命中重新下载。
                tracing::error!("读取缓存的种子文件 {cache_path} 失败：{err}，将重新下载");
                return None;
            }
        };
        let (folder, files) = torrent_file_info(&content);
        if folder.is_empty() && files.is_empty() {
            tracing::error!(
                "处理缓存的种子文件 {cache_path} 时出错: 无效的缓存种子文件，将重新下载"
            );
            return None;
        }
        Some((content, folder, files))
    }

    /// `_cache_valid_torrent_content`：解析合法种子并缓存原始二进制。
    fn cache_valid_content(&self, cache_path: &str, content: &[u8]) -> (String, Vec<String>) {
        let (folder, files) = torrent_file_info(content);
        if !files.is_empty()
            && let Err(err) = self.cache.set(cache_path, content)
        {
            tracing::error!("写入种子缓存 {cache_path} 失败：{err}");
        }
        (folder, files)
    }

    /// 把种子下载到本地（`TorrentHelper.download_torrent`）。
    ///
    /// 返回缓存键、种子内容（或磁力链接）、根目录名、文件清单与错误信息。
    #[allow(clippy::too_many_lines)] // 与 Python 分支一一对应，拆开反而难以对照
    pub async fn download_torrent(&self, request: DownloadRequest) -> DownloadOutcome {
        let DownloadRequest {
            url,
            cookie,
            ua,
            referer,
            proxy,
            cache_invalid,
            site_id,
        } = request;
        if url.starts_with("magnet:") {
            return DownloadOutcome {
                content: Some(TorrentContent::Magnet(url)),
                error: "磁力链接".to_owned(),
                ..DownloadOutcome::default()
            };
        }
        let cache_path = torrent_cache_key(&url);
        let cp = Some(cache_path.as_str());
        let original_url = url.clone();
        if let Some((content, folder, files)) = self.cached_content(&cache_path) {
            return DownloadOutcome {
                cache_path: Some(cache_path),
                content: Some(TorrentContent::Bytes(content)),
                folder,
                files,
                error: String::new(),
            };
        }
        let site = SiteRequestKey {
            url: url.clone(),
            site_id,
        };
        let retry = cache_invalid && !self.protocol.is_expiring_download_url(&url);
        let proxy_url = if proxy { self.proxy.clone() } else { None };
        let ua = ua.as_deref();
        let start = RedirectStart {
            url,
            cookie,
            referer,
            method: TorrentMethod::Get,
            data: None,
        };
        let (mut response, mut url, cookie) = match self
            .request_redirects(start, ua, proxy_url.as_deref(), retry, &site)
            .await
        {
            Ok(result) => result,
            Err(err) => return DownloadOutcome::failed(cp, err.into_message()),
        };
        if let Some(outcome) = magnet_or_rate_limit(response.as_ref(), &url, cp) {
            return outcome;
        }
        let Some(first) = response.as_ref() else {
            return DownloadOutcome::failed(cp, "无法打开链接");
        };
        if first.status != 200 {
            if cache_invalid && !is_transient_torrent_status(first.status) {
                self.add_invalid(&original_url);
            }
            return DownloadOutcome::failed(cp, format!("下载种子出错，状态码：{}", first.status));
        }
        if first.content.is_empty() {
            return DownloadOutcome::failed(cp, "未下载到种子数据");
        }
        // 优先按原始二进制解析，避免合法 torrent 被误判为首次下载 HTML。
        let (folder, files) = self.cache_valid_content(&cache_path, &first.content);
        if !files.is_empty() {
            let content = response.take().map(|r| r.content).unwrap_or_default();
            return success(cache_path, content, folder, files);
        }
        if self.protocol.is_download_confirmation(&first.content) {
            let parsed = self.protocol.parse_download_confirmation(&first.text, &url);
            let confirmation = match parsed {
                Ok(Some(confirmation)) => confirmation,
                Ok(None) => {
                    tracing::warn!("触发首次种子下载，但未找到可安全提交的确认表单");
                    if cache_invalid {
                        self.add_invalid(&original_url);
                    }
                    return DownloadOutcome::failed(
                        cp,
                        "种子数据有误，请确认链接是否正确，如为PT站点则需手工在站点下载一次种子",
                    );
                }
                // Python 在这里抛出 ValueError（未捕获）；这里作为失败原因返回。
                Err(err) => return DownloadOutcome::failed(cp, err.0),
            };
            let start = RedirectStart {
                url: confirmation.action,
                cookie,
                referer: Some(url),
                method: TorrentMethod::Post,
                data: Some(confirmation.data),
            };
            match self
                .request_redirects(start, ua, proxy_url.as_deref(), retry, &site)
                .await
            {
                Ok((next, next_url, _cookie)) => {
                    response = next;
                    url = next_url;
                }
                Err(err) => return DownloadOutcome::failed(cp, err.into_message()),
            }
            if let Some(outcome) = magnet_or_rate_limit(response.as_ref(), &url, cp) {
                return outcome;
            }
            let Some(confirmed) = response.as_ref() else {
                return DownloadOutcome::failed(cp, "无法打开链接");
            };
            if confirmed.status != 200 {
                return DownloadOutcome::failed(
                    cp,
                    format!("下载种子出错，状态码：{}", confirmed.status),
                );
            }
            if confirmed.content.is_empty() {
                return DownloadOutcome::failed(cp, "未下载到种子数据");
            }
            tracing::info!("已提交站点首次种子下载确认，正在校验种子内容");
        }
        // 首次下载提示页面完成后，校验确认请求及其后续跳转取得的内容。
        let content = response.take().map(|r| r.content).unwrap_or_default();
        let (folder, files) = self.cache_valid_content(&cache_path, &content);
        if !files.is_empty() {
            return success(cache_path, content, folder, files);
        }
        // 解析失败时终止，避免把 HTML 继续下沉到下载器或缓存。
        if cache_invalid {
            self.add_invalid(&original_url);
        }
        DownloadOutcome::failed(cp, "种子数据有误，请确认链接是否正确")
    }
}

/// 站点在首次下载确认与跳转途中下发的 Cookie，后续请求要带上（官方 137b86b5c）；立即过期的去掉。
///
/// 只在同一来源内使用，不看 `Path`；没有站点 Cookie 的下载（公开站点）同样保留。
fn with_issued_cookies(cookie: Option<String>, response: &TorrentResponse) -> Option<String> {
    let issued = response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"));
    let mut issued = issued.peekable();
    if issued.peek().is_none() {
        return cookie;
    }
    let mut cookies = mp_http::cookie_parse(cookie.as_deref().unwrap_or_default());
    for (_, line) in issued {
        let mut parts = line.split(';').map(str::trim);
        let Some((name, value)) = parts.next().and_then(|pair| pair.split_once('=')) else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        let expired = parts
            .filter_map(|part| part.split_once('='))
            .any(|(key, age)| {
                key.trim().eq_ignore_ascii_case("max-age")
                    && age.trim().parse::<i64>().is_ok_and(|age| age <= 0)
            });
        if expired || value == "deleted" {
            cookies.shift_remove(name);
        } else if !name.is_empty() {
            cookies.insert(name.to_owned(), value.to_owned());
        }
    }
    (!cookies.is_empty()).then(|| mp_http::cookie_header(&cookies))
}

/// 跳转处理的起点。
struct RedirectStart {
    url: String,
    cookie: Option<String>,
    referer: Option<String>,
    method: TorrentMethod,
    data: Option<Vec<(String, String)>>,
}

fn success(
    cache_path: String,
    content: Vec<u8>,
    folder: String,
    files: Vec<String>,
) -> DownloadOutcome {
    DownloadOutcome {
        cache_path: Some(cache_path),
        content: Some(TorrentContent::Bytes(content)),
        folder,
        files,
        error: String::new(),
    }
}

/// 跳转后的磁力链接与限流响应。
fn magnet_or_rate_limit(
    response: Option<&TorrentResponse>,
    url: &str,
    cache_path: Option<&str>,
) -> Option<DownloadOutcome> {
    if let Some(magnet) = torrent_magnet_link(response, url) {
        return Some(DownloadOutcome {
            cache_path: response.and(cache_path).map(str::to_owned),
            content: Some(TorrentContent::Magnet(magnet)),
            error: "获取到磁力链接".to_owned(),
            ..DownloadOutcome::default()
        });
    }
    torrent_rate_limit_error(response).map(|error| DownloadOutcome::failed(cache_path, error))
}
