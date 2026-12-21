//! [`crate::HostServices`] 的现成组件：按 Python 属性名读 [`mp_config::Settings`]，用
//! [`mp_http::HttpClient`] 发送替身准备好的请求。

use std::path::Path;
use std::time::{Duration, Instant};

use mp_config::Settings;
use mp_http::{
    Body, ClientOptions, ErrorKind, HttpClient, HttpError, Method, ProxyInput, RequestOptions,
    Verify, convert_proxies,
};
use serde_json::{Map, Value};

use crate::host::{HostError, HostErrorKind, HttpRequest, HttpResponse};

fn path_value(path: &Path) -> Value {
    Value::String(path.to_string_lossy().into_owned())
}

/// 按 Python `settings` 的属性名取值：字段（`AUTH_SITE`、认证参数等）与扩展会读的派生属性
/// （`VERSION_FLAG`、`RESOURCE_VERSION_FLAG`、`USER_AGENT`、`PROXY`、几个路径）。
///
/// `app_version` 是带前缀的发布版本（如 `v3.3.0`），用于 `USER_AGENT`。没有的名称返回 `None`。
#[must_use]
pub fn settings_value(settings: &Settings, app_version: &str, name: &str) -> Option<Value> {
    let derived = match name {
        "VERSION_FLAG" => Value::String(settings.version_flag().to_owned()),
        "RESOURCE_VERSION_FLAG" => Value::String(settings.resource_version_flag().to_owned()),
        "USER_AGENT" => Value::String(settings.user_agent(app_version)),
        "PROXY" => settings.proxy().map_or(Value::Null, |proxy| {
            let mut object = Map::new();
            object.insert("http".into(), Value::String(proxy.http));
            object.insert("https".into(), Value::String(proxy.https));
            Value::Object(object)
        }),
        "ROOT_PATH" => path_value(&settings.root_path()),
        "CONFIG_PATH" => path_value(&settings.config_path()),
        "TEMP_PATH" => path_value(&settings.temp_path()),
        "CACHE_PATH" => path_value(&settings.cache_path()),
        _ => return settings.values().get(name).map(|value| value.to_json()),
    };
    Some(derived)
}

fn proxy_of(value: &Value) -> Option<String> {
    match value {
        Value::String(url) => convert_proxies(ProxyInput::Url(url)),
        Value::Object(map) => convert_proxies(ProxyInput::Map {
            http: map.get("http").and_then(Value::as_str),
            https: map.get("https").and_then(Value::as_str),
        }),
        _ => None,
    }
}

fn verify_of(value: &Value) -> Verify {
    match value {
        Value::Bool(true) => Verify::System,
        Value::String(path) if !path.is_empty() => Verify::CaFile(path.into()),
        _ => Verify::Disabled,
    }
}

fn host_error(error: &HttpError) -> HostError {
    let kind = match error {
        HttpError::InvalidHeader { .. } => HostErrorKind::InvalidHeader,
        HttpError::InvalidUrl(_) => HostErrorKind::InvalidUrl,
        _ => match error.kind() {
            ErrorKind::Timeout => HostErrorKind::Timeout,
            ErrorKind::Connect | ErrorKind::Protocol => HostErrorKind::Connect,
            ErrorKind::Other => HostErrorKind::Other,
        },
    };
    HostError::new(kind, error.to_string())
}

/// 用 `mp-http` 发送替身准备好的请求：请求头整体替换客户端默认头，代理与证书按 `requests` 参数换算；
/// 未指定代理时不读环境变量（与扩展传入 `proxies=None` 时 Python 宿主的效果一致）。
///
/// # Errors
///
/// 地址、请求头不合法或传输失败时返回对应类别的 [`HostError`]。
pub async fn send_with_mp_http(request: HttpRequest) -> Result<HttpResponse, HostError> {
    let method = Method::from_bytes(request.method.as_bytes())
        .map_err(|e| HostError::new(HostErrorKind::Other, format!("HTTP 方法无效：{e}")))?;
    let client = HttpClient::new(ClientOptions {
        proxy: proxy_of(&request.proxies),
        timeout: request.timeout.filter(|t| !t.is_zero()),
        verify: verify_of(&request.verify),
        follow_redirects: request.allow_redirects,
        trust_env: false,
        ..ClientOptions::default()
    });
    let started = Instant::now();
    let response = client
        .request(
            method,
            &request.url,
            RequestOptions {
                headers: Some(request.headers),
                body: request.body.map_or(Body::Empty, Body::Bytes),
                follow_redirects: Some(request.allow_redirects),
                timeout: request.timeout.filter(|t| !t.is_zero()),
                ..RequestOptions::default()
            },
        )
        .await
        .map_err(|e| host_error(&e))?;
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    Ok(HttpResponse {
        status: status.as_u16(),
        reason: status.canonical_reason().unwrap_or_default().to_owned(),
        url: response.url().to_string(),
        headers,
        body: response.bytes().to_vec(),
        elapsed: started.elapsed().max(Duration::from_millis(0)),
    })
}
