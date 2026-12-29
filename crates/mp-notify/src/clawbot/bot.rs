//! 微信 `ClawBot` 渠道客户端（Python `wechatclawbot.py` 的 `WechatClawBot`）。
//!
//! 登录状态（令牌、账号、同步游标、二维码、已知目标、回复上下文令牌）以 JSON 存在
//! [`StateStore`] 中，键为 `__wechatclawbot_state_{md5(identity)[:12]}__`，与 Python
//! `FileCache` 的键一致。后台轮询线程不在本 crate 中启动（见 crate 文档“延后事项”），
//! 宿主可循环调用 [`WechatClawBot::poll_once`]。

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use md5::{Digest, Md5};
use mp_http::{Method, Verify};
use serde_json::{Value, json};

use crate::cards::{MediaCard, TorrentCard};
use crate::clawbot::ilink::{self, DEFAULT_BASE_URL, ILinkClient, PollOutcome};
use crate::clawbot::mime;
use crate::http::{self, Payload, Transport};
use crate::image;
use crate::py::{self, JsonMap};
use crate::runtime::NotifyEnv;
use crate::telegram::client::MessageForwarder;

/// 二维码有效期（秒）。
pub const QRCODE_TTL_SECONDS: i64 = 240;
/// 近期活跃目标的判定窗口（秒）。
pub const ACTIVE_TARGET_TTL_SECONDS: i64 = 24 * 60 * 60;
/// 单段文本最大字节数。
pub const MAX_TEXT_BYTES: usize = 3000;

/// 登录状态存储（Python `FileCache`）。
pub trait StateStore: Send + Sync {
    /// 读取。
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    /// 写入。
    fn set(&self, key: &str, value: &[u8]);
    /// 删除。
    fn delete(&self, key: &str);
    /// 是否存在。
    fn exists(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

/// 进程内状态存储（不持久化；持久化由宿主实现 [`StateStore`]）。
#[derive(Debug, Clone, Default)]
pub struct MemoryStateStore(Arc<Mutex<HashMap<String, Vec<u8>>>>);

impl MemoryStateStore {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Vec<u8>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl StateStore for MemoryStateStore {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.lock().get(key).cloned()
    }

    fn set(&self, key: &str, value: &[u8]) {
        self.lock().insert(key.to_owned(), value.to_vec());
    }

    fn delete(&self, key: &str) {
        self.lock().remove(key);
    }

    fn exists(&self, key: &str) -> bool {
        self.lock().contains_key(key)
    }
}

/// `_build_cache_key`。
#[must_use]
pub fn cache_key(identity: &str) -> String {
    let identity = if identity.is_empty() {
        "wechatclawbot"
    } else {
        identity
    };
    let digest = Md5::digest(identity.as_bytes());
    let hex = crate::py::hex_lower(&digest);
    format!("__wechatclawbot_state_{}__", &hex[..12])
}

/// `_split_content`：按 UTF-8 字节切块（逐行累加，超长行按字符边界硬切），丢弃空块。
#[must_use]
pub fn split_content(content: &str, max_bytes: usize) -> Vec<String> {
    crate::wechat::app::split_content(content, max_bytes)
        .into_iter()
        .filter(|c| !c.is_empty())
        .collect()
}

/// `_compose_text`：标题、正文（连续空行合并一次）、`查看详情：{link}` 以空行连接。
#[must_use]
pub fn compose_text(title: Option<&str>, text: Option<&str>, link: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        parts.push(py::strip(title).to_owned());
    }
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        parts.push(text.replace("\n\n", "\n"));
    }
    if let Some(link) = link.filter(|l| !l.is_empty()) {
        parts.push(format!("查看详情：{link}"));
    }
    let parts: Vec<String> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    py::strip(&parts.join("\n\n")).to_owned()
}

/// `_guess_mime_type`：先按文件名，再按 PNG/JPEG/GIF 文件头。
#[must_use]
pub fn guess_mime_type(file_name: &str, bytes: &[u8]) -> String {
    if let Some(mime) = mime::guess_type(file_name) {
        return mime.to_owned();
    }
    crate::fsio::guess_image_mime(bytes, "application/octet-stream").to_owned()
}

/// `_guess_binary_mime`：常见图片、音频与 ZIP 文件头。
#[must_use]
pub fn guess_binary_mime(content: &[u8], default: &str) -> String {
    if content.is_empty() {
        return default.to_owned();
    }
    let image = crate::fsio::guess_image_mime(content, "");
    if !image.is_empty() {
        return image.to_owned();
    }
    let mime = if content.starts_with(b"#!AMR") {
        "audio/amr"
    } else if content.starts_with(b"OggS") {
        "audio/ogg"
    } else if content.starts_with(b"ID3") {
        "audio/mpeg"
    } else if content.starts_with(b"RIFF")
        && content[..content.len().min(16)]
            .windows(4)
            .any(|w| w == b"WAVE")
    {
        "audio/wav"
    } else if content.starts_with(b"PK\x03\x04") {
        "application/zip"
    } else {
        default
    };
    mime.to_owned()
}

/// `_decode_ref_payload`：解析 `wxclaw://{kind}/...` 引用。
#[must_use]
pub fn decode_ref_payload(reference: &str, kind: &str) -> Option<JsonMap> {
    let prefix = format!("wxclaw://{kind}/");
    let encoded = reference.strip_prefix(&prefix)?;
    let padding = "=".repeat((4 - encoded.len() % 4) % 4);
    let decoded = py::urlsafe_b64decode(format!("{encoded}{padding}").as_bytes()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    match http::json_loads(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn is_hex32(value: &[u8]) -> bool {
    value.len() == 32 && value.iter().all(u8::is_ascii_hexdigit)
}

fn from_hex(value: &[u8]) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    for (i, pair) in value.chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(pair).ok()?;
        *out.get_mut(i)? = u8::from_str_radix(text, 16).ok()?;
    }
    Some(out)
}

/// `_decode_aes_key`：32 位十六进制、Base64 的 16 字节原始密钥或 Base64 的十六进制密钥。
#[must_use]
pub fn decode_aes_key(aeskey: &Value) -> Option<[u8; 16]> {
    if !py::truthy(aeskey) {
        return None;
    }
    let value = py::strip(&py::py_str(aeskey)).to_owned();
    if value.is_empty() {
        return None;
    }
    if is_hex32(value.as_bytes()) {
        return from_hex(value.as_bytes());
    }
    let padded = format!("{value}{}", "=".repeat((4 - value.len() % 4) % 4));
    for candidate in [&value, &padded] {
        let Ok(decoded) = py::b64decode_lenient(candidate.as_bytes()) else {
            continue;
        };
        if decoded.len() == 16 {
            let mut out = [0u8; 16];
            out.copy_from_slice(&decoded);
            return Some(out);
        }
        if is_hex32(&decoded) {
            return from_hex(&decoded);
        }
    }
    None
}

/// `_unpad_bytes`：PKCS#7 去填充。
#[must_use]
pub fn unpad_bytes(content: &[u8]) -> Option<Vec<u8>> {
    let pad = usize::from(*content.last()?);
    if pad == 0 || pad > 16 || pad > content.len() {
        return None;
    }
    let (body, tail) = content.split_at(content.len() - pad);
    tail.iter()
        .all(|b| usize::from(*b) == pad)
        .then(|| body.to_vec())
}

/// `_decrypt_if_needed`：有密钥时 AES-128-ECB 解密并去填充；失败为 `Err`（Python `ValueError`）。
pub fn decrypt_if_needed(content: Vec<u8>, aeskey: &Value) -> Result<Vec<u8>, &'static str> {
    if !py::truthy(aeskey) {
        return Ok(content);
    }
    let key = decode_aes_key(aeskey)
        .filter(|_| !content.is_empty())
        .ok_or("附件密钥或密文无效")?;
    let plain = ilink::decrypt_aes_ecb(&content, &key)
        .ok_or("Data must be aligned to block boundary in ECB mode")?;
    unpad_bytes(&plain).ok_or("附件密文填充校验失败")
}

fn default_state(base_url: &str) -> JsonMap {
    match json!({
        "bot_token": null, "account_id": null, "sync_buf": null, "qrcode": {},
        "known_targets": {}, "user_context_tokens": {}, "base_url": base_url,
    }) {
        Value::Object(map) => map,
        _ => JsonMap::new(),
    }
}

fn opt_text(value: Option<&Value>) -> Option<String> {
    value.filter(|v| py::truthy(v)).map(py::py_str)
}

fn now_seconds(env: &NotifyEnv) -> i64 {
    #[allow(clippy::cast_possible_truncation)]
    let now = env.hooks.now().floor() as i64;
    now
}

/// 一次轮询失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollError {
    /// 原因。
    pub message: String,
    /// 是平台明确拒绝，而不是没有收到答复。
    pub rejected: bool,
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 微信 `ClawBot` 客户端。
pub struct WechatClawBot {
    env: NotifyEnv,
    store: Arc<dyn StateStore>,
    config_name: String,
    base_url: Mutex<String>,
    default_target: Option<String>,
    admins: Vec<String>,
    poll_timeout: u64,
    cache_key: String,
    cdn_base_url: String,
    state: Mutex<JsonMap>,
}

impl std::fmt::Debug for WechatClawBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WechatClawBot")
            .field("config_name", &self.config_name)
            .field("default_target", &self.default_target)
            .finish_non_exhaustive()
    }
}

impl WechatClawBot {
    /// `WechatClawBot(name=..., identity=..., auto_start_polling=False, **config)`：读取配置并加载登录状态。
    #[must_use]
    pub fn new(
        config: &JsonMap,
        name: Option<&str>,
        identity: Option<&str>,
        env: NotifyEnv,
        store: Arc<dyn StateStore>,
    ) -> Self {
        let config_name = name
            .filter(|n| !n.is_empty())
            .unwrap_or("wechatclawbot")
            .to_owned();
        let identity = identity
            .filter(|i| !i.is_empty())
            .map_or_else(|| config_name.clone(), str::to_owned);
        let base_url = py::config_str(config, "WECHATCLAWBOT_BASE_URL")
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let default_target = py::config_str(config, "WECHATCLAWBOT_DEFAULT_TARGET")
            .map(|t| py::strip(&t).to_owned())
            .filter(|t| !t.is_empty());
        let admins_raw = config
            .get("WECHATCLAWBOT_ADMINS")
            .filter(|v| py::truthy(v))
            .map_or_else(String::new, py::py_str);
        let admins = admins_raw
            .split(',')
            .map(|a| py::strip(a).to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        let poll_timeout = match config
            .get("WECHATCLAWBOT_POLL_TIMEOUT")
            .filter(|v| py::truthy(v))
        {
            None => 25,
            Some(v) => crate::incoming::py_int_value(v).map_or(25, |n| n.max(10)),
        };
        let cache_key = cache_key(&identity);
        let legacy_cache_key = self::cache_key(&config_name);
        let bot = Self {
            env,
            store,
            config_name,
            base_url: Mutex::new(base_url),
            default_target,
            admins,
            poll_timeout: u64::try_from(poll_timeout).unwrap_or(25),
            cache_key,
            cdn_base_url: ilink::DEFAULT_CDN_BASE_URL.to_owned(),
            state: Mutex::new(JsonMap::new()),
        };
        let state = bot.load_state(&legacy_cache_key);
        *bot.lock() = state;
        bot
    }

    /// 替换 CDN 地址（Python 类属性 `ILinkClient.cdn_base_url`）。
    #[must_use]
    pub fn with_cdn_base_url(mut self, url: &str) -> Self {
        url.trim_end_matches('/').clone_into(&mut self.cdn_base_url);
        self
    }

    fn lock(&self) -> MutexGuard<'_, JsonMap> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 当前接口地址。
    #[must_use]
    pub fn base_url(&self) -> String {
        self.base_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 管理员列表（`WECHATCLAWBOT_ADMINS`）。
    #[must_use]
    pub fn admins(&self) -> &[String] {
        &self.admins
    }

    /// 轮询超时秒数（至少 10）。
    #[must_use]
    pub fn poll_timeout(&self) -> u64 {
        self.poll_timeout
    }

    /// 状态快照。
    #[must_use]
    pub fn state(&self) -> JsonMap {
        self.lock().clone()
    }

    /// 直接替换内存状态（不写存储；对应 Python 直接赋值 `_state`，供迁移与测试使用）。
    pub fn set_state(&self, state: JsonMap) {
        *self.lock() = state;
    }

    /// `_load_state`：读取状态，旧键（按名称）存在时迁移到新键（按 identity）。
    fn load_state(&self, legacy_key: &str) -> JsonMap {
        let base_url = self.base_url();
        let mut content = self.store.get(&self.cache_key).filter(|c| !c.is_empty());
        if content.is_none() && legacy_key != self.cache_key {
            content = self.store.get(legacy_key).filter(|c| !c.is_empty());
            if let Some(c) = &content {
                self.store.set(&self.cache_key, c);
                self.store.delete(legacy_key);
            }
        }
        let Some(content) = content else {
            return default_state(&base_url);
        };
        let parsed = match std::str::from_utf8(&content) {
            Err(e) => Err(crate::wechat::crypto::utf8_error(&content, &e).to_string()),
            Ok(text) => match http::json_loads(text) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Err("invalid state".to_owned()),
                Err(e) => Err(e.to_string()),
            },
        };
        match parsed {
            Ok(mut data) => {
                for key in ["qrcode", "known_targets", "user_context_tokens"] {
                    data.entry(key).or_insert_with(|| json!({}));
                }
                data.entry("base_url").or_insert_with(|| json!(base_url));
                data
            }
            Err(err) => {
                tracing::warn!(target: "mp_notify", "加载登录状态失败，已重置缓存：{err}");
                default_state(&base_url)
            }
        }
    }

    /// `_save_state`（调用方持有状态锁）。
    fn save(&self, state: &mut JsonMap) {
        state.insert("base_url".to_owned(), json!(self.base_url()));
        self.store.set(
            &self.cache_key,
            py::dumps(&Value::Object(state.clone()), false).as_bytes(),
        );
    }

    fn update_state(&self, updates: JsonMap) {
        let mut state = self.lock();
        for (k, v) in updates {
            state.insert(k, v);
        }
        self.save(&mut state);
    }

    fn state_value(&self, key: &str) -> Value {
        self.lock().get(key).cloned().unwrap_or(Value::Null)
    }

    /// `_build_client`：按当前状态创建 iLink 客户端。
    #[must_use]
    pub fn build_client(&self) -> ILinkClient {
        let state = self.lock().clone();
        let base = opt_text(state.get("base_url")).unwrap_or_else(|| self.base_url());
        let mut client = ILinkClient::new(self.env.clone(), Some(&base), self.poll_timeout.max(20));
        client.cdn_base_url.clone_from(&self.cdn_base_url);
        client.bot_token = opt_text(state.get("bot_token"));
        client.account_id = opt_text(state.get("account_id"));
        client.sync_buf = opt_text(state.get("sync_buf"));
        client
    }

    fn fresh_client(&self) -> ILinkClient {
        let mut client = ILinkClient::new(
            self.env.clone(),
            Some(&self.base_url()),
            self.poll_timeout.max(20),
        );
        client.cdn_base_url.clone_from(&self.cdn_base_url);
        client
    }

    fn qrcode_expired(&self, updated_at: Option<&Value>) -> bool {
        let Some(updated) = updated_at
            .filter(|v| py::truthy(v))
            .and_then(crate::incoming::py_int_value)
        else {
            return true;
        };
        now_seconds(&self.env) - updated > QRCODE_TTL_SECONDS
    }

    /// `_remember_target`：记录目标的昵称、活跃时间与回复上下文令牌。
    pub fn remember_target(
        &self,
        user_id: &str,
        username: Option<&str>,
        context_token: Option<&str>,
    ) {
        if user_id.is_empty() {
            return;
        }
        let now = now_seconds(&self.env);
        let mut state = self.lock();
        let entry = json!({"username": username.filter(|u| !u.is_empty()).unwrap_or(user_id), "last_active": now});
        if !state.get("known_targets").is_some_and(Value::is_object) {
            state.insert("known_targets".to_owned(), json!({}));
        }
        if let Some(Value::Object(targets)) = state.get_mut("known_targets") {
            targets.insert(user_id.to_owned(), entry);
        }
        if let Some(token) = context_token.filter(|t| !t.is_empty()) {
            if !state
                .get("user_context_tokens")
                .is_some_and(Value::is_object)
            {
                state.insert("user_context_tokens".to_owned(), json!({}));
            }
            if let Some(Value::Object(tokens)) = state.get_mut("user_context_tokens") {
                tokens.insert(user_id.to_owned(), json!(token));
            }
        }
        self.save(&mut state);
    }

    fn context_token(&self, user_id: &str) -> Option<String> {
        let state = self.lock();
        let tokens = state.get("user_context_tokens").filter(|v| py::truthy(v))?;
        opt_text(tokens.get(user_id))
    }

    /// `_get_targets`：指定用户 > 默认目标 > 24 小时内活跃目标 > 全部已知目标（后两者排序）。
    #[must_use]
    pub fn targets(&self, userid: Option<&str>) -> Vec<String> {
        if let Some(user) = userid.filter(|u| !u.is_empty()) {
            return vec![user.to_owned()];
        }
        if let Some(target) = &self.default_target {
            return vec![target.clone()];
        }
        let now = now_seconds(&self.env);
        let known = self.state_value("known_targets");
        let Some(known) = known.as_object() else {
            return Vec::new();
        };
        let mut active: Vec<String> = known
            .iter()
            .filter(|(_, data)| {
                data.is_object() && {
                    let last = data
                        .get("last_active")
                        .filter(|v| py::truthy(v))
                        .and_then(crate::incoming::py_int_value)
                        .unwrap_or(0);
                    now - last <= ACTIVE_TARGET_TTL_SECONDS
                }
            })
            .map(|(k, _)| k.clone())
            .collect();
        if !active.is_empty() {
            active.sort();
            return active;
        }
        let mut all: Vec<String> = known.keys().cloned().collect();
        all.sort();
        all
    }

    /// `_load_remote_image`：数据地址、HTTP(S) 地址或（配置 `APP_DOMAIN` 时）站内相对地址。
    async fn load_remote_image(&self, image: &str) -> Option<Vec<u8>> {
        let mut url = py::strip(image).to_owned();
        if url.is_empty() {
            return None;
        }
        if url.starts_with("data:image/") {
            let (_, raw) = url.split_once(',')?;
            return py::b64decode_lenient(raw.as_bytes()).ok();
        }
        // 站内相对地址只会访问配置的 `APP_DOMAIN`；其他地址来自消息内容。
        let own = url.starts_with('/');
        if own {
            let domain = self.env.app_domain.as_deref().filter(|d| !d.is_empty())?;
            url = http::urljoin(&http::standardize_base_url(domain), &url);
        }
        if !url.to_lowercase().starts_with("http") {
            return None;
        }
        if let Some(images) = self.env.images.as_ref().filter(|_| !own) {
            return images.fetch_image(&url).await;
        }
        let transport = Transport {
            proxy: self.env.proxy.clone(),
            trust_env: self.env.trust_env,
            verify: Verify::Disabled,
        };
        let headers = vec![
            (
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded; charset=UTF-8".to_owned(),
            ),
            ("User-Agent".to_owned(), self.env.user_agent.clone()),
        ];
        let resp = http::send(
            &transport,
            Method::GET,
            &url,
            headers,
            Payload::None,
            Duration::from_secs(20),
        )
        .await
        .ok()?;
        if resp.status().as_u16() != 200 || resp.bytes().is_empty() {
            return None;
        }
        let content_type = http::header(&resp, "Content-Type")
            .unwrap_or("")
            .to_lowercase();
        (content_type.is_empty() || content_type.contains("image")).then(|| resp.into_bytes())
    }

    /// `get_state`：是否已登录。
    #[must_use]
    pub fn get_state(&self) -> bool {
        py::truthy(&self.state_value("bot_token"))
    }

    /// `_build_known_targets`：按最近活跃倒序。
    #[must_use]
    pub fn known_targets(&self) -> Vec<Value> {
        let known = self.state_value("known_targets");
        let mut items: Vec<Value> = known
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(_, d)| d.is_object())
                    .map(|(userid, data)| {
                        let username = py::or_chain(&[data.get("username"), Some(&json!(userid))]);
                        json!({"userid": userid, "username": username, "last_active": data.get("last_active").cloned().unwrap_or(Value::Null)})
                    })
                    .collect()
            })
            .unwrap_or_default();
        let key = |v: &Value| v.get("last_active").and_then(Value::as_f64).unwrap_or(0.0);
        items.sort_by(|a, b| {
            key(b)
                .partial_cmp(&key(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        items
    }

    /// `refresh_qrcode`：未登录时获取新二维码。
    pub async fn refresh_qrcode(&self) -> Value {
        if self.get_state() {
            return self.status_value();
        }
        let result = self.fresh_client().get_qrcode().await;
        if !result.get("success").is_some_and(py::truthy) {
            return result;
        }
        let qrcode = json!({
            "qrcode": result.get("qrcode").cloned().unwrap_or(Value::Null),
            "qrcode_url": result.get("qrcode_url").cloned().unwrap_or(Value::Null),
            "status": "waiting",
            "updated_at": now_seconds(&self.env),
        });
        let mut updates = JsonMap::new();
        updates.insert("qrcode".to_owned(), qrcode);
        self.update_state(updates);
        self.status_value()
    }

    /// `get_status`：可选自动生成二维码、查询扫码状态；扫码成功时保存令牌。
    pub async fn get_status(&self, refresh_remote: bool, auto_generate_qrcode: bool) -> Value {
        let qrcode_of = |s: &Self| {
            s.state_value("qrcode")
                .as_object()
                .cloned()
                .unwrap_or_default()
        };
        let mut qrcode = qrcode_of(self);
        if auto_generate_qrcode
            && !self.get_state()
            && (!qrcode.get("qrcode").is_some_and(py::truthy)
                || self.qrcode_expired(qrcode.get("updated_at")))
        {
            self.refresh_qrcode().await;
            qrcode = qrcode_of(self);
        }
        if refresh_remote
            && !self.get_state()
            && let Some(code) = qrcode.get("qrcode").filter(|v| py::truthy(v))
        {
            let mut client = self.fresh_client();
            let result = client.get_qrcode_status(&py::py_str(code)).await;
            let mut updated = qrcode.clone();
            let waiting = json!("waiting");
            let status =
                py::or_chain(&[result.get("status"), updated.get("status"), Some(&waiting)]);
            updated.insert("status".to_owned(), status);
            updated.insert("updated_at".to_owned(), json!(now_seconds(&self.env)));
            if let Some(url) = result.get("qrcode_url").filter(|v| py::truthy(v)) {
                updated.insert("qrcode_url".to_owned(), url.clone());
            }
            let mut patch = JsonMap::new();
            patch.insert("qrcode".to_owned(), Value::Object(updated));
            if let Some(token) = result.get("token").filter(|v| py::truthy(v)) {
                let account = opt_text(result.get("account_id"));
                let base = result
                    .get("base_url")
                    .and_then(Value::as_str)
                    .filter(|b| !b.is_empty())
                    .map_or_else(|| self.base_url(), str::to_owned)
                    .trim_end_matches('/')
                    .to_owned();
                patch.insert("bot_token".to_owned(), token.clone());
                patch.insert(
                    "account_id".to_owned(),
                    account.map_or(Value::Null, Value::String),
                );
                patch.insert("sync_buf".to_owned(), Value::Null);
                patch.insert("base_url".to_owned(), json!(base));
                *self.base_url.lock().unwrap_or_else(PoisonError::into_inner) = base;
            }
            self.update_state(patch);
        }
        self.status_value()
    }

    fn status_value(&self) -> Value {
        let state = self.lock().clone();
        let qrcode = state
            .get("qrcode")
            .filter(|v| py::truthy(v))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let get = |k: &str| qrcode.get(k).cloned().unwrap_or(Value::Null);
        json!({
            "success": true,
            "connected": state.get("bot_token").is_some_and(py::truthy),
            "account_id": state.get("account_id").cloned().unwrap_or(Value::Null),
            "qrcode": get("qrcode"),
            "qrcode_url": get("qrcode_url"),
            "qrcode_status": get("status"),
            "qrcode_updated_at": get("updated_at"),
            "known_targets": self.known_targets(),
            "default_target": self.default_target,
            "base_url": self.base_url(),
        })
    }

    /// `logout`：清除令牌、二维码与上下文令牌。
    pub fn logout(&self) -> Value {
        let mut state = self.lock();
        for key in ["bot_token", "account_id", "sync_buf"] {
            state.insert(key.to_owned(), Value::Null);
        }
        state.insert("qrcode".to_owned(), json!({}));
        state.insert("user_context_tokens".to_owned(), json!({}));
        self.save(&mut state);
        json!({"success": true, "message": "已退出微信 ClawBot 登录"})
    }

    /// `test_connection`。
    pub async fn test_connection(&self) -> (bool, Value) {
        if !self.get_state() {
            return (false, json!("未登录，请先扫码完成绑定"));
        }
        self.build_client().test_connection().await
    }

    /// 轮询一次（不改动本客户端状态；对应 Python `_build_client().poll_updates(...)`）。
    pub async fn poll_updates(&self) -> PollOutcome {
        self.build_client().poll_updates(self.poll_timeout).await
    }

    /// `_poll_loop` 的单次循环体：保存游标、记录目标并把消息交给转发器；失败返回错误描述。
    pub async fn poll_once(&self, forwarder: &dyn MessageForwarder) -> Result<usize, PollError> {
        let (messages, sync_buf, result) = self.poll_updates().await;
        if let Some(buf) = sync_buf
            && opt_text(Some(&self.state_value("sync_buf"))).as_deref() != Some(buf.as_str())
        {
            let mut updates = JsonMap::new();
            updates.insert("sync_buf".to_owned(), json!(buf));
            self.update_state(updates);
        }
        if !result.get("success").is_some_and(py::truthy) {
            let message = result
                .get("message")
                .filter(|m| py::truthy(m))
                .map_or_else(|| "poll failed".to_owned(), py::py_str);
            // 有正文的失败是平台给出的答复；断网、超时没有正文。
            let rejected = result.get("raw").is_some_and(py::truthy);
            return Err(PollError { message, rejected });
        }
        for message in &messages {
            self.remember_target(
                &message.user_id,
                message.username.as_deref(),
                message.context_token.as_deref(),
            );
            if !forwarder.forward(message.to_message_payload()) {
                tracing::error!(
                    target: "mp_notify",
                    "转发微信 ClawBot 消息失败：message_id={}",
                    message.message_id.as_deref().unwrap_or("None")
                );
            }
        }
        Ok(messages.len())
    }

    async fn send_chunks(
        &self,
        client: &ILinkClient,
        target: &str,
        content: &str,
        context_token: Option<&str>,
    ) -> bool {
        for chunk in split_content(content, MAX_TEXT_BYTES) {
            if !client.send_text(target, &chunk, context_token).await {
                return false;
            }
        }
        true
    }

    /// `send_msg`：文本按 3000 字节分段；纯图片或仅有标题时附图（原生图片走 `load_image`）。
    pub async fn send_msg(
        &self,
        title: Option<&str>,
        text: Option<&str>,
        image: Option<&str>,
        userid: Option<&str>,
        link: Option<&str>,
        native_image: bool,
    ) -> bool {
        let targets = self.targets(userid);
        if targets.is_empty() {
            tracing::warn!(target: "mp_notify", "未找到可发送的微信 ClawBot 目标");
            return false;
        }
        let content = compose_text(title, text, if native_image { None } else { link });
        let title_only = text.is_none_or(str::is_empty) && link.is_none_or(str::is_empty);
        let image = image.filter(|i| !i.is_empty());
        let mut image_bytes = None;
        if let Some(image) = image {
            if native_image {
                image_bytes = image::load_image(image, &self.env)
                    .await
                    .map(|(bytes, _)| bytes);
            } else if content.is_empty() || title_only {
                image_bytes = self.load_remote_image(image).await;
            }
            if (native_image || content.is_empty() || title_only)
                && image_bytes.as_ref().is_none_or(Vec::is_empty)
            {
                tracing::warn!(target: "mp_notify", "微信 ClawBot 图片加载失败，已跳过图片");
                if native_image {
                    return false;
                }
            }
        }
        let image_bytes = image_bytes.filter(|b| !b.is_empty());
        let mut ok = false;
        for target in targets {
            let context_token = self.context_token(&target);
            let client = self.build_client();
            let sent = match (&image_bytes, content.is_empty()) {
                (Some(bytes), false) => {
                    let sent = client
                        .send_image_text_png(&target, bytes, &content, context_token.as_deref())
                        .await;
                    if !sent {
                        tracing::warn!(target: "mp_notify", "微信 ClawBot 图文发送失败：{target}");
                    }
                    sent
                }
                (Some(bytes), true) => {
                    client
                        .send_image_png(&target, bytes, context_token.as_deref())
                        .await
                }
                (None, _) => {
                    self.send_chunks(&client, &target, &content, context_token.as_deref())
                        .await
                }
            };
            ok = ok || sent;
        }
        ok
    }

    /// `send_file`：先发说明文字，再按类型发送图片或文件。
    pub async fn send_file(
        &self,
        file_path: &str,
        file_name: Option<&str>,
        title: Option<&str>,
        text: Option<&str>,
        userid: Option<&str>,
    ) -> bool {
        let path = Path::new(file_path);
        if !path.is_file() {
            tracing::warn!(target: "mp_notify", "待发送文件不存在：{file_path}");
            return false;
        }
        let Ok(bytes) = std::fs::read(path) else {
            tracing::warn!(target: "mp_notify", "待发送文件不存在：{file_path}");
            return false;
        };
        let local_name = crate::fsio::basename(file_path);
        let effective_name = file_name.filter(|n| !n.is_empty()).unwrap_or(local_name);
        let mime_type = guess_mime_type(local_name, &bytes);
        let targets = self.targets(userid);
        let mut ok = false;
        for target in targets {
            let context_token = self.context_token(&target);
            let caption = compose_text(Some(title.unwrap_or("")), text, None);
            if !caption.is_empty()
                && !self
                    .send_chunks(
                        &self.build_client(),
                        &target,
                        &caption,
                        context_token.as_deref(),
                    )
                    .await
            {
                continue;
            }
            let client = self.build_client();
            let sent = if mime_type.starts_with("image/") {
                client
                    .send_image_png(&target, &bytes, context_token.as_deref())
                    .await
            } else {
                client
                    .send_file_bytes(
                        &target,
                        &bytes,
                        effective_name,
                        &mime_type,
                        context_token.as_deref(),
                    )
                    .await
            };
            ok = ok || sent;
        }
        ok
    }

    /// `send_medias_msg`：媒体列表以纯文本发送。
    pub async fn send_medias_msg(&self, medias: &[MediaCard], userid: Option<&str>) -> bool {
        if medias.is_empty() {
            return false;
        }
        let lines: Vec<String> = medias
            .iter()
            .enumerate()
            .map(|(i, media)| {
                let mut line = format!("{}. {}", i + 1, media.title_year);
                if py::truthy(&media.vote_average) {
                    let _ = write!(line, " 评分：{}", py::py_str(&media.vote_average));
                }
                if let Some(link) = media.detail_link.as_deref().filter(|l| !l.is_empty()) {
                    let _ = write!(line, "\n{link}");
                }
                line
            })
            .collect();
        self.send_msg(
            Some("媒体列表"),
            Some(&lines.join("\n\n")),
            None,
            userid,
            None,
            false,
        )
        .await
    }

    /// `send_torrents_msg`：种子列表以纯文本发送。
    pub async fn send_torrents_msg(
        &self,
        torrents: &[TorrentCard],
        userid: Option<&str>,
        title: Option<&str>,
        link: Option<&str>,
    ) -> bool {
        if torrents.is_empty() {
            return false;
        }
        let lines: Vec<String> = torrents
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let raw = format!(
                    "{}.【{}】{} {} {} {} {} {} {}↑",
                    i + 1,
                    t.site_name.as_deref().unwrap_or("None"),
                    t.season_episode,
                    t.resource_term,
                    t.video_term,
                    t.release_group,
                    py::format_compact_size(&t.size),
                    t.volume_factor,
                    py::py_str(&t.seeders)
                );
                let mut text = py::strip(&py::collapse_whitespace(&raw)).to_owned();
                if let Some(url) = t.page_url.as_deref().filter(|u| !u.is_empty()) {
                    let _ = write!(text, "\n{url}");
                }
                text
            })
            .collect();
        let title = title.filter(|t| !t.is_empty()).unwrap_or("种子列表");
        self.send_msg(
            Some(title),
            Some(&lines.join("\n\n")),
            None,
            userid,
            link,
            false,
        )
        .await
    }

    /// `_download_ref_bytes`：下载并按需解密附件，返回 `(内容, MIME, 文件名)`。
    async fn download_ref(&self, reference: &str, kind: &str) -> Option<(Vec<u8>, String, Value)> {
        let payload = decode_ref_payload(reference, kind)?;
        let encryption = payload.get("encrypt_type").cloned().unwrap_or(Value::Null);
        let supported =
            encryption.is_null() || py::eq_int(Some(&encryption), 1) || encryption == json!("1");
        let aeskey = payload.get("aeskey").cloned().unwrap_or(Value::Null);
        if !supported || (!encryption.is_null() && !py::truthy(&aeskey)) {
            tracing::warn!(target: "mp_notify", "附件使用不支持的加密方式或缺少密钥，已拒绝下载内容");
            return None;
        }
        let url = payload
            .get("url")
            .filter(|v| py::truthy(v))?
            .as_str()?
            .to_owned();
        let transport = Transport {
            proxy: None,
            trust_env: self.env.trust_env,
            verify: Verify::Disabled,
        };
        let headers = vec![(
            "Content-Type".to_owned(),
            "application/x-www-form-urlencoded; charset=UTF-8".to_owned(),
        )];
        let resp = http::send(
            &transport,
            Method::GET,
            &url,
            headers,
            Payload::None,
            Duration::from_secs(30),
        )
        .await
        .ok()?;
        if !http::ok(&resp) || resp.bytes().is_empty() {
            return None;
        }
        let header_type = http::header(&resp, "Content-Type")
            .filter(|h| !h.is_empty())
            .unwrap_or("application/octet-stream")
            .split(';')
            .next()
            .unwrap_or("")
            .to_owned();
        let Ok(content) = decrypt_if_needed(resp.into_bytes(), &aeskey) else {
            tracing::warn!(target: "mp_notify", "附件密文或密钥无效，已拒绝返回未解密内容");
            return None;
        };
        let mime = match payload.get("mime_type").filter(|v| py::truthy(v)) {
            Some(m) => py::py_str(m),
            None => guess_binary_mime(&content, &header_type),
        };
        Some((
            content,
            mime,
            payload.get("name").cloned().unwrap_or(Value::Null),
        ))
    }

    /// `download_image_to_data_url`。
    pub async fn download_image_to_data_url(&self, reference: &str) -> Option<String> {
        let (content, mime, _) = self.download_ref(reference, "image").await?;
        Some(format!("data:{mime};base64,{}", py::b64encode(&content)))
    }

    /// `download_media_bytes`：仅支持文件与语音引用。
    pub async fn download_media_bytes(&self, reference: &str) -> Option<Vec<u8>> {
        let kind = if reference.starts_with("wxclaw://file/") {
            "file"
        } else if reference.starts_with("wxclaw://voice/") {
            "voice"
        } else {
            return None;
        };
        self.download_ref(reference, kind).await.map(|(c, _, _)| c)
    }

    /// `migrate_cached_state`：通知改名时迁移登录缓存。
    pub fn migrate_cached_state(
        store: &dyn StateStore,
        old_name: &str,
        new_name: &str,
        cleanup_old: bool,
        overwrite: bool,
    ) -> (bool, String) {
        let source = py::strip(old_name);
        let target = py::strip(new_name);
        if source.is_empty() || target.is_empty() {
            return (false, "旧名称或新名称不能为空".to_owned());
        }
        if source == target {
            return (true, "通知名称未变化，无需迁移登录缓存".to_owned());
        }
        let source_key = cache_key(source);
        let target_key = cache_key(target);
        let Some(state) = store.get(&source_key).filter(|s| !s.is_empty()) else {
            return (true, "未找到可迁移的微信 ClawBot 登录缓存".to_owned());
        };
        if store.exists(&target_key) && !overwrite {
            return (true, "新名称下已存在登录缓存，跳过迁移".to_owned());
        }
        store.set(&target_key, &state);
        if cleanup_old {
            store.delete(&source_key);
        }
        (
            true,
            format!("已将微信 ClawBot 登录缓存从 {source} 迁移到 {target}"),
        )
    }

    /// `reconcile_cached_states`：通知配置变更后迁移改名实例的缓存并清理已删除实例的缓存。
    pub fn reconcile_cached_states(
        store: &dyn StateStore,
        previous: &[Value],
        current: &[Value],
    ) -> Value {
        let id_of = |item: &Value| item.get("id").filter(|v| py::truthy(v)).map(py::py_str);
        let old_by_id: HashMap<String, &Value> = previous
            .iter()
            .filter_map(|i| id_of(i).map(|id| (id, i)))
            .collect();
        let current_ids: Vec<String> = current.iter().filter_map(id_of).collect();
        let is_claw =
            |item: &Value| item.get("type").and_then(Value::as_str) == Some("wechatclawbot");
        for item in current.iter().filter(|i| is_claw(i)) {
            let identity_value = py::or_chain(&[item.get("id"), item.get("name")]);
            let identity = if py::truthy(&identity_value) {
                py::strip(&py::py_str(&identity_value)).to_owned()
            } else {
                String::new()
            };
            let Some(old) = old_by_id.get(&identity) else {
                continue;
            };
            let old_name = old.get("name").filter(|v| py::truthy(v));
            if let Some(old_name) = old_name
                && Some(old_name) != item.get("name")
            {
                let legacy_key = cache_key(&py::py_str(old_name));
                let target_key = cache_key(&identity);
                if !store.exists(&target_key)
                    && store.exists(&legacy_key)
                    && let Some(content) = store.get(&legacy_key).filter(|c| !c.is_empty())
                {
                    store.set(&target_key, &content);
                }
                store.delete(&legacy_key);
            }
        }
        for item in previous.iter().filter(|i| is_claw(i)) {
            let id = item.get("id").map_or_else(|| "None".to_owned(), py::py_str);
            if current_ids.contains(&id) {
                continue;
            }
            for legacy in [item.get("id"), item.get("name")].into_iter().flatten() {
                if py::truthy(legacy) {
                    store.delete(&cache_key(&py::py_str(legacy)));
                }
            }
        }
        json!({"success": true, "message": "通知渠道缓存已同步"})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_text() {
        assert!(cache_key("claw-identity").starts_with("__wechatclawbot_state_"));
        assert_eq!(
            cache_key("claw-identity").len(),
            "__wechatclawbot_state___".len() + 12
        );
        assert_eq!(
            compose_text(Some(" 标题 "), Some("a\n\n\nb"), Some("u")),
            "标题\n\na\n\nb\n\n查看详情：u"
        );
        assert_eq!(compose_text(None, None, None), "");
    }

    #[test]
    fn aes_keys() {
        let raw = [1u8; 16];
        assert_eq!(
            decode_aes_key(&json!("01010101010101010101010101010101")),
            Some(raw)
        );
        assert_eq!(decode_aes_key(&json!(py::b64encode(&raw))), Some(raw));
        let hex_b64 = py::b64encode(b"01010101010101010101010101010101");
        assert_eq!(decode_aes_key(&json!(hex_b64)), Some(raw));
        assert_eq!(decode_aes_key(&json!("QUJD")), None);
        assert_eq!(unpad_bytes(&[1, 2, 2]), Some(vec![1]));
        assert_eq!(unpad_bytes(&[1, 3]), None);
    }
}
