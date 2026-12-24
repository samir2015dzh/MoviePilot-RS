//! 用 `FlareSolverr` 打开页面（工单 #70；Python `app/adapters/network/browser.py` 里 `FlareSolverr` 的部分）。
//!
//! 站点开着 `render`（页面上叫「用 `FlareSolverr` 打开」）时经 [`FlareSolverr`] 打开，不看 `BROWSER_EMULATION`。
//! 没有配置 `FLARESOLVERR_URL` 时返回 [`NOT_CONFIGURED`]，不改用普通请求；请求失败时原因写日志，结果为空。
//! 内置浏览器已去掉（#118）：Python 版在 `FlareSolverr` 失败后会改用它。

use std::fmt::Write as _;
use std::sync::Arc;

use mp_config::{ProxyServer, Settings};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use crate::connection::{RenderRequest, SiteBrowser};
use crate::http::{SiteBody, SiteHttp, SiteRequest, usable};
use crate::value::{py_str, truthy};

/// 没有配置地址时的说明。
pub const NOT_CONFIGURED: &str = "没有配置 FlareSolverr，请在「设定 → 站点」填写 FlareSolverr 服务地址，或关闭该站点的「用 FlareSolverr 打开」";

/// 默认超时秒数（调用方没有给出时）。
const DEFAULT_TIMEOUT: u64 = 60;
/// 清理 `FlareSolverr` 会话的超时秒数。
const DESTROY_TIMEOUT: u64 = 10;

/// 用到的部署配置（每次打开页面时读取，支持热更新）。
#[derive(Debug, Clone, Default)]
pub struct SolverSettings {
    /// `FLARESOLVERR_URL`；空文本视为没有配置
    pub url: Option<String>,
    /// 站点启用代理时使用的 `PROXY_SERVER`
    pub proxy: Option<ProxyServer>,
}

impl SolverSettings {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            url: settings
                .flaresolverr_url
                .as_deref()
                .map(mp_config::py_strip)
                .filter(|url| !url.is_empty())
                .map(str::to_owned),
            proxy: settings.proxy_server(),
        }
    }
}

/// 读取当前配置。
pub type SolverSource = Arc<dyn Fn() -> SolverSettings + Send + Sync>;

/// `FlareSolverr` 客户端。克隆共享部件。
#[derive(Clone)]
pub struct FlareSolverr {
    http: Arc<dyn SiteHttp>,
    settings: SolverSource,
}

impl std::fmt::Debug for FlareSolverr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FlareSolverr")
    }
}

/// 代理交给 `FlareSolverr` 的形态：没有账号时只有地址。
fn proxy_json(proxy: &ProxyServer) -> Value {
    let mut object = Map::new();
    object.insert("url".into(), json!(proxy.server));
    for (key, value) in [("username", &proxy.username), ("password", &proxy.password)] {
        if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
            object.insert(key.into(), json!(value));
        }
    }
    Value::Object(object)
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

impl FlareSolverr {
    /// 组合。
    #[must_use]
    pub fn new(http: Arc<dyn SiteHttp>, settings: SolverSource) -> Self {
        Self { http, settings }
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

    /// `__flaresolverr_request`：请求 `FlareSolverr` 并返回 `solution`；失败时记日志并返回 `None`。
    async fn solve(
        &self,
        base: &str,
        url: &str,
        cookies: &str,
        proxy: Option<&ProxyServer>,
        timeout: u64,
    ) -> Option<Value> {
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
                    json!({"cmd": "sessions.create", "session": id, "proxy": proxy_json(proxy)}),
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
        if !cookies.is_empty() {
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

    async fn open(&self, request: RenderRequest) -> Result<Option<String>, String> {
        let settings = (self.settings)();
        let Some(base) = settings.url else {
            return Err(NOT_CONFIGURED.to_owned());
        };
        let timeout = positive(request.timeout);
        let proxy = settings.proxy.filter(|_| request.proxy);
        let this = self.clone();
        // 放进独立任务：调用方中途放弃时，已建立的会话仍会清理。
        let solution = tokio::spawn(async move {
            this.solve(
                &base,
                &request.url,
                &request.cookie,
                proxy.as_ref(),
                timeout,
            )
            .await
        })
        .await
        .ok()
        .flatten();
        Ok(solution
            .as_ref()
            .and_then(|solution| solution.get("response"))
            .and_then(Value::as_str)
            .map(str::to_owned))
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

impl SiteBrowser for FlareSolverr {
    fn render(&self, request: RenderRequest) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(self.open(request))
    }
}
