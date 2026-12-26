//! 站点连接测试（Python `SiteChain.test` 与 `IndexerModule.test_site`）。

use std::time::Instant;

use mp_site::{SiteRecord, domain, repository};
use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use crate::adapter::{
    canonical_parser, connection_settings, domain_parser, is_connection_protocol,
};
use crate::http::{RedirectPolicy, SiteRequest, open_get};
use crate::module::SiteAccess;
use crate::page;
use crate::value::{text_or_empty, truthy};

/// 默认超时（站点没有配置时）。
const DEFAULT_TIMEOUT: u64 = 60;

/// 用 `FlareSolverr` 打开页面的请求。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderRequest {
    /// 页面地址
    pub url: String,
    /// Cookie
    pub cookie: String,
    /// User-Agent
    pub ua: String,
    /// 是否使用系统代理
    pub proxy: bool,
    /// 超时秒数
    pub timeout: u64,
}

/// 打开页面的端口（[`crate::FlareSolverr`] 实现），站点开着 `render` 时用它。
pub trait SiteBrowser: Send + Sync {
    /// 打开页面并返回源码；打不开时为 `Ok(None)`，没有配置时为 `Err(说明)`。
    fn render(&self, request: RenderRequest) -> BoxFuture<'_, Result<Option<String>, String>>;
}

/// 没有接入 `FlareSolverr` 时的端口：一律说明没有配置。
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableBrowser;

impl SiteBrowser for UnavailableBrowser {
    fn render(&self, _request: RenderRequest) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async { Err(crate::flaresolverr::NOT_CONFIGURED.to_owned()) })
    }
}

/// 一次连接检测的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteProbe {
    /// 是否连通
    pub success: bool,
    /// 说明
    pub message: String,
    /// 是否真的核对了 Cookie 登录态；只核对 API Key 或 Token 时为 `false`
    pub cookie_verified: bool,
}

impl SiteAccess {
    /// `test_site`：域名绑定优先，其次资源声明的协议与解析器；不需要专站检测时为 `None`。
    ///
    /// # Errors
    ///
    /// 检测过程的异常文本。
    pub async fn test_adapter(&self, site: &Value) -> Result<Option<(bool, String)>, String> {
        let probe = self.probe_adapter(site).await?;
        Ok(probe.map(|probe| (probe.success, probe.message)))
    }

    async fn probe_adapter(&self, site: &Value) -> Result<Option<SiteProbe>, String> {
        let address = [site.get("domain"), site.get("url")]
            .into_iter()
            .find(|v| truthy(*v))
            .flatten()
            .and_then(Value::as_str);
        let key = domain::site_domain(address).map_err(|e| e.to_string())?;
        let names = match domain_parser(&key) {
            Some(parser) => vec![parser.to_owned()],
            None => vec![
                text_or_empty(site.get("schema")),
                text_or_empty(site.get("parser")),
            ],
        };
        for name in names {
            let name = canonical_parser(&name);
            if let Some(adapter) = self.deps.adapters.get(name) {
                let mut current = site.clone();
                if let (Some((setting, value)), Some(map)) =
                    (connection_settings(&key), current.as_object_mut())
                {
                    map.insert(setting.to_owned(), value);
                }
                if let Some(test) = adapter.test_connection(self, &current) {
                    let (success, message) = test.await?;
                    return Ok(Some(SiteProbe {
                        success,
                        message,
                        cookie_verified: adapter.verifies_cookie(self, &current),
                    }));
                }
            }
            if is_connection_protocol(name) {
                return Ok(Some(SiteProbe {
                    success: false,
                    message: "站点适配器未提供连接检测能力".to_owned(),
                    cookie_verified: false,
                }));
            }
        }
        Ok(None)
    }

    /// `SiteChain.test(url)`：测试站点连通性与登录状态，并记录站点统计。
    ///
    /// # Errors
    ///
    /// 站点表读取失败。
    pub async fn test_site(&self, url: &str) -> mp_site::SiteResult<(bool, String)> {
        let probe = self.probe_site(url).await?;
        Ok((probe.success, probe.message))
    }

    /// 与 [`Self::test_site`] 相同，另说明是否核对了 Cookie。
    ///
    /// # Errors
    ///
    /// 站点表读取失败。
    pub async fn probe_site(&self, url: &str) -> mp_site::SiteResult<SiteProbe> {
        let failed = |message: String| SiteProbe {
            success: false,
            message,
            cookie_verified: false,
        };
        let key = domain::site_domain(Some(url))?;
        let site = {
            let mut conn = self.deps.pool.acquire().await?;
            repository::get_by_domain(&mut conn, &key).await?
        };
        let Some(site) = site else {
            return Ok(failed(format!("站点【{url}】不存在")));
        };
        let started = Instant::now();
        match self.test_record(&key, &site).await {
            Ok(probe) => {
                let seconds = i64::try_from(started.elapsed().as_secs()).unwrap_or(i64::MAX);
                self.record_statistic(&key, probe.success, seconds).await;
                Ok(probe)
            }
            // 检测没有得出站点结论，不计入站点统计。
            Err(message) => Ok(failed(format!("{message}！"))),
        }
    }

    async fn test_record(&self, key: &str, site: &SiteRecord) -> Result<SiteProbe, String> {
        let indexer = self
            .sites()?
            .indexer(key)
            .await
            .map_err(|e| format!("站点资源不可用：{e}"))?;
        let login_path = text_or_empty(indexer.get("login_path"));
        let url = site.url.clone();
        let mut merged = match indexer {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        if let Value::Object(fields) = site.to_schema() {
            merged.extend(fields);
        }
        merged.insert("domain".into(), url.clone().into());
        if let Some(result) = self.probe_adapter(&Value::Object(merged)).await? {
            return Ok(result);
        }
        let url = page::resolve_page_url(&url, &login_path).map_err(|e| e.to_string())?;
        let (success, message) = self.test_page(site, url).await?;
        Ok(SiteProbe {
            success,
            message,
            cookie_verified: site.public.unwrap_or(0) == 0,
        })
    }

    /// 通用检测：网页可达，非公开站点还要已登录。
    async fn test_page(&self, site: &SiteRecord, url: String) -> Result<(bool, String), String> {
        let settings = self.settings();
        let ua = settings.site_ua(site.ua.as_deref()).unwrap_or_default();
        if !page::is_valid_http_header_value(&ua) {
            tracing::warn!(
                "站点【{}】请求头 User-Agent 包含非法字符，无法发起连通性测试",
                site.name
            );
            return Ok((
                false,
                "站点浏览器标识(UA)包含非法字符，请检查配置！".to_owned(),
            ));
        }
        let on = |flag: Option<i64>| flag.is_some_and(|v| v != 0);
        let public = on(site.public);
        let proxy = on(site.proxy);
        let timeout = site
            .timeout
            .and_then(|t| u64::try_from(t).ok())
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_TIMEOUT);
        let cookie = site.cookie.clone().unwrap_or_default();
        let fail = |message: String| Ok((false, message));
        if on(site.render) {
            let source = self
                .deps
                .browser
                .render(RenderRequest {
                    url,
                    cookie,
                    ua,
                    proxy,
                    timeout,
                })
                .await?
                .unwrap_or_default();
            if source.is_empty() {
                return fail("无法打开网站！".to_owned());
            }
            if !public && !page::is_logged_in(&source) {
                return fail(
                    if page::under_challenge(&source) {
                        "无法通过Cloudflare！"
                    } else {
                        "登录失败，Cookie已失效！"
                    }
                    .to_owned(),
                );
            }
            return Ok((true, "连接成功".to_owned()));
        }
        let response = open_get(
            self.http(),
            SiteRequest {
                url,
                cookie: Some(cookie),
                ua: Some(ua),
                proxy: settings.proxy.filter(|_| proxy),
                timeout: Some(timeout),
                ..SiteRequest::default()
            },
            RedirectPolicy::Page,
        )
        .await;
        let Some(response) = response else {
            return fail("无法打开网站！".to_owned());
        };
        let error = format!("错误：{} {}！", response.status, response.reason);
        if !matches!(response.status, 200 | 403 | 500) {
            return fail(error);
        }
        if !public && !page::is_logged_in(&response.text) {
            if page::under_challenge(&response.text) {
                return fail(
                    "站点被Cloudflare防护，请打开站点的「用 FlareSolverr 打开」！".to_owned(),
                );
            }
            if response.status == 200 {
                return fail("Cookie已失效！".to_owned());
            }
            return fail(error);
        }
        if response.status != 200 {
            return fail(error);
        }
        Ok((true, "连接成功".to_owned()))
    }
}
