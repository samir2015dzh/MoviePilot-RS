//! 访问站点：把站点资源里的一项变成请求，Cookie 只发往站点自己的地址。

use mp_http::decode::decode_html;
use mp_resource::fetch::mask_url_credentials;
use mp_site_access::connection::RenderRequest;
use mp_site_access::http::{RedirectPolicy, open_get_at, open_post};
use mp_site_access::module::rate_config;
use mp_site_access::{SiteAccess, SiteBody, SiteRequest, SiteResponse};
use mp_torrent::pyurl::{Netloc, urlsplit_raw};
use serde_json::Value;

use crate::evidence::is_challenge_page;

/// 站点没有配置超时时，打开页面最多等的秒数。
const PAGE_TIMEOUT: u64 = 60;
/// 专用签到取页面时的缺省超时。
pub(crate) const SHORT_TIMEOUT: u64 = 20;
/// 短于这个长度的值不当作凭据替换，免得把普通文字换掉。
const SHORTEST_SECRET: usize = 6;

/// 一个站点：已合并所有者的 Cookie、UA 与网络设置。没有实现 `Debug`，免得凭据进日志。
#[derive(Clone)]
pub(crate) struct Site {
    /// 站点资源里的原样内容，专站连接检测用。
    pub(crate) raw: Value,
    pub(crate) id: Value,
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) cookie: String,
    pub(crate) ua: String,
    pub(crate) proxy: bool,
    pub(crate) render: bool,
    pub(crate) timeout: Option<u64>,
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// 地址里的主机名：小写，去掉 `www.` 与末尾的点；取不出来时为空。
pub(crate) fn host_of(address: &str) -> String {
    let address = mp_config::py_strip(address);
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = urlsplit_raw(&format!("//{rest}"))
        .ok()
        .and_then(|url| Netloc(&url.netloc.unwrap_or_default()).hostname())
        .unwrap_or_default();
    let host = host.trim_end_matches('.');
    host.strip_prefix("www.").unwrap_or(host).to_owned()
}

/// 打开一个页面的结果。
pub(crate) enum Visit {
    /// 没有应答。
    Unreachable,
    /// 应答是人机验证页或拦截页。
    Blocked,
    /// 状态码不是 200。
    Status(u16),
    /// 没有去访问：站点要用 `FlareSolverr` 打开却没有配置，或要求暂停访问。
    Refused(String),
    /// 页面；`away` 为真说明途中被带到了别的地址，Cookie 没有带过去。空页面也在这里。
    Page { html: String, away: bool },
}

impl Site {
    /// 从站点资源的一项或站点表的一行得到；UA 按“站点、通用配置、默认值”取。
    pub(crate) fn new(raw: Value, access: &SiteAccess) -> Self {
        let text = |key: &str| {
            let value = raw[key].as_str().unwrap_or_default();
            value.to_owned()
        };
        let ua = access.settings().site_ua(raw["ua"].as_str());
        let timeout = raw["timeout"].as_u64().filter(|timeout| *timeout > 0);
        Self {
            id: raw["id"].clone(),
            name: text("name"),
            url: text("url"),
            cookie: mp_config::py_strip(raw["cookie"].as_str().unwrap_or_default()).to_owned(),
            ua: ua.unwrap_or_default(),
            proxy: truthy(&raw["proxy"]),
            render: truthy(&raw["render"]),
            timeout,
            raw,
        }
    }

    /// 站点主键。
    pub(crate) fn number(&self) -> Option<i64> {
        self.id.as_i64()
    }

    /// 带上 Cookie 与 UA 的请求。
    pub(crate) fn request(&self, access: &SiteAccess, url: &str, timeout: u64) -> SiteRequest {
        SiteRequest {
            url: url.to_owned(),
            cookie: Some(self.cookie.clone()).filter(|cookie| !cookie.is_empty()),
            ua: Some(self.ua.clone()).filter(|ua| !ua.is_empty()),
            proxy: access.settings().proxy.filter(|_| self.proxy),
            timeout: Some(timeout),
            ..SiteRequest::default()
        }
    }

    /// 用 `FlareSolverr` 打开页面；打不开时为空文本，没有配置时是原因。
    async fn render(&self, access: &SiteAccess, url: &str) -> Result<String, String> {
        let request = RenderRequest {
            url: url.to_owned(),
            cookie: self.cookie.clone(),
            ua: self.ua.clone(),
            proxy: self.proxy,
            timeout: self.timeout.unwrap_or(PAGE_TIMEOUT),
        };
        let page = access.browser().render(request).await;
        page.map(Option::unwrap_or_default)
    }

    /// 打开一个页面，按站点设置决定用不用 `FlareSolverr`。
    pub(crate) async fn visit(&self, access: &SiteAccess, url: &str) -> Visit {
        let rate = rate_config(&self.raw);
        if let Err(reason) = access.pace(&rate).await {
            return Visit::Refused(reason);
        }
        if self.render {
            return match self.render(access, url).await {
                Ok(html) => Visit::Page { html, away: false },
                Err(reason) => Visit::Refused(reason),
            };
        }
        let request = self.request(access, url, self.timeout.unwrap_or(PAGE_TIMEOUT));
        let landed = open_get_at(access.http(), request, RedirectPolicy::Page).await;
        let Some((response, away)) = landed else {
            return Visit::Unreachable;
        };
        if let Some(reason) = access.throttled(&rate, &response) {
            return Visit::Refused(reason);
        }
        if is_challenge_page(&response.text) {
            Visit::Blocked
        } else if response.status != 200 {
            Visit::Status(response.status)
        } else {
            Visit::Page {
                html: response.text,
                away,
            }
        }
    }

    /// 专用签到取页面（原 `get_page_source`）：只认 200，取不到时为空文本。
    pub(crate) async fn source(&self, access: &SiteAccess, url: &str, render: bool) -> String {
        // 提交表单不等额度：它接着刚打开的页面，等久了验证码会过期。
        let rate = rate_config(&self.raw);
        if let Err(reason) = access.pace(&rate).await {
            tracing::error!("{} 打不开页面：{reason}", self.name);
            return String::new();
        }
        if render {
            return match self.render(access, url).await {
                Ok(html) => html,
                Err(reason) => {
                    tracing::error!("{} 打不开页面：{reason}", self.name);
                    String::new()
                }
            };
        }
        let mut request = self.request(access, url, self.timeout.unwrap_or(SHORT_TIMEOUT));
        // Cookie 原样放进请求头，不拆开重排。
        let (cookie, ua) = (request.cookie.take(), request.ua.take());
        let named = [("User-Agent", ua), ("Cookie", cookie)];
        request.headers = named
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?)))
            .collect();
        let landed = open_get_at(access.http(), request, RedirectPolicy::Page).await;
        if let Some((page, _)) = &landed
            && let Some(reason) = access.throttled(&rate, page)
        {
            tracing::error!("{} 打不开页面：{reason}", self.name);
        }
        match landed {
            Some((page, false)) if page.status == 200 => {
                let kind = page.header("content-type");
                decode_html(&page.content, kind, access.settings().detect)
            }
            _ => String::new(),
        }
    }

    /// 提交表单，只发一次。
    pub(crate) async fn submit(
        &self,
        access: &SiteAccess,
        mut request: SiteRequest,
        form: &[(&str, &str)],
    ) -> Option<SiteResponse> {
        let form = form.iter();
        request.body = SiteBody::Form(
            form.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        );
        open_post(access.http(), request, RedirectPolicy::Page).await
    }

    /// 去掉文字里的凭据：站点的 Cookie、密钥，以及地址里的敏感参数。
    pub(crate) fn clean(&self, text: &str) -> String {
        let mut secrets: Vec<&str> = ["cookie", "apikey", "token", "rss"]
            .iter()
            .filter_map(|key| self.raw[*key].as_str())
            .map(mp_config::py_strip)
            .collect();
        let values = self
            .cookie
            .split(';')
            .filter_map(|item| item.split_once('='));
        secrets.extend(values.map(|(_, value)| mp_config::py_strip(value)));
        secrets.retain(|secret| secret.len() >= SHORTEST_SECRET);
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        let hidden = secrets.into_iter().fold(text.to_owned(), |text, secret| {
            text.replace(secret, "[已隐藏]")
        });
        mask_url_credentials(&hidden)
    }
}
