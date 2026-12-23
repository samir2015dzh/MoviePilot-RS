//! 浏览器仿真（工单 #70；Python `app/adapters/network/browser.py` 的 `PlaywrightHelper`、
//! `app/adapters/network/ocr.py` 与 `app/startup/composition/site.py` 的浏览器、验证码适配器）。
//!
//! [`EmulatedBrowser`] 实现 [`SiteBrowser`]（渲染页面）与 [`SiteLogin`]（登录取 Cookie）：
//! `BROWSER_EMULATION=flaresolverr` 时先请求 `FlareSolverr`，没有结果再用本地浏览器；浏览器在
//! [`mp_sitebridge::browser::BrowserPool`] 的工作进程里运行。验证码图片下载与 OCR 在本进程完成。

use std::fmt::Write as _;
use std::sync::Arc;

use mp_config::Settings;
use mp_sitebridge::browser::{
    BrowserCredentials, BrowserError, BrowserLogin, BrowserPage, BrowserPool, BrowserProxy,
    CaptchaPort, CaptchaRequest,
};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use crate::connection::{RenderRequest, SiteBrowser};
use crate::http::{SiteBody, SiteHttp, SiteRequest, SiteResponse};
use crate::value::{py_str, truthy};

/// 默认超时秒数（调用方没有给出时）。
const DEFAULT_TIMEOUT: u64 = 60;
/// 清理 `FlareSolverr` 会话的超时秒数。
const DESTROY_TIMEOUT: u64 = 10;

/// 浏览器仿真用到的部署配置（每次任务时读取，支持热更新）。
#[derive(Debug, Clone)]
pub struct EmulationSettings {
    /// `BROWSER_EMULATION` 为 `flaresolverr`（忽略大小写；其他取值一律用本地浏览器）
    pub flaresolverr: bool,
    /// `FLARESOLVERR_URL`
    pub flaresolverr_url: Option<String>,
    /// `OCR_HOST`
    pub ocr_host: String,
    /// 站点启用代理时使用的 `PROXY_SERVER`
    pub proxy: Option<BrowserProxy>,
    /// `CLOAKBROWSER_HUMANIZE`
    pub humanize: bool,
    /// `CLOAKBROWSER_HUMAN_PRESET`
    pub human_preset: String,
}

impl EmulationSettings {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            flaresolverr: settings.browser_emulation.to_lowercase() == "flaresolverr",
            flaresolverr_url: settings
                .flaresolverr_url
                .clone()
                .filter(|url| !url.is_empty()),
            ocr_host: settings.ocr_host.clone(),
            proxy: settings.proxy_server().map(|proxy| BrowserProxy {
                server: proxy.server,
                username: proxy.username,
                password: proxy.password,
            }),
            humanize: settings.cloakbrowser_humanize,
            human_preset: settings.cloakbrowser_human_preset.clone(),
        }
    }
}

/// 读取当前仿真配置。
pub type EmulationSource = Arc<dyn Fn() -> EmulationSettings + Send + Sync>;

/// 本地浏览器端口（测试换成替身）。
pub trait BrowserEngine: Send + Sync {
    /// 渲染页面，见 [`BrowserPool::render`]。
    fn render(&self, page: BrowserPage) -> BoxFuture<'_, Result<Option<String>, BrowserError>>;

    /// 登录取 Cookie，见 [`BrowserPool::login`]。
    fn login(
        &self,
        page: BrowserPage,
        credentials: BrowserCredentials,
        captcha: CaptchaPort,
    ) -> BoxFuture<'_, Result<Option<BrowserLogin>, BrowserError>>;
}

impl BrowserEngine for BrowserPool {
    fn render(&self, page: BrowserPage) -> BoxFuture<'_, Result<Option<String>, BrowserError>> {
        Box::pin(async move { Self::render(self, &page).await })
    }

    fn login(
        &self,
        page: BrowserPage,
        credentials: BrowserCredentials,
        captcha: CaptchaPort,
    ) -> BoxFuture<'_, Result<Option<BrowserLogin>, BrowserError>> {
        Box::pin(async move { Self::login(self, &page, &credentials, captcha).await })
    }
}

/// 登录请求。
#[derive(Clone, PartialEq, Eq)]
pub struct LoginRequest {
    /// 站点地址
    pub url: String,
    /// 用户名、密码与二步验证码或密钥
    pub credentials: BrowserCredentials,
    /// 是否使用系统代理
    pub proxy: bool,
    /// 超时秒数
    pub timeout: u64,
    /// 登录页不在站点自己的主机上时不填写账号（自动登录用；手动更新时由所有者自己把关，同 Python）
    pub same_host: bool,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("proxy", &self.proxy)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// 仿真登录端口。
pub trait SiteLogin: Send + Sync {
    /// 登录站点并取回 Cookie；没有得出结论（页面打不开、排队超时等，原因已写日志）时为 `None`。
    fn login(&self, request: LoginRequest) -> BoxFuture<'_, Option<BrowserLogin>>;
}

/// 浏览器仿真接通之前的登录端口：一律说明不可用。
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableLogin;

impl SiteLogin for UnavailableLogin {
    fn login(&self, _request: LoginRequest) -> BoxFuture<'_, Option<BrowserLogin>> {
        Box::pin(async {
            Some(failed(
                "浏览器仿真功能暂不可用，无法自动登录站点".to_owned(),
            ))
        })
    }
}

fn failed(message: String) -> BrowserLogin {
    BrowserLogin {
        cookie: None,
        ua: None,
        message,
    }
}

/// 浏览器仿真。克隆共享部件。
#[derive(Clone)]
pub struct EmulatedBrowser {
    engine: Arc<dyn BrowserEngine>,
    http: Arc<dyn SiteHttp>,
    settings: EmulationSource,
}

impl std::fmt::Debug for EmulatedBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmulatedBrowser")
    }
}

/// 响应可用（Python `requests.Response` 的真值：状态码小于 400）。
fn usable(response: SiteResponse) -> Option<SiteResponse> {
    (response.status < 400).then_some(response)
}

/// 随机会话编号（UUID v4）。
fn session_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        let _ = write!(text, "{byte:02x}");
    }
    Some(text)
}

/// `__fs_cookie_str`：`FlareSolverr` 的 Cookie 列表转成请求头文本。
fn cookie_header(cookies: Option<&Value>) -> String {
    cookies
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|cookie| cookie.get("name").is_some_and(|name| !name.is_null()))
        .map(|cookie| {
            format!(
                "{}={}",
                py_str(&cookie["name"]),
                py_str(cookie.get("value").unwrap_or(&Value::Null))
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

impl EmulatedBrowser {
    /// 组合。
    #[must_use]
    pub fn new(
        engine: Arc<dyn BrowserEngine>,
        http: Arc<dyn SiteHttp>,
        settings: EmulationSource,
    ) -> Self {
        Self {
            engine,
            http,
            settings,
        }
    }

    /// `post_json`：没有响应、状态码不小于 400 或正文不是 JSON 时为 `None`。
    async fn post_json(&self, url: &str, body: Value, timeout: u64) -> Option<Value> {
        let response = self
            .http
            .send(SiteRequest {
                post: true,
                url: url.to_owned(),
                headers: vec![("Content-Type".into(), "application/json".into())],
                timeout: Some(timeout),
                body: SiteBody::Json(body),
                follow_redirects: true,
                ..SiteRequest::default()
            })
            .await
            .ok()
            .and_then(usable)?;
        serde_json::from_slice(&response.content).ok()
    }

    /// 需要时请求 `FlareSolverr`。放进独立任务：调用方中途放弃时，已建立的会话仍会清理。
    async fn solve(
        &self,
        settings: &EmulationSettings,
        url: &str,
        cookies: Option<String>,
        proxy: Option<BrowserProxy>,
        timeout: u64,
    ) -> Option<Value> {
        if !settings.flaresolverr {
            return None;
        }
        let (this, base, url) = (
            self.clone(),
            settings.flaresolverr_url.clone(),
            url.to_owned(),
        );
        tokio::spawn(async move {
            this.flaresolverr(base, &url, cookies.as_deref(), proxy.as_ref(), timeout)
                .await
        })
        .await
        .ok()
        .flatten()
    }

    /// `__flaresolverr_request`：请求 `FlareSolverr` 并返回 `solution`；失败时记日志并返回 `None`。
    async fn flaresolverr(
        &self,
        base: Option<String>,
        url: &str,
        cookies: Option<&str>,
        proxy: Option<&BrowserProxy>,
        timeout: u64,
    ) -> Option<Value> {
        let Some(base) = base else {
            tracing::warn!("未配置 FLARESOLVERR_URL，无法使用 FlareSolverr");
            return None;
        };
        let api = format!("{}/v1", base.trim_end_matches('/'));
        let proxy = proxy.filter(|proxy| !proxy.server.is_empty());
        let mut payload = Map::new();
        payload.insert("cmd".into(), json!("request.get"));
        payload.insert("url".into(), json!(url));
        // 直接在请求里只能给出代理地址，代理需要账号时改用会话。
        let authenticated = proxy.filter(|proxy| {
            [&proxy.username, &proxy.password]
                .into_iter()
                .flatten()
                .any(|value| !value.is_empty())
        });
        let mut session = None;
        if let Some(proxy) = authenticated {
            let id = session_id()?;
            let created = self
                .post_json(
                    &api,
                    json!({"cmd": "sessions.create", "session": id, "proxy": proxy.to_json("url")}),
                    timeout,
                )
                .await;
            payload.insert("session".into(), json!(id));
            session = Some(id);
            if created.as_ref().and_then(|reply| reply.get("status")) != Some(&json!("ok")) {
                tracing::error!(
                    "创建 FlareSolverr 会话失败: {}",
                    created
                        .filter(|reply| truthy(Some(reply)))
                        .map_or_else(|| "无响应".to_owned(), |reply| message_of(&reply))
                );
                self.destroy(&api, session).await;
                return None;
            }
        }
        payload.insert("maxTimeout".into(), json!(timeout.saturating_mul(1000)));
        if let (Some(proxy), None) = (proxy, authenticated) {
            payload.insert("proxy".into(), json!({"url": proxy.server}));
        }
        if let Some(cookies) = cookies.filter(|cookies| !cookies.is_empty()) {
            let cookies: Vec<Value> = mp_http::cookie_parse(cookies)
                .into_iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            payload.insert("cookies".into(), Value::Array(cookies));
        }
        let reply = self.post_json(&api, Value::Object(payload), timeout).await;
        self.destroy(&api, session).await;
        let Some(mut reply) = reply.filter(|reply| truthy(Some(reply))) else {
            tracing::error!("FlareSolverr 返回空响应");
            return None;
        };
        if reply.get("status") != Some(&json!("ok")) {
            tracing::error!("FlareSolverr 调用失败: {}", message_of(&reply));
            return None;
        }
        Some(reply["solution"].take()).filter(|solution| truthy(Some(solution)))
    }

    /// 清理 `FlareSolverr` 会话，失败不影响结果。
    async fn destroy(&self, api: &str, session: Option<String>) {
        if let Some(session) = session {
            self.post_json(
                api,
                json!({"cmd": "sessions.destroy", "session": session}),
                DESTROY_TIMEOUT,
            )
            .await;
        }
    }

    fn page(
        settings: &EmulationSettings,
        url: String,
        proxy: Option<BrowserProxy>,
        timeout: u64,
    ) -> BrowserPage {
        BrowserPage {
            url,
            cookies: None,
            ua: None,
            proxy,
            // 与 Python 版相同：站点页面用有界面模式，容器内由虚拟显示承载。
            headless: false,
            timeout,
            humanize: settings.humanize,
            human_preset: settings.human_preset.clone(),
            same_host: false,
        }
    }

    async fn render_page(&self, request: RenderRequest) -> Result<Option<String>, String> {
        let settings = (self.settings)();
        let timeout = positive(request.timeout);
        let proxy = settings.proxy.clone().filter(|_| request.proxy);
        let cookies = Some(request.cookie.clone());
        if let Some(solution) = self
            .solve(&settings, &request.url, cookies, proxy.clone(), timeout)
            .await
        {
            return Ok(solution
                .get("response")
                .and_then(Value::as_str)
                .map(str::to_owned));
        }
        let page = BrowserPage {
            cookies: Some(request.cookie).filter(|cookie| !cookie.is_empty()),
            ua: Some(request.ua),
            ..Self::page(&settings, request.url, proxy, timeout)
        };
        match self.engine.render(page).await {
            Ok(source) => Ok(source),
            Err(error @ BrowserError::Unavailable(_)) => Err(error.to_string()),
            Err(error) => {
                tracing::error!("获取网页源码失败: {error}");
                Ok(None)
            }
        }
    }

    async fn login_page(&self, request: LoginRequest) -> Option<BrowserLogin> {
        let settings = (self.settings)();
        let timeout = positive(request.timeout);
        let proxy = settings.proxy.clone().filter(|_| request.proxy);
        let mut page = Self::page(&settings, request.url, proxy, timeout);
        page.same_host = request.same_host;
        if let Some(solution) = self
            .solve(&settings, &page.url, None, page.proxy.clone(), timeout)
            .await
        {
            page.cookies =
                Some(cookie_header(solution.get("cookies"))).filter(|cookies| !cookies.is_empty());
            page.ua = solution
                .get("userAgent")
                .and_then(Value::as_str)
                .filter(|ua| !ua.is_empty())
                .map(str::to_owned);
        }
        let captcha = captcha_port(Arc::clone(&self.http), &settings.ocr_host);
        match self.engine.login(page, request.credentials, captcha).await {
            Ok(login) => login,
            Err(error @ BrowserError::Unavailable(_)) => Some(failed(error.to_string())),
            // Python 版的超时异常在填写表单时抛出，由登录流程转成失败文案。
            Err(error @ BrowserError::OperationTimeout { in_login: true }) => {
                tracing::error!("仿真登录失败：{error}");
                Some(failed(format!("仿真登录失败：{error}")))
            }
            Err(error) => {
                tracing::error!("网页操作失败: {error}");
                None
            }
        }
    }
}

fn positive(timeout: u64) -> u64 {
    if timeout == 0 {
        DEFAULT_TIMEOUT
    } else {
        timeout
    }
}

fn message_of(reply: &Value) -> String {
    py_str(reply.get("message").unwrap_or(&Value::Null))
}

/// 验证码识别：下载图片（`_CaptchaHttpAdapter`），交给 OCR 服务（`OcrHelper.get_captcha_text`）。
pub fn captcha_port(http: Arc<dyn SiteHttp>, ocr_host: &str) -> CaptchaPort {
    let ocr = format!("{}/captcha/image", ocr_host.trim_end_matches('/'));
    Arc::new(move |request: CaptchaRequest| {
        let (http, ocr) = (Arc::clone(&http), ocr.clone());
        Box::pin(async move {
            let image = http
                .send(SiteRequest {
                    url: request.url,
                    cookie: Some(request.cookie),
                    ua: Some(request.ua),
                    follow_redirects: true,
                    ..SiteRequest::default()
                })
                .await
                .ok()
                .and_then(usable)
                .map(|response| response.content)
                .filter(|content| !content.is_empty());
            let Some(image) = image else {
                return Ok(String::new());
            };
            let reply = http
                .send(SiteRequest {
                    post: true,
                    url: ocr,
                    headers: vec![("Content-Type".into(), "application/octet-stream".into())],
                    body: SiteBody::Bytes(image),
                    follow_redirects: true,
                    ..SiteRequest::default()
                })
                .await
                .ok()
                .and_then(usable);
            let Some(reply) = reply else {
                return Ok(String::new());
            };
            let reply: Value = serde_json::from_slice(&reply.content)
                .map_err(|_| "验证码识别服务返回的内容不是有效 JSON".to_owned())?;
            Ok(reply
                .get("result")
                .filter(|result| truthy(Some(result)))
                .map(py_str)
                .unwrap_or_default())
        })
    })
}

impl SiteBrowser for EmulatedBrowser {
    fn render(&self, request: RenderRequest) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(self.render_page(request))
    }
}

impl SiteLogin for EmulatedBrowser {
    fn login(&self, request: LoginRequest) -> BoxFuture<'_, Option<BrowserLogin>> {
        Box::pin(self.login_page(request))
    }
}
