//! 各 API 型爬虫共用的请求上下文、响应解析与下载配方。

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_core::pyjson;
use mp_meta::identity::MediaType;
use mp_torrent::ratelimit::rate_limit_cooldown;
use serde_json::{Map, Value};

use crate::adapter::{AdapterSearch, SearchFailure};
use crate::http::{HttpError, SiteRequest, SiteResponse};
use crate::module::SiteAccess;
use crate::value::{int, text, text_or_empty, truthy};

/// 站点接口返回的正文不是 JSON（Python 抛出 `JSONDecodeError`）。
pub(crate) const INVALID_JSON: &str = "站点响应不是有效 JSON";
/// 站点接口返回的 JSON 结构与约定不符（Python 抛出 `AttributeError`、`TypeError`）。
pub(crate) const INVALID_STRUCTURE: &str = "站点响应结构无效";

/// 由站点配置与部署配置得到的请求上下文。
#[derive(Debug, Clone)]
pub(crate) struct ApiContext {
    /// 站点或通用 User-Agent；都没有时为空
    pub ua: String,
    /// 站点启用代理时的代理地址
    pub proxy: Option<String>,
    /// 站点是否启用代理
    pub use_proxy: bool,
    /// 超时秒数
    pub timeout: u64,
}

impl ApiContext {
    pub(crate) fn new(access: &SiteAccess, site: &Value, default_timeout: u64) -> Self {
        let settings = access.settings();
        let use_proxy = truthy(site.get("proxy"));
        Self {
            ua: settings
                .site_ua(text(site, "ua").as_deref())
                .unwrap_or_default(),
            proxy: settings.proxy.filter(|_| use_proxy),
            use_proxy,
            timeout: int(site.get("timeout"))
                .and_then(|t| u64::try_from(t).ok())
                .filter(|t| *t > 0)
                .unwrap_or(default_timeout),
        }
    }

    /// 带请求头、代理与超时的请求；不跟随重定向，也不带 Cookie。
    pub(crate) fn request(&self, url: String, headers: &[(&str, &str)]) -> SiteRequest {
        SiteRequest {
            url,
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            proxy: self.proxy.clone(),
            timeout: Some(self.timeout),
            ..SiteRequest::default()
        }
    }
}

/// 发送请求；没有响应（包括地址无效）时为 `None`。
pub(crate) async fn send(access: &SiteAccess, request: SiteRequest) -> Option<SiteResponse> {
    match access.http().send(request).await {
        Ok(response) => Some(response),
        Err(HttpError::NoResponse | HttpError::Invalid) => None,
    }
}

/// 解析 JSON 正文；不是 JSON 时为 `None`。
pub(crate) fn json_or_none(response: &SiteResponse) -> Option<Value> {
    serde_json::from_slice(&response.content).ok()
}

/// 解析 JSON 正文，不是 JSON 时作为搜索异常。
pub(crate) fn json(response: &SiteResponse) -> Result<Value, SearchFailure> {
    json_or_none(response).ok_or_else(|| SearchFailure {
        kind: "JSONDecodeError".into(),
        message: INVALID_JSON.into(),
        ..SearchFailure::default()
    })
}

/// 解析 JSON 对象。
pub(crate) fn json_object(response: &SiteResponse) -> Result<Map<String, Value>, SearchFailure> {
    match json(response)? {
        Value::Object(map) => Ok(map),
        _ => Err(invalid_structure()),
    }
}

/// 响应结构与约定不符。
pub(crate) fn invalid_structure() -> SearchFailure {
    SearchFailure {
        kind: "AttributeError".into(),
        message: INVALID_STRUCTURE.into(),
        ..SearchFailure::default()
    }
}

/// 只报告失败、没有说明的搜索结果（原因已写日志）。
pub(crate) fn failed() -> AdapterSearch {
    AdapterSearch {
        is_error: true,
        ..AdapterSearch::default()
    }
}

/// 带说明的失败结果。
pub(crate) fn failed_with(detail: impl Into<String>) -> AdapterSearch {
    AdapterSearch {
        error_detail: Some(detail.into()),
        ..failed()
    }
}

/// 成功结果。
pub(crate) fn found(torrents: Vec<Map<String, Value>>) -> AdapterSearch {
    AdapterSearch {
        torrents,
        ..AdapterSearch::default()
    }
}

/// 是否为明确的限流说明。
pub(crate) fn is_rate_limited(message: &str) -> bool {
    rate_limit_cooldown(Some(message)).is_some()
}

/// 站点根地址等文本配置：去掉末尾斜杠，为空时取默认值。
pub(crate) fn base_url(site: &Value, key: &str, default: &str) -> String {
    let value = text_or_empty(site.get(key));
    if value.is_empty() { default } else { &value }
        .trim_end_matches('/')
        .to_owned()
}

/// 媒体类型的中文取值；未知为“未知”。
pub(crate) const fn media_label(mtype: Option<MediaType>) -> &'static str {
    match mtype {
        Some(mtype) => mtype.as_str(),
        None => MediaType::Unknown.as_str(),
    }
}

/// 下载时才换票的配方：`[base64(json.dumps(config))]url`。
pub(crate) fn recipe(config: &Value, url: &str) -> String {
    format!("[{}]{url}", STANDARD.encode(pyjson::dumps_default(config)))
}

/// 错误说明合并空白、隐藏密钥并截到 300 个字符。
pub(crate) fn error_text(message: &str, apikey: &str) -> String {
    let message = hide(message, apikey);
    let joined = message.split_whitespace().collect::<Vec<_>>().join(" ");
    pyjson::truncate_chars(&joined, 300).to_owned()
}

/// 隐藏说明里回显的密钥。
pub(crate) fn hide(message: &str, apikey: &str) -> String {
    if apikey.is_empty() {
        message.to_owned()
    } else {
        message.replace(apikey, "[已隐藏]")
    }
}

/// 字段原值；缺失为 `null`（Python `dict.get`）。
pub(crate) fn field(item: &Map<String, Value>, name: &str) -> Value {
    item.get(name).cloned().unwrap_or(Value::Null)
}

/// 由键值对组成种子记录。
pub(crate) fn torrent<const N: usize>(fields: [(&str, Value); N]) -> Map<String, Value> {
    fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}
