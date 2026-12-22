//! 读取 `CookieCloud` 数据并按站点域名整理 Cookie（Python `CookieCloudHelper`）。

use std::path::{Path, PathBuf};

use mp_config::py_strip;
use mp_indexer::pyurl::{QueryMap, combine_url, standardize_base_url};
use mp_site::domain::site_domain;
use mp_site_access::{SiteHttp, SiteRequest, SiteResponse};
use serde_json::{Map, Value};

use crate::crypto::{crypt_key, decrypt_json, parse_text};
use crate::value::{dict, py_str, truthy, type_name};

/// 浏览器扩展自身的标记 Cookie，不写入站点。
const IGNORED_COOKIES: [&str; 2] = [
    "CookieAutoDeleteBrowsingDataCleanup",
    "CookieAutoDeleteCleaningDiscarded",
];

/// 同步用到的部署配置。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CookieCloudSettings {
    /// 远端服务地址（`COOKIECLOUD_HOST`）
    pub host: String,
    /// 用户 KEY（`COOKIECLOUD_KEY`）
    pub key: Option<String>,
    /// 端对端加密密码（`COOKIECLOUD_PASSWORD`）
    pub password: Option<String>,
    /// 是否使用本地服务（`COOKIECLOUD_ENABLE_LOCAL`）
    pub enable_local: bool,
    /// 本地服务的数据目录（`COOKIE_PATH`）
    pub cookie_path: PathBuf,
    /// 不自动新增的站点，逗号分隔（`COOKIECLOUD_BLACKLIST`）
    pub blacklist: Option<String>,
}

impl std::fmt::Debug for CookieCloudSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // KEY 与密码能解开全部站点 Cookie，不进日志。
        f.debug_struct("CookieCloudSettings")
            .field("host", &self.host)
            .field("enable_local", &self.enable_local)
            .field("blacklist", &self.blacklist)
            .finish_non_exhaustive()
    }
}

impl CookieCloudSettings {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            host: settings.cookiecloud_host.clone(),
            key: settings.cookiecloud_key.clone(),
            password: settings.cookiecloud_password.clone(),
            enable_local: settings.cookiecloud_enable_local.unwrap_or(false),
            cookie_path: settings.cookie_path(),
            blacklist: settings.cookiecloud_blacklist.clone(),
        }
    }

    /// 来源与凭据是否完整（Python `_cookiecloud_configured`）；不完整时不登记定时计划。
    #[must_use]
    pub fn configured(&self) -> bool {
        let filled =
            |value: &Option<String>| value.as_deref().is_some_and(|v| !py_strip(v).is_empty());
        filled(&self.key) && filled(&self.password) && (!self.host.is_empty() || self.enable_local)
    }
}

/// 下载结果：域名到 Cookie 请求头（保持首次出现的顺序）与说明。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Download {
    /// Cookie；配置不完整或请求失败时为 `None`，数据为空或无法解密时为空
    pub cookies: Option<Vec<(String, String)>>,
    /// 失败说明；成功时为空
    pub message: String,
}

impl Download {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            cookies: None,
            message: message.into(),
        }
    }

    fn empty(message: impl Into<String>) -> Self {
        Self {
            cookies: Some(Vec::new()),
            message: message.into(),
        }
    }
}

/// 本地密文文件；文件不存在或内容不是对象时为空。
async fn load_local(dir: &Path, uuid: &str) -> Result<Map<String, Value>, String> {
    let path = dir.join(format!("{uuid}.json"));
    let content = match tokio::fs::read(&path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!("本地CookieCloud文件不存在：{}", path.display());
            return Ok(Map::new());
        }
        Err(error) => return Err(error.to_string()),
    };
    let text = String::from_utf8_lossy(&content);
    Ok(match parse_text(text.as_bytes())? {
        Value::Object(map) => map,
        _ => Map::new(),
    })
}

/// `response.json()`：先按 UTF-8 解析正文，编码不符时用已解码的文本。
fn response_json(response: &SiteResponse) -> Result<Value, String> {
    if std::str::from_utf8(&response.content).is_ok() {
        parse_text(&response.content)
    } else {
        parse_text(response.text.as_bytes())
    }
}

/// 按最新配置读取、解密并整理 Cookie。
///
/// # Errors
///
/// 数据结构不符合预期（Python 在这里抛出异常，定时任务记为执行失败）。
pub async fn download(
    settings: &CookieCloudSettings,
    http: &dyn SiteHttp,
) -> Result<Download, String> {
    let server = standardize_base_url(&settings.host);
    let key = py_strip(settings.key.as_deref().unwrap_or_default());
    let password = py_strip(settings.password.as_deref().unwrap_or_default());
    if (server.is_empty() && !settings.enable_local) || key.is_empty() || password.is_empty() {
        return Ok(Download::failed("CookieCloud参数不正确"));
    }
    let payload = if settings.enable_local {
        let payload = load_local(&settings.cookie_path, key).await?;
        if payload.is_empty() {
            return Ok(Download::empty(
                "未从本地CookieCloud服务加载到cookie数据，请检查服务器设置、用户KEY及加密密码是否正确",
            ));
        }
        Value::Object(payload)
    } else {
        let request = SiteRequest {
            url: combine_url(&server, &format!("get/{key}"), &QueryMap::default()),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            follow_redirects: true,
            ..SiteRequest::default()
        };
        // Python 的响应对象在状态码 400 以上时为假，与没有响应同样处理。
        let response = http.send(request).await.ok().filter(|r| r.status < 400);
        let Some(response) = response else {
            return Ok(Download::failed(
                "CookieCloud请求失败，请检查服务器地址、用户KEY及加密密码是否正确",
            ));
        };
        if response.status != 200 {
            return Ok(Download::failed(format!(
                "远程同步CookieCloud失败，错误码：{}",
                response.status
            )));
        }
        match response_json(&response) {
            Ok(payload) if truthy(&payload) => payload,
            Ok(_) => return Ok(Download::empty(format!("未从{server}下载到cookie数据"))),
            Err(error) => {
                return Ok(Download::empty(format!(
                    "从{server}下载cookie数据错误：{error}"
                )));
            }
        }
    };
    let encrypted = match dict(&payload, "get")?.get("encrypted") {
        Some(encrypted) if truthy(encrypted) => encrypted.clone(),
        _ => return Ok(Download::empty("未获取到cookie密文")),
    };
    let passphrase = crypt_key(key, password);
    // 解密与解析是纯计算，载荷可达数十 MB。
    tokio::task::spawn_blocking(move || {
        let decrypted = match &encrypted {
            Value::String(text) => decrypt_json(text, &passphrase),
            other => Err(format!(
                "argument should be a bytes-like object or ASCII string, not '{}'",
                type_name(other)
            )),
        };
        match decrypted {
            Err(error) => Ok(Download::empty(format!("cookie解密失败：{error}"))),
            Ok(result) if !truthy(&result) => Ok(Download::empty("cookie解密为空")),
            Ok(result) => Ok(Download {
                cookies: Some(group_cookies(&result)?),
                message: String::new(),
            }),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 按站点域名归组 Cookie，避免同一站点的子域 Cookie 被拆散；只有 Cloudflare 验证 Cookie 的域名不返回。
///
/// # Errors
///
/// 数据结构不符合预期。
pub fn group_cookies(result: &Value) -> Result<Vec<(String, String)>, String> {
    let contents = match dict(result, "get")?.get("cookie_data") {
        Some(data) if truthy(data) => data,
        _ => result,
    };
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<&Map<String, Value>>> =
        std::collections::HashMap::new();
    for cookies in dict(contents, "items")?.values() {
        let cookies: &[Value] = match cookies {
            Value::Array(items) => items,
            // Python 遍历字典与字符串得到字符串，非空时取字段失败；空的则跳过。
            Value::Object(map) if map.is_empty() => &[],
            Value::String(text) if text.is_empty() => &[],
            Value::Object(_) | Value::String(_) => {
                return Err("'str' object has no attribute 'get'".to_owned());
            }
            other => return Err(format!("'{}' object is not iterable", type_name(other))),
        };
        for cookie in cookies {
            let cookie = dict(cookie, "get")?;
            let domain = match cookie.get("domain") {
                Some(Value::String(domain)) => site_domain(Some(domain)),
                Some(other) if truthy(other) => {
                    return Err(format!(
                        "'{}' object has no attribute 'startswith'",
                        type_name(other)
                    ));
                }
                _ => site_domain(None),
            }
            .map_err(|e| e.to_string())?;
            let group = groups.entry(domain).or_insert_with_key(|domain| {
                order.push(domain.clone());
                Vec::new()
            });
            group.push(cookie);
        }
    }
    let mut out = Vec::new();
    for domain in order {
        let Some(cookies) = groups.remove(&domain) else {
            continue;
        };
        let mut only_cloudflare = true;
        for cookie in &cookies {
            // Python 用下标读取，缺少名称时抛出 `KeyError`。
            if cookie.get("name").ok_or("'name'")? != "cf_clearance" {
                only_cloudflare = false;
                break;
            }
        }
        if only_cloudflare {
            continue;
        }
        let header = cookies
            .iter()
            .filter_map(|cookie| {
                let name = cookie.get("name").filter(|name| truthy(name))?;
                if name.as_str().is_some_and(|n| IGNORED_COOKIES.contains(&n)) {
                    return None;
                }
                let value = cookie.get("value").unwrap_or(&Value::Null);
                Some(format!("{}={}", py_str(name), py_str(value)))
            })
            .collect::<Vec<_>>()
            .join(";");
        out.push((domain, header));
    }
    Ok(out)
}
