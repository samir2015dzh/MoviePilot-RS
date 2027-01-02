//! 图片代理：地址检查、逐跳抓取、缓存（Python `fetch_image` 端点函数与 `ImageHelper`）。

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cookie_store::{CookieStore, RawCookie};
use md5::{Digest, Md5};

use crate::address::{is_global, is_private, parse_networks};
use crate::block_log::BlockLog;
use crate::cache::ImageCache;
use crate::dns::{Dns, Resolver, SystemResolver};
use crate::format::identify;
use crate::sign::{IMAGE_PROXY, verify_signed_url};
use crate::transport::{
    HttpTransport, Transport, TransportError, TransportRequest, TransportResponse,
};
use crate::url::{
    Target, github_mirror_url, matches_allowlist, matches_trusted_host, redirect_target,
    same_origin, thumbnail_url,
};

/// 请求原地址的次数：短暂失败时从原地址重来，可能换到别的节点。
const ATTEMPTS: usize = 2;
/// 重定向次数上限。
const MAX_REDIRECTS: usize = 5;
/// 单次请求的超时。
const TIMEOUT: Duration = Duration::from_secs(20);
/// GitHub 镜像的单次请求超时。
const MIRROR_TIMEOUT: Duration = Duration::from_secs(15);
/// 取一张图的总时限，防止对端以极慢的速度占住请求（Python 没有）。
const TOTAL_TIMEOUT: Duration = Duration::from_mins(2);

/// 一次请求用到的配置快照。
#[derive(Clone, Default)]
pub struct ImageConfig {
    /// 允许的域名：`SECURITY_IMAGE_DOMAINS`、站点地址与 `TMDB_IMAGE_DOMAIN`
    pub allowed_domains: Vec<String>,
    /// 允许访问的非公网网段（`IMAGE_PROXY_ALLOWED_PRIVATE_RANGES`）
    pub allowed_private_ranges: Vec<String>,
    /// 受信主机：已启用媒体服务器的 `host`/`play_host`，见 [`crate::url::trusted_hosts`]
    pub trusted_hosts: Vec<String>,
    /// 签名密钥（`RESOURCE_SECRET_KEY`）
    pub secret: String,
    /// 系统代理
    pub proxy: Option<String>,
    /// GitHub 镜像前缀（`GITHUB_PROXY`）
    pub github_proxy: Option<String>,
    /// 浏览器标识（`NORMAL_USER_AGENT`）
    pub user_agent: String,
}

impl std::fmt::Debug for ImageConfig {
    /// 不输出签名密钥与代理地址（可能带账号）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageConfig")
            .field("allowed_domains", &self.allowed_domains)
            .field("allowed_private_ranges", &self.allowed_private_ranges)
            .field("trusted_hosts", &self.trusted_hosts)
            .finish_non_exhaustive()
    }
}

/// 一次图片代理请求。
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageRequest<'a> {
    /// 图片地址，可带签名片段
    pub url: &'a str,
    /// 是否走系统代理；`None` 时豆瓣与内网地址直连，其余走代理
    pub proxy: Option<bool>,
    /// 是否读取磁盘缓存；新取回的图片总会写入（同 Python）
    pub use_cache: bool,
    /// 媒体服务器缩略图的最大宽度
    pub max_width: Option<u32>,
    /// 媒体服务器缩略图的质量
    pub quality: Option<u32>,
}

/// 通过内容校验的图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// 内容
    pub content: Vec<u8>,
    /// 按内容识别的类型
    pub mime: &'static str,
}

impl Image {
    /// 内容的 MD5（十六进制），用作 `ETag`。
    #[must_use]
    pub fn etag(&self) -> String {
        hex::encode(Md5::digest(&self.content))
    }
}

/// 拒绝访问的原因（Python `UrlSafetyReason`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// 协议或写法不被接受，或域名不在允许名单内
    DomainNotAllowed,
    /// 域名解析失败
    DnsFailed,
    /// 解析到非公网地址
    NonGlobal,
    /// 配置了允许的非公网网段，但有地址不在其中
    MixedOrDisallowedPrivate,
}

impl Reason {
    /// 日志中的原因代码。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DomainNotAllowed => "domain_not_allowed",
            Self::DnsFailed => "dns_resolution_failed",
            Self::NonGlobal => "non_global_dns_result",
            Self::MixedOrDisallowedPrivate => "mixed_or_disallowed_private_result",
        }
    }
}

/// 拒绝访问的地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    /// 原因
    pub reason: Reason,
    /// 解析到的地址
    pub ips: Vec<IpAddr>,
}

/// 检查解析结果：全部是公网地址，或全部落在允许的非公网网段内。
fn check_addresses(addresses: &[IpAddr], ranges: &[String]) -> Result<(), Reason> {
    if addresses.is_empty() {
        return Err(Reason::DnsFailed);
    }
    if addresses.iter().all(|ip| is_global(*ip)) {
        return Ok(());
    }
    let networks = parse_networks(ranges);
    if networks.is_empty() {
        return Err(Reason::NonGlobal);
    }
    if addresses
        .iter()
        .all(|ip| networks.iter().any(|n| n.contains(*ip)))
    {
        Ok(())
    } else {
        Err(Reason::MixedOrDisallowedPrivate)
    }
}

/// 没有取到图片的原因。
enum Failure {
    /// 连不上或读取中断
    Network,
    /// 站点拒绝、内容不合要求或目标不被允许
    Refused,
}

/// 允许访问的一跳：只能连接到这些地址。
struct Hop {
    target: Target,
    addresses: Vec<IpAddr>,
}

/// 重定向目标与内部抓取的检查口径。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// 图片代理接口：非公网网段只对允许名单内的主机开放
    Proxy,
    /// 宿主自己发起的抓取：非公网网段对任何主机开放（Python 的默认校验）
    Internal,
}

/// 沿用首跳的传输参数。
struct Options {
    proxy: Option<String>,
    referer: Option<String>,
    timeout: Duration,
    scope: Scope,
}

/// 图片代理。
pub struct ImageProxy {
    dns: Dns,
    transport: Arc<dyn Transport>,
    cache: ImageCache,
    blocked: BlockLog,
}

impl std::fmt::Debug for ImageProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageProxy")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl ImageProxy {
    /// 用系统解析器与真实网络创建；`cache_path` 为 `CACHE_PATH`。
    #[must_use]
    pub fn new(cache_path: &Path) -> Self {
        Self::with_ports(
            cache_path,
            Arc::new(SystemResolver),
            Arc::new(HttpTransport),
        )
    }

    /// 指定解析与传输端口。地址检查在端口之外进行，换端口不会放宽检查。
    #[must_use]
    pub fn with_ports(
        cache_path: &Path,
        resolver: Arc<dyn Resolver>,
        transport: Arc<dyn Transport>,
    ) -> Self {
        Self {
            dns: Dns::new(resolver),
            transport,
            cache: ImageCache::new(cache_path),
            blocked: BlockLog::default(),
        }
    }

    /// 清理保留天数之外的缓存文件，见 [`ImageCache::remove_expired`]。会阻塞，应在阻塞线程里调用。
    pub fn remove_expired(&self, days: i64) {
        match self.cache.remove_expired(days) {
            Ok(0) => {}
            Ok(removed) => tracing::info!("已清理 {removed} 个过期的图片缓存文件"),
            Err(error) => tracing::warn!("图片缓存清理失败：{error}"),
        }
    }

    /// 图片代理接口的抓取：检查地址后读缓存或请求远端。拒绝访问、抓取失败或内容不是图片时为 `None`。
    ///
    /// 命中缓存前也要通过地址检查。
    pub async fn fetch(&self, config: &ImageConfig, request: ImageRequest<'_>) -> Option<Image> {
        if request.url.is_empty() {
            return None;
        }
        let mut hop = match self.check_first(config, request.url).await {
            Ok(hop) => hop,
            Err((target, denied)) => {
                self.blocked.record(
                    target.map(|t| t.origin()).as_deref(),
                    &denied,
                    request
                        .url
                        .split_once('#')
                        .is_some_and(|(_, fragment)| fragment.contains("mp_sig=")),
                    &config.allowed_private_ranges,
                );
                return None;
            }
        };
        if request.max_width.is_some() || request.quality.is_some() {
            let url = thumbnail_url(&hop.target.text, request.max_width, request.quality);
            hop.target = Target::parse(&url)?;
        }
        self.load(config, hop, request.proxy, request.use_cache, Scope::Proxy)
            .await
    }

    /// 宿主自己发起的抓取（通知海报等，Python `ImageHelper().fetch_image(url)`）：不要求在允许名单内，但每一跳都必须是
    /// 公网地址、允许的非公网网段或受信的媒体服务器。
    pub async fn fetch_internal(
        &self,
        config: &ImageConfig,
        url: &str,
        proxy: Option<bool>,
        use_cache: bool,
    ) -> Option<Image> {
        let checked = match Target::parse(url) {
            Some(target) => self.check_next(config, target, Scope::Internal).await,
            None => Err((
                None,
                Denied {
                    reason: Reason::DomainNotAllowed,
                    ips: Vec::new(),
                },
            )),
        };
        match checked {
            Ok(hop) => {
                self.load(config, hop, proxy, use_cache, Scope::Internal)
                    .await
            }
            Err((target, denied)) => {
                self.blocked.record(
                    target.map(|t| t.origin()).as_deref(),
                    &denied,
                    false,
                    &config.allowed_private_ranges,
                );
                None
            }
        }
    }

    /// 首跳检查（Python `is_safe_image_url_async`）：允许名单内且地址安全，或是受信主机，或带有效签名。
    ///
    /// 后两种来自宿主自己的配置与签发，可以是内网地址，但仍固定连接到这次解析的结果。
    async fn check_first(
        &self,
        config: &ImageConfig,
        url: &str,
    ) -> Result<Hop, (Option<Target>, Denied)> {
        let mut denied = Denied {
            reason: Reason::DomainNotAllowed,
            ips: Vec::new(),
        };
        let Some(target) = Target::parse(url) else {
            return Err((None, denied));
        };
        let listed = matches_allowlist(&target, &config.allowed_domains);
        let granted = matches_trusted_host(&target, &config.trusted_hosts)
            || verify_signed_url(url, &config.secret, IMAGE_PROXY).is_some();
        if !listed && !granted {
            return Err((Some(target), denied));
        }
        let addresses = self.addresses(&target).await;
        if let Err(reason) = check_addresses(&addresses, &config.allowed_private_ranges)
            && !granted
        {
            denied.reason = reason;
            denied.ips = addresses;
            return Err((Some(target), denied));
        }
        Ok(Hop { target, addresses })
    }

    /// 重定向目标的检查（Python `is_safe_image_redirect_url_async`）：原图的签名不授权跳转目标。
    async fn check_next(
        &self,
        config: &ImageConfig,
        target: Target,
        scope: Scope,
    ) -> Result<Hop, (Option<Target>, Denied)> {
        let addresses = self.addresses(&target).await;
        if matches_trusted_host(&target, &config.trusted_hosts) {
            return Ok(Hop { target, addresses });
        }
        let ranges: &[String] =
            if scope == Scope::Internal || matches_allowlist(&target, &config.allowed_domains) {
                &config.allowed_private_ranges
            } else {
                &[]
            };
        match check_addresses(&addresses, ranges) {
            Ok(()) => Ok(Hop { target, addresses }),
            Err(reason) => Err((
                Some(target),
                Denied {
                    reason,
                    ips: addresses,
                },
            )),
        }
    }

    async fn addresses(&self, target: &Target) -> Vec<IpAddr> {
        match target.literal_ip() {
            Some(ip) => vec![ip],
            None => {
                self.dns
                    .addresses(target.url.host_str().unwrap_or_default())
                    .await
            }
        }
    }

    async fn load(
        &self,
        config: &ImageConfig,
        hop: Hop,
        proxy: Option<bool>,
        use_cache: bool,
        scope: Scope,
    ) -> Option<Image> {
        let key = hop.target.text.clone();
        if use_cache {
            let (cache, url) = (self.cache.clone(), key.clone());
            let cached = tokio::task::spawn_blocking(move || {
                let content = cache.read(&url)?;
                identify(&content, false).map(|mime| Image { content, mime })
            });
            if let Ok(Some(image)) = cached.await {
                return Some(image);
            }
        }
        let origin = hop.target.origin();
        let fetched =
            tokio::time::timeout(TOTAL_TIMEOUT, self.fetch_remote(config, hop, proxy, scope));
        let Ok(Some(image)) = fetched.await else {
            tracing::warn!("Failed to fetch image from URL: {origin}");
            return None;
        };
        if !use_cache {
            return Some(image);
        }
        let (cache, content) = (self.cache.clone(), image.content.clone());
        match tokio::task::spawn_blocking(move || cache.write(&key, &content)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("图片缓存写入失败：{error}"),
            Err(_) => tracing::warn!("图片缓存写入失败"),
        }
        Some(image)
    }

    async fn fetch_remote(
        &self,
        config: &ImageConfig,
        hop: Hop,
        proxy: Option<bool>,
        scope: Scope,
    ) -> Option<Image> {
        if let Some(image) = self.fetch_mirror(config, &hop, scope).await {
            return Some(image);
        }
        let referer = hop
            .target
            .text
            .contains("doubanio.com")
            .then(|| "https://movie.douban.com/".to_owned());
        let direct = referer.is_some() || hop.addresses.iter().any(|ip| is_private(*ip));
        let options = Options {
            proxy: config.proxy.clone().filter(|_| proxy.unwrap_or(!direct)),
            referer,
            timeout: TIMEOUT,
            scope,
        };
        let response = match self.request(config, &hop, &options).await {
            Ok(response) => response,
            // 要求直连的图片连不上时，改走系统代理再试一次（官方 ba2f222f9）；内网地址不交给代理。
            Err(Failure::Network) if proxy == Some(false) && !direct => {
                let system = Options {
                    proxy: Some(config.proxy.clone()?),
                    ..options
                };
                self.request(config, &hop, &system).await.ok()?
            }
            Err(_) => return None,
        };
        verified(response).await
    }

    /// 先试 GitHub 镜像：匿名直连，失败时安静地回到原地址。
    async fn fetch_mirror(&self, config: &ImageConfig, hop: &Hop, scope: Scope) -> Option<Image> {
        let url = github_mirror_url(&hop.target.text, config.github_proxy.as_deref()?)?;
        let options = Options {
            proxy: None,
            referer: None,
            timeout: MIRROR_TIMEOUT,
            scope,
        };
        let mirror = Target::parse(&url)?;
        let addresses = self.addresses(&mirror).await;
        check_addresses(&addresses, &config.allowed_private_ranges).ok()?;
        let mirror = Hop {
            target: mirror,
            addresses,
        };
        let response = self.request(config, &mirror, &options).await.ok()?;
        verified(response).await
    }

    /// 从首跳开始请求，网络错误与短暂故障时从头再来一次；只返回状态码 200 的响应。
    async fn request(
        &self,
        config: &ImageConfig,
        first: &Hop,
        options: &Options,
    ) -> Result<TransportResponse, Failure> {
        let mut failure = Failure::Refused;
        for _ in 0..ATTEMPTS {
            failure = match self.follow(config, first, options).await {
                Ok(Some(response)) if response.status == 200 => return Ok(response),
                Ok(Some(response)) if matches!(response.status, 408 | 500 | 502 | 503 | 504) => {
                    Failure::Refused
                }
                Err(TransportError::Network(kind)) => {
                    tracing::debug!("图片请求失败：{}，{kind:?}", first.target.origin());
                    Failure::Network
                }
                Ok(_) | Err(_) => return Err(Failure::Refused),
            }
        }
        Err(failure)
    }

    /// 逐跳检查并跟随重定向；目标不被允许或次数超限时为 `None`。
    ///
    /// 每一跳都重新解析、检查并固定地址。换了来源就清掉 Cookie 与 `Referer`，之后也不再恢复。
    async fn follow(
        &self,
        config: &ImageConfig,
        first: &Hop,
        options: &Options,
    ) -> Result<Option<TransportResponse>, TransportError> {
        let mut request = TransportRequest {
            url: first.target.url.clone(),
            addresses: first.addresses.clone(),
            proxy: options.proxy.clone(),
            user_agent: config.user_agent.clone(),
            referer: options.referer.clone(),
            cookie: None,
            timeout: options.timeout,
        };
        let mut current = first.target.clone();
        let mut jar = CookieStore::default();
        for redirects in 0..=MAX_REDIRECTS {
            let response = self.transport.get(request.clone()).await?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(Some(response));
            }
            let target = response
                .location
                .as_deref()
                .and_then(|location| redirect_target(&current.text, location));
            let Some(target) = target.filter(|_| redirects < MAX_REDIRECTS) else {
                return Ok(None);
            };
            let next = match self.check_next(config, target, options.scope).await {
                Ok(next) => next,
                Err((target, denied)) => {
                    self.blocked.record(
                        target.map(|t| t.origin()).as_deref(),
                        &denied,
                        false,
                        &config.allowed_private_ranges,
                    );
                    return Ok(None);
                }
            };
            if same_origin(&current, &next.target) {
                let cookies = response
                    .set_cookie
                    .iter()
                    .filter_map(|value| RawCookie::parse(value.clone()).ok());
                jar.store_response_cookies(cookies, &current.url);
                let pairs: Vec<String> = jar
                    .get_request_values(&next.target.url)
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect();
                request.cookie = (!pairs.is_empty()).then(|| pairs.join("; "));
            } else {
                jar.clear();
                request.cookie = None;
                request.referer = None;
            }
            request.url = next.target.url.clone();
            request.addresses = next.addresses;
            current = next.target;
        }
        Ok(None)
    }
}

/// 只返回通过完整校验的图片。
async fn verified(response: TransportResponse) -> Option<Image> {
    let content = response.body;
    tokio::task::spawn_blocking(move || {
        identify(&content, true).map(|mime| Image { content, mime })
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_secrets() {
        let config = ImageConfig {
            secret: "synthetic-secret".into(),
            proxy: Some("http://user:synthetic-pass@proxy.invalid".into()),
            github_proxy: Some("https://synthetic-mirror.invalid".into()),
            ..ImageConfig::default()
        };
        let text = format!("{config:?}");
        assert!(text.contains("trusted_hosts"), "{text}");
        assert!(!text.contains("synthetic"), "{text}");
    }
}
