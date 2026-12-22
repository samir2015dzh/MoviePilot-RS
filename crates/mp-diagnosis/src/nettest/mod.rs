//! 受控的网络连通性测试（Python `NetworkTestService`）。
//!
//! 只能测试 [`catalogue`] 里登记的目标：按编号，或按与规则完全相同的地址（旧前端）。重定向逐跳核对，只能去往该目标
//! 登记的前缀。返回的说明都是固定文字，不含地址；日志只写到来源（协议、主机与端口）。
//!
//! 与 Python 的差异：
//!
//! - 不列出 Python 依赖源与插件市场两个目标。
//! - 实际请求按 WHATWG 规则解析地址，Python 的检查按 `urllib.parse`；两种读法得出的主机、端口与路径都必须在登记范围
//!   内，反斜杠、`..`、控制字符等写法不能绕过检查。
//! - 直连时先解析域名再固定连接；重定向换了主机时，全部地址须为公网或在 `IMAGE_PROXY_ALLOWED_PRIVATE_RANGES` 内，
//!   否则按未授权跳转处理。登记的首个主机来自程序或管理员的配置，可以是内网地址。首个主机解析到透明代理的虚拟地址
//!   （198.18.0.0/15）时，后面的主机也可以在这个网段。经代理时域名由代理解析，无法核对。
//! - 带 `GITHUB_TOKEN` 的请求头只发给 GitHub 官方主机，不发给第三方加速代理。
//! - 全程限时 [`TOTAL_TIMEOUT`]，正文只在需要核对文本时读取，最多 [`transport::MAX_BODY_BYTES`]。
//! - 目标地址本身无法解析时提示「测试地址无效」，Python 为 500。

pub mod catalogue;
pub mod transport;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use mp_image::address::{Network, is_global, parse_networks};
use mp_image::dns::{Resolver, SystemResolver};
use mp_image::url::Target as Checked;
use mp_torrent::pyurl::{Netloc, urljoin, urlsplit_raw};
use tokio::time::Instant;

use self::catalogue::{DEFAULT_USER_AGENT, Probe, Rule};
use self::transport::{HttpReply, HttpRequest, HttpTransport, Route, Transport};

/// 重定向次数上限。
const MAX_REDIRECTS: usize = 3;
/// 单次请求时限。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 一次测试的总时限。
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

const UNAUTHORIZED: &str = "测试目标发生了未授权跳转";

/// 测试结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// 是否连通
    pub success: bool,
    /// 失败说明，成功时为空
    pub message: String,
    /// 耗时（毫秒）；没有发出请求或被中途拦截时为空
    pub elapsed: Option<u64>,
}

impl Outcome {
    fn rejected(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            elapsed: None,
        }
    }
}

/// 一次测试的网络设置。
#[derive(Clone, Default)]
pub struct NetworkSettings {
    /// 系统代理
    pub proxy: Option<String>,
    /// 进程环境里是否配置了代理
    pub environment_proxy: bool,
    /// 允许重定向到的内网网段
    pub private_ranges: Vec<String>,
}

impl NetworkSettings {
    /// 从部署设置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let set = |name: &str| {
            let value = settings.environment().var(name);
            value.is_some_and(|value| !mp_config::py_strip(value).is_empty())
        };
        Self {
            proxy: mp_http::proxy_from_settings(settings),
            environment_proxy: ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
                .into_iter()
                .any(set),
            private_ranges: settings.image_proxy_allowed_private_ranges.clone(),
        }
    }
}

/// 网络测试服务。
#[derive(Clone)]
pub struct NetworkTest {
    transport: Arc<dyn Transport>,
    resolver: Arc<dyn Resolver>,
    total: Duration,
}

impl std::fmt::Debug for NetworkTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkTest").finish_non_exhaustive()
    }
}

impl Default for NetworkTest {
    fn default() -> Self {
        Self::new(Arc::new(HttpTransport::default()), Arc::new(SystemResolver))
    }
}

impl NetworkTest {
    /// 以传输与域名解析端口创建。
    #[must_use]
    pub fn new(transport: Arc<dyn Transport>, resolver: Arc<dyn Resolver>) -> Self {
        Self {
            transport,
            resolver,
            total: TOTAL_TIMEOUT,
        }
    }

    /// 改变总时限（测试用）。
    #[must_use]
    pub fn with_total_timeout(mut self, total: Duration) -> Self {
        self.total = total;
        self
    }

    /// 测试目录中的一个目标；`target_id` 非空时按编号查找，否则按地址查找。
    pub async fn execute(
        &self,
        rules: &[Rule],
        settings: &NetworkSettings,
        target_id: Option<&str>,
        url: Option<&str>,
    ) -> Outcome {
        let filled = |text: Option<&str>| text.is_some_and(|text| !text.is_empty());
        let rule = if filled(target_id) {
            rules.iter().find(|rule| Some(rule.id) == target_id)
        } else if filled(url) {
            rules.iter().find(|rule| Some(rule.url.as_str()) == url)
        } else {
            None
        };
        let Some(rule) = rule else {
            return Outcome::rejected("测试目标不存在");
        };
        let first = match validate(rule) {
            Ok(first) => first,
            Err(message) => {
                tracing::warn!("网络测试目标 {} 的地址不安全：{message}", rule.id);
                return Outcome::rejected(message);
            }
        };
        let started = Instant::now();
        let session = Session {
            test: self,
            rule,
            settings,
            networks: parse_networks(&settings.private_ranges),
        };
        let result = tokio::time::timeout(self.total, session.run(first)).await;
        let elapsed = u64::try_from(started.elapsed().as_micros().saturating_add(500) / 1000);
        let unreachable = format!("{}无法连接", rule.proxy_name.unwrap_or(rule.name));
        let (success, message) = match result {
            Ok(Ok(Some(reply))) => judge(rule, &reply),
            Ok(Err(message)) => return Outcome::rejected(message),
            Ok(Ok(None)) | Err(_) => (false, unreachable),
        };
        Outcome {
            success,
            message,
            elapsed: elapsed.ok(),
        }
    }
}

/// 核对目标自身的地址。
fn validate(rule: &Rule) -> Result<Checked, String> {
    let expected = match rule.probe {
        Probe::WebSocket => "wss",
        Probe::Get | Probe::Post => "https",
    };
    let invalid = || "测试地址无效".to_owned();
    let parts = urlsplit_raw(&rule.url).map_err(|_| invalid())?;
    if parts.scheme.as_deref() != Some(expected) {
        return Err(format!("测试地址仅支持 {}", expected.to_uppercase()));
    }
    let netloc = parts.netloc.unwrap_or_default();
    if netloc.is_empty() {
        return Err(invalid());
    }
    if has_account(&netloc) {
        return Err("测试地址不支持携带账号信息".to_owned());
    }
    let url = match rule.probe {
        Probe::WebSocket => rule.url.replacen("wss", "https", 1),
        Probe::Get | Probe::Post => rule.url.clone(),
    };
    Checked::parse(&url).ok_or_else(invalid)
}

fn has_account(netloc: &str) -> bool {
    let filled = |text: Option<&str>| text.is_some_and(|text| !text.is_empty());
    filled(Netloc(netloc).username()) || filled(Netloc(netloc).password())
}

/// 重定向目标是否在登记范围内（Python `_is_allowed_redirect`）；通过时返回实际请求的地址。
#[must_use]
pub fn allowed_redirect(url: &str, prefixes: &[String]) -> Option<Checked> {
    let within = |url: &str| prefixes.iter().any(|prefix| matches_prefix(url, prefix));
    let parts = urlsplit_raw(url).ok()?;
    let netloc = parts.netloc.filter(|netloc| !netloc.is_empty())?;
    if parts.scheme.as_deref() != Some("https") || has_account(&netloc) || !within(url) {
        return None;
    }
    // 实际请求按另一套规则解析，规范后的地址同样要在范围内。
    Checked::parse(url).filter(|checked| within(checked.url.as_str()))
}

/// 协议、主机与有效端口相同，且路径在前缀之下。
fn matches_prefix(url: &str, prefix: &str) -> bool {
    let split = |text: &str| {
        let parts = urlsplit_raw(text).ok()?;
        let netloc = parts.netloc.unwrap_or_default();
        let default = if parts.scheme.as_deref() == Some("https") {
            443
        } else {
            80
        };
        let port = Netloc(&netloc).port().ok()?.filter(|port| *port != 0);
        let origin = (
            parts.scheme,
            Netloc(&netloc).hostname().map(|host| host.to_lowercase()),
            port.unwrap_or(default),
        );
        Some((origin, parts.path))
    };
    let (Some((origin, path)), Some((allowed, mut below))) = (split(url), split(prefix)) else {
        return false;
    };
    if origin != allowed {
        return false;
    }
    if below.is_empty() {
        below.push('/');
    }
    if below.ends_with('/') {
        return path.starts_with(&below);
    }
    path == below
        || path
            .strip_prefix(&below)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 透明代理给域名分配的虚拟地址（198.18.0.0/15）。
fn is_mapped(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V4(ip) if ip.octets()[0] == 198 && ip.octets()[1] & 0xfe == 18)
}

/// GitHub 官方主机。
fn is_github(host: &str) -> bool {
    host == "github.com" || host.ends_with(".github.com") || host == "raw.githubusercontent.com"
}

/// 按最终响应判定结果。
fn judge(rule: &Rule, reply: &HttpReply) -> (bool, String) {
    if rule.probe == Probe::WebSocket {
        return (true, String::new());
    }
    let status = reply.status;
    if rule.success.contains(&status) {
        if rule.expected.is_some() && !reply.found {
            let message = rule.invalid_message.unwrap_or("无效响应");
            return (false, message.to_owned());
        }
        return (true, String::new());
    }
    let message = match (rule.proxy_name, status) {
        (Some(name), _) => format!("{name}已失效，错误码：{status}"),
        (None, 401) if rule.url.contains("github") => "Github Token已失效，请检查配置".to_owned(),
        (None, 403 | 429) if rule.url.contains("github") => {
            "触发限流，请配置Github Token".to_owned()
        }
        _ => format!("错误码：{status}"),
    };
    (false, message)
}

struct Session<'a> {
    test: &'a NetworkTest,
    rule: &'a Rule,
    settings: &'a NetworkSettings,
    networks: Vec<Network>,
}

impl Session<'_> {
    /// 逐跳请求，返回最终响应；没有响应时为 `None`，被拦截时为说明。
    async fn run(&self, first: Checked) -> Result<Option<HttpReply>, String> {
        let origin = first.origin();
        let first_host = first.url.host_str().map(str::to_owned);
        let mut resolved = HashMap::new();
        let (mut current, mut post) = (first, self.rule.probe == Probe::Post);
        for hop in 0..=MAX_REDIRECTS {
            let route = match self
                .route(&current, first_host.as_deref(), &mut resolved)
                .await
            {
                Ok(route) => route,
                Err(Blocked::Unresolved) => return Ok(None),
                Err(Blocked::Private) => {
                    tracing::warn!("拦截网络测试重定向：{origin} 跳到了内网地址");
                    return Err(UNAUTHORIZED.to_owned());
                }
            };
            let request = HttpRequest {
                post,
                headers: self.headers(&current),
                url: current.url.clone(),
                route,
                expected: self.rule.expected.map(|text| (text, self.rule.success)),
                timeout: REQUEST_TIMEOUT,
            };
            if self.rule.probe == Probe::WebSocket {
                let connected = self.test.transport.handshake(request).await;
                return Ok(connected.then(HttpReply::default));
            }
            let Some(reply) = self.test.transport.send(request).await else {
                return Ok(None);
            };
            let location = reply.location.as_deref().filter(|text| !text.is_empty());
            let Some(location) =
                location.filter(|_| matches!(reply.status, 301 | 302 | 303 | 307 | 308))
            else {
                return Ok(Some(reply));
            };
            let next = urljoin(&current.text, location)
                .ok()
                .and_then(|next| allowed_redirect(&next, &self.rule.redirects));
            let Some(next) = next else {
                tracing::warn!(
                    "拦截网络测试重定向：{} 跳到了未登记的地址",
                    current.origin()
                );
                return Err(UNAUTHORIZED.to_owned());
            };
            if hop == MAX_REDIRECTS {
                break;
            }
            post = post && !matches!(reply.status, 301..=303);
            current = next;
        }
        Err("测试目标重定向次数过多".to_owned())
    }

    /// 选择线路；直连时解析并核对地址，同一主机只解析一次。
    async fn route(
        &self,
        target: &Checked,
        first: Option<&str>,
        resolved: &mut HashMap<String, Vec<IpAddr>>,
    ) -> Result<Route, Blocked> {
        if self.rule.proxy
            && let Some(proxy) = &self.settings.proxy
        {
            return Ok(Route::Proxy(proxy.clone()));
        }
        if self.settings.environment_proxy {
            return Ok(Route::Environment);
        }
        let host = target.url.host_str().unwrap_or_default();
        let addresses = match (target.literal_ip(), resolved.get(host)) {
            (Some(ip), _) => vec![ip],
            (None, Some(addresses)) => addresses.clone(),
            (None, None) => {
                let addresses = self.test.resolver.resolve(host).await;
                resolved.insert(host.to_owned(), addresses.clone());
                addresses
            }
        };
        if addresses.is_empty() {
            return Err(Blocked::Unresolved);
        }
        let mapped = first
            .and_then(|first| resolved.get(first))
            .is_some_and(|addresses| addresses.iter().all(is_mapped));
        let allowed = |ip: &IpAddr| {
            is_global(*ip)
                || (mapped && is_mapped(ip))
                || self.networks.iter().any(|network| network.contains(*ip))
        };
        if first != Some(host) && !addresses.iter().all(allowed) {
            return Err(Blocked::Private);
        }
        Ok(Route::Direct(addresses))
    }

    fn headers(&self, target: &Checked) -> Vec<(String, String)> {
        if self.rule.headers.is_empty() {
            // 与 Python 的客户端相同，没有专用请求头时带上默认的正文类型。
            let options = mp_http::ClientOptions {
                ua: Some(DEFAULT_USER_AGENT.to_owned()),
                ..mp_http::ClientOptions::default()
            };
            return options.default_headers();
        }
        let github = target.url.host_str().is_some_and(is_github);
        let mut headers = self.rule.headers.clone();
        headers.retain(|(name, _)| github || !name.eq_ignore_ascii_case("authorization"));
        headers
    }
}

enum Blocked {
    Unresolved,
    Private,
}
