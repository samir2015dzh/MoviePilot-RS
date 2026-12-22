//! 换票（Python `_resolve_indirect_download_url`）：解析索引器编码的请求，向站点换取临时下载地址。

use std::sync::LazyLock;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use mp_site::throttle::{SiteRateConfig, site_request_config};
use mp_torrent::pyurl::normalize_http_url;
use mp_torrent::ratelimit::{rate_limit_cooldown, torrent_rate_limit_error};
use mp_torrent::resource::{IndirectDownloadResolver, IndirectError};
use mp_torrent::transport::{BoxFuture, TorrentResponse};
use regex::{Captures, Regex};
use serde_json::{Map, Value};

use crate::http::{
    RedirectPolicy, SiteBody, SiteRequest, SiteResponse, open_get, url_origin_for_log,
};
use crate::module::{DOWNLOAD_PARSER_UNAVAILABLE, SiteAccess};
use crate::value::{py_str, truthy};

static ENCODED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(.*)\](.*)").expect("正则合法"));
static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'，；（）]+"#).expect("正则合法"));
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bBearer\s+[^\s,;]+").expect("正则合法"));
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(token|passkey|api[-_]?key|cookie|password|secret|sign)\s*[:=]\s*[^\s,;]+")
        .expect("正则合法")
});
/// Python `base64.b64decode`：要求填充，不检查尾部多余比特。
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);
const HIDDEN: &str = "[已隐藏]";

fn failed(reason: &str) -> IndirectError {
    IndirectError::Failed(format!("换票失败：{reason}"))
}

/// 字典参数转文本项（`None` 值按 requests 的规则丢弃）。
fn text_items(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(map)) => map
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), py_str(v)))
            .collect(),
        _ => Vec::new(),
    }
}

/// 查询参数：列表值展开为同名多项。
fn query_items(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(Value::Object(map)) = value else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for (key, value) in map {
        match value {
            Value::Null => {}
            Value::Array(values) => {
                items.extend(values.iter().map(|v| (key.clone(), py_str(v))));
            }
            other => items.push((key.clone(), py_str(other))),
        }
    }
    items
}

/// `_redact_indirect_download_error`：去掉凭据回显与完整地址，压成单行并限长。
fn redact(text: &str, params: &Map<String, Value>, cookie: Option<&str>) -> String {
    let mut secrets: Vec<&str> = match params.get("header") {
        Some(Value::Object(headers)) => headers.values().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if let Some(cookie) = cookie.filter(|c| !c.is_empty()) {
        secrets.push(cookie);
        secrets.extend(
            cookie.split(';').map(|part| {
                mp_config::py_strip(part.split_once('=').map_or("", |(_, value)| value))
            }),
        );
    }
    let mut text = text.to_owned();
    for secret in secrets.into_iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret, HIDDEN);
        let bare = secret.strip_prefix("Bearer ").unwrap_or(secret);
        if !bare.is_empty() {
            text = text.replace(bare, HIDDEN);
        }
    }
    let text = HTTP_URL.replace_all(&text, |c: &Captures<'_>| url_origin_for_log(&c[0]));
    let text = BEARER.replace_all(&text, format!("Bearer {HIDDEN}"));
    let text = SECRET.replace_all(&text, format!("${{1}}={HIDDEN}"));
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(500)
        .collect()
}

/// `_indirect_download_failure_reason`：补齐 HTTP 诊断，只摘取错误字段，不回显业务数据。
fn failure_reason(
    response: Option<&SiteResponse>,
    payload: &Value,
    params: &Map<String, Value>,
    cookie: Option<&str>,
    reason: &str,
) -> IndirectError {
    let header_cookie = match params.get("header") {
        Some(Value::Object(headers)) => headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("cookie") && truthy(Some(v))),
        _ => false,
    };
    let cookie_sent =
        header_cookie || (cookie.is_some_and(|c| !c.is_empty()) && truthy(params.get("cookie")));
    let mut details = Vec::new();
    if let Some(response) = response {
        details.push(format!("HTTP {}", response.status));
        let fields: Vec<String> = ["code", "message", "msg", "error"]
            .iter()
            .filter_map(|key| {
                let value = payload.get(*key)?;
                let shown =
                    value.is_string() || value.is_boolean() || value.is_i64() || value.is_u64();
                shown.then(|| format!("{key}={}", py_str(value)))
            })
            .collect();
        let summary = if !fields.is_empty() {
            fields.join("；")
        } else if response.content.is_empty() {
            "空响应".to_owned()
        } else {
            "响应未包含有效下载地址".to_owned()
        };
        details.push(format!("响应摘要：{summary}"));
    } else {
        details.push("未收到响应（连接失败或超时）".to_owned());
    }
    details.push(format!(
        "携带 Cookie：{}",
        if cookie_sent { "是" } else { "否" }
    ));
    failed(&redact(
        &format!("{reason}（{}）", details.join("；")),
        params,
        cookie,
    ))
}

impl SiteAccess {
    async fn resolve_indirect(
        &self,
        enclosure: &str,
        ua: Option<&str>,
        cookie: Option<&str>,
        site_id: Option<i64>,
    ) -> Result<String, IndirectError> {
        let captures = ENCODED
            .captures(enclosure)
            .ok_or_else(|| failed("请求编码无效"))?;
        let (encoded, url) = (&captures[1], captures[2].to_owned());
        if encoded.is_empty() {
            return Ok(url);
        }
        // 编码内容包含认证信息，不能把原始配方放进错误消息。
        let clean: String = encoded
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            .collect();
        let params: Value = BASE64
            .decode(clean)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| failed("无法解析请求编码"))?;
        let Value::Object(params) = params else {
            return Err(failed("请求参数格式无效"));
        };
        let settings = self.settings();
        let ua = settings.site_ua(ua);
        let get = params.get("method").and_then(Value::as_str) == Some("get");
        let mut headers = text_items(params.get("header"));
        // 自定义请求头不能让独立传入的 UA 失效；显式 User-Agent 头优先。
        if (get || matches!(params.get("header"), Some(Value::Object(_))))
            && let Some(ua) = &ua
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        {
            headers.push(("User-Agent".into(), ua.clone()));
        }
        let site = match site_request_config(&self.deps.pool, &url, site_id).await {
            Ok(site) => site,
            Err(error) => {
                tracing::warn!("读取站点流控配置失败：{error}");
                return Err(failed("读取站点流控配置失败"));
            }
        };
        self.wait_for_site(&site)
            .await
            .map_err(IndirectError::RateLimited)?;
        let request = SiteRequest {
            url,
            headers,
            cookie: cookie
                .filter(|_| truthy(params.get("cookie")))
                .map(str::to_owned),
            ua,
            proxy: settings.proxy.filter(|_| truthy(params.get("proxy"))),
            params: query_items(params.get("params")),
            ..SiteRequest::default()
        };
        let response = if get {
            open_get(self.http(), request, RedirectPolicy::Download).await
        } else {
            self.http()
                .send(SiteRequest {
                    post: true,
                    body: match params.get("json") {
                        Some(json) if !json.is_null() => SiteBody::Json(json.clone()),
                        _ => SiteBody::Empty,
                    },
                    follow_redirects: params
                        .get("allow_redirects")
                        .is_none_or(|v| truthy(Some(v))),
                    ..request
                })
                .await
                .ok()
        };
        self.indirect_response(response.as_ref(), &params, &site, cookie)
    }

    /// `_indirect_download_response`：解释换票响应；明确的限流进入站点共享冷却。
    fn indirect_response(
        &self,
        response: Option<&SiteResponse>,
        params: &Map<String, Value>,
        site: &SiteRateConfig,
        cookie: Option<&str>,
    ) -> Result<String, IndirectError> {
        let payload: Value = response
            .and_then(|r| serde_json::from_slice(&r.content).ok())
            .unwrap_or(Value::Null);
        let reject = |reason: &str| failure_reason(response, &payload, params, cookie, reason);
        let limited = |reason: String| {
            self.defer_site(site, &reason);
            IndirectError::RateLimited(reason)
        };
        let url = self
            .parse_torrent_download_response(
                params,
                response.map(|r| r.status),
                &payload,
                response.map(|r| r.text.as_str()),
            )
            .map_err(|reason| {
                if rate_limit_cooldown(Some(&reason)).is_some() {
                    limited(reason)
                } else {
                    reject(&reason)
                }
            })?;
        if truthy(params.get("protocol")) && url.is_none() {
            return Err(reject(DOWNLOAD_PARSER_UNAVAILABLE));
        }
        let raw = response.map(|r| TorrentResponse {
            status: r.status,
            headers: r.headers.clone(),
            content: r.content.clone(),
            text: r.text.clone(),
            reason: r.reason.clone(),
        });
        if let Some(reason) = torrent_rate_limit_error(raw.as_ref()) {
            return Err(limited(reason));
        }
        let Some(url) = url else {
            return Err(reject("接口未返回有效下载地址"));
        };
        if url.starts_with("magnet:") {
            return Ok(url);
        }
        normalize_http_url(&url).ok_or_else(|| reject("接口未返回有效下载地址"))
    }
}

impl IndirectDownloadResolver for SiteAccess {
    fn resolve<'a>(
        &'a self,
        enclosure: &'a str,
        ua: Option<&'a str>,
        cookie: Option<&'a str>,
        site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<String, IndirectError>> {
        Box::pin(self.resolve_indirect(enclosure, ua, cookie, site_id))
    }
}
