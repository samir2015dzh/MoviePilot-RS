//! 个人 MCP API 密钥：Python `app/application/security/mcpkey.py` 的校验部分与
//! `app/api/dependencies/mcpkey.py` 的来源校验、限流。
//!
//! 密钥格式 `mpm_<uuid>.<43 位 base64url>`，库里只存整串的 SHA-256 十六进制摘要；
//! 归属用户以 `notification_identity`（32 位小写十六进制）绑定，账号停用或身份重置后密钥随之失效。
//! 密钥的创建、列出与吊销见 [`crate::mcpkeys`]。

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

use ring::digest;
use serde_json::{Map, Value};

use crate::permissions::{WEB_PERMISSION_CATEGORIES, normalize_web_permissions};

/// 个人密钥前缀。
pub const MCP_API_KEY_PREFIX: &str = "mpm_";
/// 操作白名单最多的条目数。
pub const MCP_API_KEY_OPERATIONS_LIMIT: usize = 200;
/// `last_used_at` 最短刷新间隔（秒）。
pub const MCP_API_KEY_LAST_USED_TOUCH_INTERVAL: f64 = 60.0;
/// 单把密钥滑动窗口内的请求上限。
pub const MCP_API_KEY_RATE_LIMIT_REQUESTS: usize = 120;
/// 限流窗口（秒）。
pub const MCP_API_KEY_RATE_LIMIT_WINDOW_SECONDS: f64 = 60.0;
/// 限流器最多跟踪的密钥数。
pub const MCP_API_KEY_RATE_LIMIT_MAX_KEYS: usize = 4096;
/// MCP 响应统一附带的缓存头。
pub const MCP_KEY_CACHE_HEADERS: [(&str, &str); 3] = [
    ("Cache-Control", "no-store, private"),
    ("Pragma", "no-cache"),
    ("Vary", "Authorization, X-API-KEY"),
];

/// 是否是个人密钥（以 `mpm_` 开头）。
#[must_use]
pub fn is_personal_mcp_key(credential: Option<&str>) -> bool {
    credential.is_some_and(|c| c.starts_with(MCP_API_KEY_PREFIX))
}

/// 密钥摘要（整串 UTF-8 的 SHA-256 十六进制）。
#[must_use]
pub fn secret_digest(token: &str) -> String {
    hex(digest::digest(&digest::SHA256, token.as_bytes()).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    crate::lax::hex(bytes)
}

/// 校验密钥格式（`mpm_([0-9a-f-]{36})\.([A-Za-z0-9_-]{43})\Z`）并返回规范化的 UUID 字符串。
#[must_use]
pub fn parse_key_id(token: &str) -> Option<String> {
    let rest = token.strip_prefix(MCP_API_KEY_PREFIX)?;
    let (id, secret) = rest.split_at_checked(36)?;
    let secret = secret.strip_prefix('.')?;
    if !id
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
        || secret.len() != 43
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    // Python `UUID(hex)`：去掉连字符后必须恰好 32 位十六进制。
    let compact: String = id.chars().filter(|c| *c != '-').collect();
    if compact.len() != 32 {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}-{}",
        &compact[..8],
        &compact[8..12],
        &compact[12..16],
        &compact[16..20],
        &compact[20..]
    ))
}

/// 归属标识是否合法（`[0-9a-f]{32}\Z`）。
#[must_use]
pub fn is_valid_owner(owner: &str) -> bool {
    owner.len() == 32
        && owner
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 归一化作用域：只保留网页权限分类，按固定顺序输出；没有任何条目时 `None`（不限制）。
///
/// 只写了 Rust 版不认识的分类（如官方版的 `discovery`）时为空列表，表示什么都不允许：当成不限制会放大密钥的权限。
#[must_use]
pub fn normalize_scopes(raw: Option<&[String]>) -> Option<Vec<&'static str>> {
    let raw = raw?;
    let selected: Vec<&'static str> = WEB_PERMISSION_CATEGORIES
        .into_iter()
        .filter(|category| raw.iter().any(|item| item == category))
        .collect();
    let limited = raw.iter().any(|item| !mp_config::py_strip(item).is_empty());
    (!selected.is_empty() || limited).then_some(selected)
}

/// 数据库里逗号分隔的作用域（各项去首尾空白）。
#[must_use]
pub fn split_scopes(raw: Option<&str>) -> Option<Vec<String>> {
    raw.map(|text| text.split(',').map(|part| part.trim().to_owned()).collect())
}

fn valid_operation(candidate: &str) -> bool {
    // [a-z][a-z0-9_]*(?:\.[a-z0-9_]+)*(?:\.\*)?\Z
    let body = candidate.strip_suffix(".*").unwrap_or(candidate);
    let mut segments = body.split('.');
    let Some(first) = segments.next() else {
        return false;
    };
    let mut chars = first.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    chars.all(word) && segments.all(|s| !s.is_empty() && s.chars().all(word))
}

/// 归一化操作白名单（Python `normalize_mcp_key_operations`）：去空白、转小写、去重、排序；没有条目时为 `None`，格式非法或
/// 超过 [`MCP_API_KEY_OPERATIONS_LIMIT`] 项时返回提示。
pub fn normalize_operations(raw: Option<&[String]>) -> Result<Option<Vec<String>>, String> {
    let mut selected = std::collections::BTreeSet::new();
    for item in raw.unwrap_or_default() {
        let candidate = mp_config::py_strip(item).to_lowercase();
        if candidate.is_empty() {
            continue;
        }
        if !valid_operation(&candidate) {
            let shown: String = candidate.chars().take(64).collect();
            return Err(format!("操作白名单条目格式无效：{shown}"));
        }
        selected.insert(candidate);
    }
    if selected.len() > MCP_API_KEY_OPERATIONS_LIMIT {
        return Err(format!("操作白名单最多 {MCP_API_KEY_OPERATIONS_LIMIT} 项"));
    }
    Ok((!selected.is_empty()).then(|| selected.into_iter().collect()))
}

/// 归一化数据库里保存的操作白名单（Python `_stored_operations`）：格式非法时收紧为 `invalid.*`。
#[must_use]
pub fn stored_operations(raw: Option<&str>) -> Option<Vec<String>> {
    let items: Vec<String> = raw?.split(',').map(str::to_owned).collect();
    normalize_operations(Some(&items)).unwrap_or_else(|_| Some(vec!["invalid.*".to_owned()]))
}

/// 操作白名单是否放行（`None`/空表示不限制；`xxx.*` 前缀匹配）。
#[must_use]
pub fn allows_operation(operations: Option<&[String]>, operation_id: &str) -> bool {
    let Some(operations) = operations.filter(|o| !o.is_empty()) else {
        return true;
    };
    operations.iter().any(|entry| {
        entry == operation_id
            || entry
                .strip_suffix('*')
                .is_some_and(|prefix| entry.ends_with(".*") && operation_id.starts_with(prefix))
    })
}

/// 密钥实际生效的权限（Python `effective_mcp_permissions`），返回 `(是否按超级管理员处理, 权限)`。
#[must_use]
pub fn effective_mcp_permissions(
    user_is_superuser: bool,
    user_permissions: Option<&Value>,
    read_only: bool,
    scopes: Option<&[String]>,
) -> (bool, Map<String, Value>) {
    let normalized_user = normalize_web_permissions(user_permissions);
    let normalized_scopes = normalize_scopes(scopes);
    if !read_only && normalized_scopes.is_none() {
        return (user_is_superuser, normalized_user);
    }
    let mut result = Map::new();
    for category in WEB_PERMISSION_CATEGORIES {
        let user_has =
            user_is_superuser || normalized_user.get(category) == Some(&Value::Bool(true));
        let key_allows = normalized_scopes
            .as_ref()
            .is_none_or(|scopes| scopes.contains(&category));
        result.insert(category.to_owned(), Value::Bool(user_has && key_allows));
    }
    let features = if user_is_superuser {
        Value::Object(Map::new())
    } else {
        normalized_user["features"].clone()
    };
    result.insert("features".to_owned(), features);
    (false, result)
}

// ---------------------------------------------------------------------------
// 限流
// ---------------------------------------------------------------------------

type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

#[derive(Default)]
struct Buckets {
    order: VecDeque<String>,
    buckets: HashMap<String, VecDeque<f64>>,
}

/// 按密钥的滑动窗口限流（Python `McpKeyRateLimiter`，进程内）。
pub struct McpKeyRateLimiter {
    max_requests: usize,
    window_seconds: f64,
    max_keys: usize,
    clock: Clock,
    state: Mutex<Buckets>,
}

impl std::fmt::Debug for McpKeyRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpKeyRateLimiter")
            .field("max_requests", &self.max_requests)
            .field("window_seconds", &self.window_seconds)
            .finish_non_exhaustive()
    }
}

impl Default for McpKeyRateLimiter {
    fn default() -> Self {
        let start = Instant::now();
        Self::new(
            MCP_API_KEY_RATE_LIMIT_REQUESTS,
            MCP_API_KEY_RATE_LIMIT_WINDOW_SECONDS,
            MCP_API_KEY_RATE_LIMIT_MAX_KEYS,
            move || start.elapsed().as_secs_f64(),
        )
    }
}

impl McpKeyRateLimiter {
    /// 指定参数与单调时钟（秒）构造；参数下限与 Python 相同。
    pub fn new(
        max_requests: usize,
        window_seconds: f64,
        max_keys: usize,
        clock: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            max_requests: max_requests.max(1),
            window_seconds: window_seconds.max(1.0),
            max_keys: max_keys.max(16),
            clock: Box::new(clock),
            state: Mutex::new(Buckets::default()),
        }
    }

    /// 记录一次请求；超限时返回需等待的秒数。
    pub fn check(&self, key_id: &str) -> Option<u64> {
        let now = (self.clock)();
        let cutoff = now - self.window_seconds;
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = &mut *guard;
        if !state.buckets.contains_key(key_id) {
            if state.buckets.len() >= self.max_keys
                && let Some(oldest) = state.order.pop_front()
            {
                state.buckets.remove(&oldest);
            }
            state.order.push_back(key_id.to_owned());
            state.buckets.insert(key_id.to_owned(), VecDeque::new());
        }
        let bucket = state.buckets.get_mut(key_id)?;
        while bucket.front().is_some_and(|t| *t <= cutoff) {
            bucket.pop_front();
        }
        if bucket.len() >= self.max_requests {
            let first = bucket.front().copied().unwrap_or(now);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let retry = (self.window_seconds - (now - first)).ceil().max(1.0) as u64;
            return Some(retry);
        }
        bucket.push_back(now);
        None
    }
}

// ---------------------------------------------------------------------------
// 来源校验
// ---------------------------------------------------------------------------

/// `(scheme, host, port)`。
pub type OriginTuple = (String, String, u16);

/// Python `_normalize_origin_tuple`：只接受不带路径、查询、片段、用户信息的 http(s) 来源。
#[must_use]
pub fn normalize_origin(raw: &str) -> Option<OriginTuple> {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (netloc, tail) = rest.split_at(end);
    let (path, after_path) = tail.split_at(tail.find(['?', '#']).unwrap_or(tail.len()));
    if !(path.is_empty() || path == "/") {
        return None;
    }
    let (query, fragment) = match after_path.split_once('#') {
        Some((q, f)) => (q, f),
        None => (after_path, ""),
    };
    if query.len() > 1 || !fragment.is_empty() {
        return None;
    }
    if netloc.contains('[') != netloc.contains(']') {
        return None;
    }
    let (userinfo, hostinfo) = match netloc.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, netloc),
    };
    if let Some(userinfo) = userinfo {
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        if !user.is_empty() || !password.is_empty() {
            return None;
        }
    }
    let (host, port) = match hostinfo.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match hostinfo.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostinfo, None),
        },
    };
    if host.is_empty() {
        return None;
    }
    let port = match port.filter(|p| !p.is_empty()) {
        Some(p) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            p.parse::<u16>().ok()?
        }
        None if scheme == "https" => 443,
        None => 80,
    };
    Some((scheme, host.to_lowercase(), port))
}

const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// 请求方信息（用于推导服务端自身来源）。
#[derive(Debug, Clone, Default)]
pub struct RequestOrigin<'a> {
    /// `Origin` 请求头。
    pub origin: Option<&'a str>,
    /// `X-Forwarded-Proto`。
    pub forwarded_proto: Option<&'a str>,
    /// `X-Forwarded-Host`。
    pub forwarded_host: Option<&'a str>,
    /// `Host`。
    pub host: Option<&'a str>,
    /// 请求 URL 的协议（无反代时为 `http`）。
    pub url_scheme: &'a str,
    /// 请求 URL 的 netloc（`Host` 缺失时的兜底）。
    pub url_netloc: &'a str,
}

fn first_segment(value: Option<&str>) -> &str {
    value.unwrap_or("").split(',').next().unwrap_or("").trim()
}

/// Python `validate_mcp_origin`：没有 `Origin` 时放行；否则必须等于服务端自身来源或 `APP_DOMAIN`，
/// 两端都是回环地址时放行。
#[must_use]
pub fn validate_mcp_origin(request: &RequestOrigin<'_>, app_domain: &str) -> bool {
    let raw_origin = request.origin.unwrap_or("").trim();
    if raw_origin.is_empty() {
        return true;
    }
    let Some(origin) = normalize_origin(raw_origin) else {
        return false;
    };
    let forwarded = first_segment(request.forwarded_proto).to_lowercase();
    let scheme = if forwarded == "http" || forwarded == "https" {
        forwarded
    } else if request.url_scheme.is_empty() {
        "http".to_owned()
    } else {
        request.url_scheme.to_lowercase()
    };
    let mut raw_host = first_segment(
        request
            .forwarded_host
            .filter(|h| !h.is_empty())
            .or(request.host),
    );
    if raw_host.is_empty() {
        raw_host = request.url_netloc;
    }
    if !raw_host.is_empty()
        && let Some(own) = normalize_origin(&format!("{scheme}://{raw_host}"))
    {
        if LOOPBACK_HOSTS.contains(&own.1.as_str()) && LOOPBACK_HOSTS.contains(&origin.1.as_str()) {
            return true;
        }
        if own == origin {
            return true;
        }
    }
    let app_domain = app_domain.trim();
    !app_domain.is_empty() && normalize_origin(app_domain).is_some_and(|app| app == origin)
}

// ---------------------------------------------------------------------------
// 认证错误
// ---------------------------------------------------------------------------

/// 个人密钥认证失败（Python `McpKeyAccessError`），均为 401。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum McpKeyError {
    /// 格式不对。
    #[error("个人 MCP API 密钥格式无效")]
    Format,
    /// 不存在或摘要不符。
    #[error("个人 MCP API 密钥无效或已吊销")]
    Invalid,
    /// 已过期。
    #[error("个人 MCP API 密钥已过期")]
    Expired,
    /// 用户停用或归属变化。
    #[error("个人 MCP API 密钥已失效，请检查账号状态或重新生成")]
    Inactive,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// 只有官方版新增分类的密钥不能变成不受限制。
    #[test]
    fn unknown_scopes_never_widen_a_key() {
        let scopes = |items: &[&str]| {
            let items: Vec<String> = items.iter().map(|item| (*item).to_owned()).collect();
            normalize_scopes(Some(&items))
        };
        assert_eq!(scopes(&["discovery", "agent"]), Some(Vec::new()));
        assert_eq!(scopes(&["agent", "search"]), Some(vec!["search"]));
        assert_eq!(scopes(&["", " "]), None);
        assert_eq!(normalize_scopes(None), None);
        let limited = ["discovery".to_owned()];
        let permissions = json!({"search": true, "subscribe": true, "manage": true});
        let (admin, granted) =
            effective_mcp_permissions(true, Some(&permissions), false, Some(&limited));
        assert!(!admin);
        for category in WEB_PERMISSION_CATEGORIES {
            assert_eq!(granted[category], Value::Bool(false), "{category}");
        }
    }
}
