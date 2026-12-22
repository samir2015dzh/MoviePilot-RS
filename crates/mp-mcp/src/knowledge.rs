//! 中心知识的检索与补读（Python `app/agent/tools/impl/knowledge.py`、`app/application/knowledge.py`、
//! `app/adapters/external/knowledge.py`）。
//!
//! 只向配置的服务地址发送协议字段，不带 Cookie、令牌或用户身份；返回的内容当作不可信参考资料，逐项校验、限长并脱敏。中心签发的
//! 引用不交给调用方，换成短时有效的本地引用。

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use regex::Regex;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};

use crate::evidence;
use crate::host::Host;
use crate::input::{Field, Kind, TEXT};
use crate::{py, sanitize};

/// 检索工具名。
pub const SEARCH: &str = "knowledge_search";
/// 补读工具名。
pub const READ: &str = "knowledge_read";
/// 响应体的字节上限。
pub const MAX_RESPONSE_BYTES: usize = 96 * 1024;

const REFERENCE_TTL: Duration = Duration::from_mins(10);
const REFERENCE_LIMIT: usize = 512;
const QUERY_TIMEOUT: Duration = Duration::from_secs(23);
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(7500);
const ATTEMPTS: usize = 3;
const HIDDEN: &str = "[临时引用已隐藏]";

pub(crate) const SEARCH_FIELDS: &[Field] = &[
    Field::required("query", Kind::Text(1, 300)),
    Field::optional("domain", Kind::Choice(&["mp", "pt"])),
    Field::optional("site", Kind::Text(0, 253)),
    Field::defaulted(
        "purpose",
        Kind::Choice(&["usage", "troubleshooting", "development"]),
    ),
];
pub(crate) const READ_FIELDS: &[Field] = &[Field::required("reference", TEXT)];

/// 资料服务的当前配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeConfig {
    /// 是否启用（`MCP_KNOWLEDGE_ENABLE`）
    pub enabled: bool,
    /// 服务地址（`MP_SERVER_HOST`）
    pub origin: String,
}

/// 资料服务的响应。
#[derive(Debug, Clone, Default)]
pub struct KnowledgeReply {
    /// HTTP 状态码
    pub status: u16,
    /// `Content-Type`
    pub content_type: String,
    /// 响应体
    pub body: Vec<u8>,
}

/// 只拦截已知的高风险形态，不保证识别任意秘密。
#[must_use]
pub fn contains_secret(query: &str, site: &str) -> bool {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"mpk_[A-Za-z0-9_-]{43}|ke_[A-Za-z0-9_-]{43}|(?:sk-|ghp_)[A-Za-z0-9_-]{20,}|",
            r"-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----|",
            r"(?i:cookie\s*:\s*\S+|authorization\s*:\s*\S+|",
            r#"(?:passkey|password|api_key|access_token|token)["']?\s*[:=]\s*["']?[A-Za-z0-9_%+/-]{8,})"#
        ))
        .expect("固定的正则")
    });
    PATTERN.is_match(&format!("{query}\n{site}"))
}

/// 是否是本地引用的写法。
#[must_use]
pub fn is_reference(text: &str) -> bool {
    text.strip_prefix("ref_").is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// 只接受不含凭据、路径与查询的 HTTPS 源，返回去掉末尾斜线的地址。
#[must_use]
pub fn valid_origin(value: &str) -> Option<String> {
    let refused = |char: char| {
        char.is_whitespace() || mp_config::is_py_space(char) || char < ' ' || "?#\\@".contains(char)
    };
    if value.is_empty() || value.chars().count() > 512 || value.contains(refused) {
        return None;
    }
    let (scheme, rest) = value.split_once("://")?;
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => {
            if !port.is_empty() && port.parse::<u16>().is_err() {
                return None;
            }
            host
        }
        _ => authority,
    };
    if !scheme.eq_ignore_ascii_case("https") || host.is_empty() || authority.contains('/') {
        return None;
    }
    Some(value.trim_end_matches('/').to_owned())
}

/// 当前可用的服务地址；停用或地址无效时为 `None`。
#[must_use]
pub fn active(config: &KnowledgeConfig) -> Option<String> {
    config
        .enabled
        .then(|| valid_origin(&config.origin))
        .flatten()
}

struct Reference {
    local: String,
    center: String,
    expires: Instant,
}

/// 进程内的本地引用表：按有效期与数量淘汰。
#[derive(Default)]
pub struct Knowledge {
    references: Mutex<Vec<Reference>>,
}

impl std::fmt::Debug for Knowledge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Knowledge")
    }
}

fn status(status: &str) -> String {
    py::dumps(&json!({"status": status}))
}

fn hide(text: &str) -> String {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:mpk_[A-Za-z0-9_-]{43}|ke_[A-Za-z0-9_-]{43})").expect("固定的正则")
    });
    PATTERN.replace_all(text, HIDDEN).into_owned()
}

fn new_reference() -> String {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机数不可用");
    format!("ref_{}", mp_auth::lax::hex(&bytes))
}

/// 稳定版本号；开发版或未知时为 `null`。
fn stable_version(version: &str) -> Value {
    let version = version.strip_prefix('v').unwrap_or(version);
    let parts: Vec<&str> = version.split('.').collect();
    let numeric = |part: &&str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if parts.len() == 3 && parts.iter().all(numeric) {
        version.into()
    } else {
        Value::Null
    }
}

/// 查询结果：校验过的响应，或失败状态。
type Outcome = Result<Map<String, Value>, &'static str>;

fn failure(status: u16) -> &'static str {
    match status {
        401 => "unauthorized",
        403 => "forbidden",
        410 => "reference_expired",
        413 | 415 | 422 => "invalid_request",
        429 => "rate_limited",
        _ => "unavailable",
    }
}

/// 发送请求并校验响应；传输失败最多再试两次。
async fn post(host: &dyn Host, origin: &str, path: &str, request: &Value) -> Outcome {
    let url = format!("{origin}/knowledge/v1/agent/{path}");
    let mut reply = None;
    for _ in 0..ATTEMPTS {
        let attempt = host.knowledge_post(url.clone(), request.clone(), ATTEMPT_TIMEOUT);
        if let Ok(Ok(received)) = tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
            reply = Some(received);
            break;
        }
    }
    let reply = reply.ok_or("unavailable")?;
    if reply.body.len() > MAX_RESPONSE_BYTES {
        return Err("invalid_response");
    }
    if reply.status != 200 {
        return Err(failure(reply.status));
    }
    let content_type = reply.content_type.split(';').next().unwrap_or_default();
    if !content_type.eq_ignore_ascii_case("application/json") {
        return Err("invalid_response");
    }
    let body: Value = serde_json::from_slice(&reply.body).map_err(|_| "invalid_response")?;
    evidence::validate(&body, request).ok_or("invalid_response")
}

/// 前后核对配置，停用或换了地址时丢弃迟到的响应。
async fn query(host: &dyn Host, path: &str, request: &Value) -> Outcome {
    let origin = active(&host.knowledge_config()).ok_or("disabled")?;
    let result = tokio::time::timeout(QUERY_TIMEOUT, post(host, &origin, path, request))
        .await
        .unwrap_or(Err("timeout"));
    if active(&host.knowledge_config()) != Some(origin) {
        return Err("configuration_changed");
    }
    result
}

impl Knowledge {
    fn publish(&self, mapping: Vec<(String, String)>) {
        let now = Instant::now();
        let mut entries = self
            .references
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.retain(|entry| entry.expires > now);
        let excess = (entries.len() + mapping.len()).saturating_sub(REFERENCE_LIMIT);
        let excess = excess.min(entries.len());
        entries.drain(..excess);
        entries.extend(mapping.into_iter().map(|(local, center)| Reference {
            local,
            center,
            expires: now + REFERENCE_TTL,
        }));
    }

    fn resolve(&self, local: &str) -> Option<String> {
        let now = Instant::now();
        let entries = self
            .references
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries
            .iter()
            .find(|entry| entry.local == local && entry.expires > now)
            .map(|entry| entry.center.clone())
    }

    /// 执行 `knowledge_search`；参数已校验。
    pub async fn search(&self, host: &dyn Host, arguments: &Map<String, Value>) -> String {
        let get = |key: &str| arguments.get(key).cloned().unwrap_or_default();
        let query_text = get("query");
        let query_text = mp_config::py_strip(query_text.as_str().unwrap_or_default());
        let site = get("site");
        // 去掉空白后为空、或站点写成空串，都不符合协议。
        if query_text.is_empty() || site == "" {
            return status("invalid_request");
        }
        let request = json!({
            "protocol_version": 1,
            "query": query_text,
            "product": "moviepilot",
            "product_version": stable_version(&host.version()),
            "domain": get("domain"),
            "site": site,
            "purpose": arguments.get("purpose").cloned().unwrap_or_else(|| "usage".into()),
            "limit": 3,
        });
        match query(host, "search", &request).await {
            Err(failed) => status(failed),
            Ok(response) => {
                let mut mapping = Vec::new();
                let payload = project(response, |center| {
                    let local = new_reference();
                    mapping.push((local.clone(), center));
                    local
                });
                self.publish(mapping);
                payload
            }
        }
    }

    /// 执行 `knowledge_read`；`reference` 是检索返回的本地引用。
    pub async fn read(&self, host: &dyn Host, reference: &str) -> String {
        let Some(center) = self.resolve(reference) else {
            return status("reference_expired");
        };
        let request = json!({"protocol_version": 1, "evidence_id": center});
        match query(host, "read", &request).await {
            Err(failed) => status(failed),
            Ok(response) => project(response, |_| reference.to_owned()),
        }
    }
}

/// 只保留调用方需要的字段，并把中心引用换成本地引用。
fn project(mut response: Map<String, Value>, mut local: impl FnMut(String) -> String) -> String {
    let mut payload = Map::new();
    for key in [
        "status",
        "notices",
        "retention",
        "content_trust",
        "reference_seconds",
        "evidence",
    ] {
        if let Some(value) = response.shift_remove(key) {
            payload.insert(key.to_owned(), value);
        }
    }
    if let Some(Value::Array(items)) = payload.get_mut("evidence") {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["document_id", "source_url", "source_commit", "site_id"] {
                item.shift_remove(key);
            }
            if let Some(Value::String(id)) = item.get_mut("evidence_id") {
                *id = local(std::mem::take(id));
            }
            if let Some(Value::String(excerpt)) = item.get_mut("excerpt") {
                *excerpt = hide(excerpt);
            }
        }
    }
    hide(&py::dumps(&sanitize::sanitize(&Value::Object(payload))))
}
