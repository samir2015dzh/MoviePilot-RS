//! 豆瓣 Frodo 客户端（Python `app/modules/douban/apiv2.py` 的 `DoubanApi` 异步路径）。
//!
//! - GET 走 `https://frodo.douban.com/api/v2`：查询参数依次为 `apiKey`、业务参数、`os_rom=android`、
//!   `_ts`、`_sig`，`_sig` 是对 `GET&<路径（全部转义）>&<_ts>` 的 HMAC-SHA1（Base64）；
//!   User-Agent 每次从 [`USER_AGENTS`] 中随机选一个（可注入）。
//! - POST 只有 `IMDb` 查询，走 `https://api.douban.com/v2`，表单字段 `apikey=<_api_key2>`，
//!   User-Agent 为 `NORMAL_USER_AGENT`。
//! - 响应缓存分 GET/POST 两个区，键是“路径 + 业务参数（含 `_ts`）”，`None` 不缓存；缓存保存的是
//!   共享对象，模块对响应的原地修改会留在缓存里（与 Python 缓存保存对象引用一致）。
//! - `_ts` 有两种来源：带 `ts` 参数的接口（搜索、剧照、推荐、豆列条目、人物作品、`IMDb`）默认用
//!   “模块加载日期”（Python 在导入时求值的默认参数），其余接口（详情、演职员、人物详情等）用调用时日期。

use std::fmt;
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use hmac::{KeyInit, Mac};
use mp_http::{Body, ClientOptions, HttpClient, Method, RequestOptions};
use serde_json::Value;

use super::error::DoubanError;
use super::json;
use crate::cache::{TlruCache, seconds};
use crate::text::{path_segment, py_repr, py_str};

/// Frodo 签名密钥（Python `_api_secret_key`，客户端公开常量）。
pub const API_SECRET_KEY: &str = "bf7dddc7c9cfe6f7";
/// Frodo 应用标识（Python `_api_key`，Python 源码中的公开常量）。
pub const API_KEY: &str = "0dad551ec0f84ed02907ff5c42e8ec70";
/// v2 接口应用标识（Python `_api_key2`，Python 源码中的公开常量）。
pub const API_KEY2: &str = "0ab215a8b1977939201640fa14c66bab";
/// GET 接口根地址（`_base_url`）。
pub const BASE_URL: &str = "https://frodo.douban.com/api/v2";
/// POST 接口根地址（`_api_url`）。
pub const API_URL: &str = "https://api.douban.com/v2";
/// 单次请求超时（`AsyncRequestUtils` 默认 20 秒）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// User-Agent 池（Python `_user_agents`）。
///
/// 原样保留 Python 列表的缺陷：第一、二项之间漏了逗号，两段字符串被拼接成一项，池里实际只有 3 项。
pub const USER_AGENTS: [&str; 3] = [
    concat!(
        "api-client/1 com.douban.frodo/7.22.0.beta9(231) Android/23 product/Mate 40 vendor/HUAWEI model/Mate 40 brand/HUAWEI  rom/android  network/wifi  platform/AndroidPad",
        "api-client/1 com.douban.frodo/7.18.0(230) Android/22 product/MI 9 vendor/Xiaomi model/MI 9 brand/Android  rom/miui6  network/wifi  platform/mobile nd/1",
    ),
    "api-client/1 com.douban.frodo/7.1.0(205) Android/29 product/perseus vendor/Xiaomi model/Mi MIX 3  rom/miui6  network/wifi  platform/mobile nd/1",
    "api-client/1 com.douban.frodo/7.3.0(207) Android/22 product/MI 9 vendor/Xiaomi model/MI 9 brand/Android  rom/miui6  network/wifi platform/mobile nd/1",
];

/// 接口路径表（Python `_urls`，含 `%s` 占位符的按原样保留）。注意 `tv_search` 与 `movie_search`
/// 相同（Python 原样如此）。
pub const URLS: [(&str, &str); 36] = [
    ("search", "/search/weixin"),
    ("search_agg", "/search"),
    ("search_subject", "/search/subjects"),
    ("imdbid", "/movie/imdb/%s"),
    ("movie_tag", "/movie/tag"),
    ("tv_tag", "/tv/tag"),
    ("movie_search", "/search/movie"),
    ("tv_search", "/search/movie"),
    ("book_search", "/search/book"),
    ("group_search", "/search/group"),
    (
        "book_bestseller",
        "/subject_collection/book_bestseller/items",
    ),
    ("book_top250", "/subject_collection/book_top250/items"),
    (
        "book_fiction_hot_weekly",
        "/subject_collection/book_fiction_hot_weekly/items",
    ),
    (
        "book_nonfiction_hot_weekly",
        "/subject_collection/book_nonfiction_hot_weekly/items",
    ),
    ("book_rank_list", "/book/rank_list"),
    ("movie_detail", "/movie/"),
    ("movie_rating", "/movie/%s/rating"),
    ("movie_photos", "/movie/%s/photos"),
    ("movie_trailers", "/movie/%s/trailers"),
    ("movie_recommendations", "/movie/%s/recommendations"),
    ("movie_celebrities", "/movie/%s/celebrities"),
    ("tv_detail", "/tv/"),
    ("tv_rating", "/tv/%s/rating"),
    ("tv_photos", "/tv/%s/photos"),
    ("tv_trailers", "/tv/%s/trailers"),
    ("tv_recommendations", "/tv/%s/recommendations"),
    ("tv_celebrities", "/tv/%s/celebrities"),
    ("book_detail", "/book/"),
    ("book_rating", "/book/%s/rating"),
    ("book_interests", "/book/%s/interests"),
    ("book_reviews", "/book/%s/reviews"),
    ("book_recommendations", "/book/%s/recommendations"),
    ("doulist", "/doulist/"),
    ("doulist_items", "/doulist/%s/items"),
    ("person_detail", "/elessar/subject/"),
    ("person_work", "/elessar/work_collections/%s/works"),
];

fn url(name: &str) -> &'static str {
    URLS.iter()
        .find(|(key, _)| *key == name)
        .map_or("", |(_, path)| path)
}

/// 接口路径：`id` 编码为一个路径段填进占位符，没有占位符时接在末尾。会改写路径的 `id`（空串、`.`、`..`）没有
/// 对应的资源，返回 `None`。
fn fill(name: &str, id: &str) -> Option<String> {
    let id = path_segment(id)?;
    let template = url(name);
    Some(if template.contains("%s") {
        template.replacen("%s", &id, 1)
    } else {
        format!("{template}{id}")
    })
}

/// 查询参数值（Python `Optional[Union[str, int]]`）。`None` 编码为空串（`start=`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryValue {
    /// 字符串
    Str(String),
    /// 整数
    Int(i64),
    /// `None`
    None,
}

impl QueryValue {
    /// 编码前的文本（`str(value)`，`None` 为空串）。
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Str(text) => text.clone(),
            Self::Int(value) => value.to_string(),
            Self::None => String::new(),
        }
    }

    /// 由 JSON 值构造（契约回放用）：字符串、整数、`null`；其他值按 `str(value)` 处理。
    #[must_use]
    pub fn from_json(value: &Value) -> Self {
        match value {
            Value::Null => Self::None,
            Value::String(text) => Self::Str(text.clone()),
            Value::Number(number) if number.is_i64() => {
                Self::Int(number.as_i64().unwrap_or_default())
            }
            other => Self::Str(py_str(other)),
        }
    }

    /// 转成 JSON 值。
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Str(text) => Value::String(text.clone()),
            Self::Int(value) => Value::from(*value),
            Self::None => Value::Null,
        }
    }

    fn cache_repr(&self) -> String {
        match self {
            Self::Str(text) => py_repr(&Value::String(text.clone())),
            Self::Int(value) => value.to_string(),
            Self::None => "None".to_owned(),
        }
    }
}

impl From<&str> for QueryValue {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<Option<i64>> for QueryValue {
    fn from(value: Option<i64>) -> Self {
        value.map_or(Self::None, Self::Int)
    }
}

/// 有序参数表（Python `dict` 的插入顺序语义：已有键更新值但保留位置）。
pub type Params = Vec<(String, QueryValue)>;

fn dict_set(params: &mut Params, key: &str, value: QueryValue) {
    if let Some(entry) = params.iter_mut().find(|(name, _)| name == key) {
        entry.1 = value;
    } else {
        params.push((key.to_owned(), value));
    }
}

fn dict_pop(params: &mut Params, key: &str) -> Option<QueryValue> {
    let index = params.iter().position(|(name, _)| name == key)?;
    Some(params.remove(index).1)
}

/// `urllib.parse.quote(text, safe="")` 风格转义；`plus` 为真时空格写成 `+`（`quote_plus`）。
fn quote(text: &str, plus: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(byte));
        } else if plus && byte == b' ' {
            out.push('+');
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// `urlencode(params)`（`quote_plus`，`None` 为空串）。
#[must_use]
pub fn urlencode(params: &[(String, QueryValue)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{}={}", quote(key, true), quote(&value.text(), true)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `urllib.parse.urlparse(url).path`。
#[must_use]
pub fn url_path(url: &str) -> String {
    // urlsplit：去掉首部的 C0 控制字符与空格，删除制表符与换行
    let cleaned: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = cleaned.as_str();
    if let Some(colon) = rest.find(':') {
        let scheme = &rest[..colon];
        if scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            rest = &rest[colon + 1..];
        }
    }
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        rest = &after[end..];
    }
    let rest = rest.split('#').next().unwrap_or("");
    let path = rest.split('?').next().unwrap_or("");
    // urlparse 的 `_splitparams`：最后一段里 `;` 之后是 params
    let search_from = path.rfind('/').unwrap_or(0);
    match path[search_from..].find(';') {
        Some(offset) => path[..search_from + offset].to_owned(),
        None => path.to_owned(),
    }
}

/// Frodo 签名（Python `__sign`）：`base64(hmac_sha1(secret, "METHOD&quote(path)&ts"))`。
#[must_use]
pub fn sign(url: &str, ts: &str, method: &str) -> String {
    let raw = [
        method.to_uppercase(),
        quote(&url_path(url), false),
        ts.to_owned(),
    ]
    .join("&");
    let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(API_SECRET_KEY.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC 接受任意长度密钥"));
    mac.update(raw.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// `_handle_response`：无响应或非 200 为 `None`；正文解码失败抛出；不是对象/数组为 `None`；
/// 对象带 `code` 且不是 `None`/`0`/`"0"`（`False`、`0.0` 与 0 相等）时为 `None`。
///
/// # Errors
///
/// 正文不是合法 JSON 或 UTF-8 时返回解码错误。
pub fn handle_response(status: Option<u16>, body: &[u8]) -> Result<Option<Value>, DoubanError> {
    if status != Some(200) {
        return Ok(None);
    }
    let payload = json::loads(body)?;
    match &payload {
        Value::Array(_) => Ok(Some(payload)),
        Value::Object(map) => {
            let accepted = match map.get("code") {
                None | Some(Value::Null | Value::Bool(false)) => true,
                Some(Value::Number(number)) => number.as_f64() == Some(0.0),
                Some(Value::String(text)) => text == "0",
                Some(_) => false,
            };
            Ok(accepted.then_some(payload))
        }
        _ => Ok(None),
    }
}

/// 调用时日期（`datetime.now().strftime('%Y%m%d')`，本地时区）。
#[must_use]
pub fn today() -> String {
    jiff::ZonedDateTime::now().strftime("%Y%m%d").to_string()
}

/// 模块加载日期：首次使用时求值并在进程内固定（Python 默认参数在导入模块时求值）。
#[must_use]
pub fn load_date() -> String {
    static LOAD: LazyLock<String> = LazyLock::new(today);
    LOAD.clone()
}

/// 调用时日期来源。
pub type TsSource = Arc<dyn Fn() -> String + Send + Sync>;
/// User-Agent 选择器：参数为池大小，返回下标（Python `random.choice`）。
pub type UaPicker = Arc<dyn Fn(usize) -> usize + Send + Sync>;

fn random_index(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos()),
    );
    usize::try_from(hasher.finish() % (len as u64)).unwrap_or(0)
}

/// 客户端配置。
#[derive(Clone)]
pub struct DoubanConfig {
    /// Frodo 应用标识（`_api_key`）
    pub api_key: String,
    /// v2 应用标识（`_api_key2`）
    pub api_key2: String,
    /// POST 使用的 User-Agent（`NORMAL_USER_AGENT`）
    pub normal_user_agent: String,
    /// 代理。Python 的豆瓣客户端不传代理，异步共享连接池也不读环境代理，生产装配为 `None`。
    pub proxy: Option<String>,
    /// 单次请求超时
    pub timeout: Duration,
    /// 调用时日期（详情等接口的 `_ts`）
    pub call_ts: TsSource,
    /// 模块加载日期（搜索等接口 `ts` 参数的默认值）
    pub load_ts: String,
    /// User-Agent 选择器
    pub pick_user_agent: UaPicker,
}

impl fmt::Debug for DoubanConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DoubanConfig")
            .field("proxy", &self.proxy)
            .field("timeout", &self.timeout)
            .field("load_ts", &self.load_ts)
            .finish_non_exhaustive()
    }
}

impl Default for DoubanConfig {
    fn default() -> Self {
        Self {
            api_key: API_KEY.to_owned(),
            api_key2: API_KEY2.to_owned(),
            normal_user_agent: mp_config::NORMAL_USER_AGENT.to_owned(),
            proxy: None,
            timeout: REQUEST_TIMEOUT,
            call_ts: Arc::new(today),
            load_ts: load_date(),
            pick_user_agent: Arc::new(random_index),
        }
    }
}

impl DoubanConfig {
    /// 由部署配置构造（豆瓣客户端不读代理配置，与 Python 一致）。
    #[must_use]
    pub fn from_settings(_settings: &mp_config::Settings) -> Self {
        Self::default()
    }
}

/// 共享的响应对象：模块的原地修改会留在缓存里。
pub(crate) type Shared = Arc<Mutex<Value>>;

pub(crate) fn snapshot(shared: &Shared) -> Value {
    shared
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// 响应缓存（Python `@cached(shared_key="get"/"post")` 的两个缓存区）。
#[derive(Debug)]
pub struct DoubanCache {
    get: TlruCache<Shared>,
    post: TlruCache<Shared>,
    ttl: Duration,
}

impl DoubanCache {
    /// 指定容量与存活时间。
    #[must_use]
    pub fn new(maxsize: usize, ttl: Duration) -> Self {
        Self {
            get: TlruCache::new(maxsize),
            post: TlruCache::new(maxsize),
            ttl,
        }
    }

    /// 容量取 `CONF.douban`，存活时间取 `CONF.meta`。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let conf = settings.conf();
        Self::new(
            usize::try_from(conf.douban).unwrap_or(0),
            seconds(conf.meta),
        )
    }

    /// 全进程共享的缓存（Python 缓存区按函数全局共享，参数在首次创建时确定）。
    pub fn shared(settings: &mp_config::Settings) -> Arc<Self> {
        static SHARED: OnceLock<Arc<DoubanCache>> = OnceLock::new();
        SHARED
            .get_or_init(|| Arc::new(Self::from_settings(settings)))
            .clone()
    }

    /// 清空两个缓存区（`clear_cache`）。
    pub fn clear(&self) {
        self.get.clear();
        self.post.clear();
    }
}

fn cache_key(path: &str, kwargs: &[(String, QueryValue)]) -> String {
    let body = kwargs
        .iter()
        .map(|(key, value)| {
            format!(
                "{}: {}",
                py_repr(&Value::String(key.clone())),
                value.cache_repr()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("({}, {{{body}}})", py_repr(&Value::String(path.to_owned())))
}

/// 分页参数（`start`、`count` 与签名用的 `ts`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// 条目偏移量；`None` 时发送空值
    pub start: Option<i64>,
    /// 条目数；`None` 时发送空值
    pub count: Option<i64>,
    /// `_ts`；`None` 取模块加载日期
    pub ts: Option<String>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            start: Some(0),
            count: Some(20),
            ts: None,
        }
    }
}

/// 人物作品查询参数（`person_work`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonWorkQuery {
    /// 分页
    pub page: Page,
    /// 排序（`collection`、`time`、`vote`），默认 `time`
    pub sort_by: Option<String>,
    /// 作品集合类型，默认 `影视`
    pub collection_title: Option<String>,
}

impl Default for PersonWorkQuery {
    fn default() -> Self {
        Self {
            page: Page::default(),
            sort_by: Some("time".to_owned()),
            collection_title: Some("影视".to_owned()),
        }
    }
}

/// 豆瓣 Frodo 客户端。
#[derive(Debug, Clone)]
pub struct DoubanApi {
    config: Arc<DoubanConfig>,
    cache: Arc<DoubanCache>,
}

impl DoubanApi {
    /// 由配置与缓存构造。
    #[must_use]
    pub fn new(config: DoubanConfig, cache: Arc<DoubanCache>) -> Self {
        Self {
            config: Arc::new(config),
            cache,
        }
    }

    /// 由部署配置构造（进程内共享缓存）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self::new(
            DoubanConfig::from_settings(settings),
            DoubanCache::shared(settings),
        )
    }

    /// 当前配置。
    #[must_use]
    pub fn config(&self) -> &DoubanConfig {
        &self.config
    }

    /// 清空响应缓存。
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// `_prepare_get_request`：返回完整 URL 与有序查询参数。
    #[must_use]
    pub fn prepare_get(&self, path: &str, kwargs: &[(String, QueryValue)]) -> (String, Params) {
        let req_url = format!("{BASE_URL}{path}");
        let mut params: Params = vec![(
            "apiKey".to_owned(),
            QueryValue::Str(self.config.api_key.clone()),
        )];
        for (key, value) in kwargs {
            dict_set(&mut params, key, value.clone());
        }
        let ts = dict_pop(&mut params, "_ts")
            .unwrap_or_else(|| QueryValue::Str((self.config.call_ts)()));
        dict_set(&mut params, "os_rom", QueryValue::from("android"));
        dict_set(
            &mut params,
            "apiKey",
            QueryValue::Str(self.config.api_key.clone()),
        );
        let sig = sign(&req_url, &ts.text(), "GET");
        dict_set(&mut params, "_ts", ts);
        dict_set(&mut params, "_sig", QueryValue::Str(sig));
        (req_url, params)
    }

    /// `_prepare_post_request`：返回完整 URL 与表单字段（去掉 `_ts`）。
    #[must_use]
    pub fn prepare_post(&self, path: &str, kwargs: &[(String, QueryValue)]) -> (String, Params) {
        let req_url = format!("{API_URL}{path}");
        let mut params: Params = vec![(
            "apikey".to_owned(),
            QueryValue::Str(self.config.api_key2.clone()),
        )];
        for (key, value) in kwargs {
            dict_set(&mut params, key, value.clone());
        }
        dict_pop(&mut params, "_ts");
        (req_url, params)
    }

    fn http(&self, user_agent: &str) -> HttpClient {
        HttpClient::new(ClientOptions {
            ua: Some(user_agent.to_owned()),
            proxy: self.config.proxy.clone(),
            timeout: Some(self.config.timeout),
            http2: true,
            trust_env: false,
            ..ClientOptions::default()
        })
    }

    /// 带缓存的 GET（`__async_invoke`），返回共享对象。
    pub(crate) async fn get_shared(
        &self,
        path: &str,
        kwargs: &[(String, QueryValue)],
    ) -> Result<Option<Shared>, DoubanError> {
        let key = format!("get_{}", cache_key(path, kwargs));
        if !crate::cache::is_fresh()
            && let Some(hit) = self.cache.get.get(&key)
        {
            return Ok(Some(hit));
        }
        let (req_url, params) = self.prepare_get(path, kwargs);
        let index = (self.config.pick_user_agent)(USER_AGENTS.len()).min(USER_AGENTS.len() - 1);
        let full_url = format!("{req_url}?{}", urlencode(&params));
        let response = self
            .http(USER_AGENTS[index])
            .request(Method::GET, &full_url, RequestOptions::default())
            .await;
        self.store(&self.cache.get, &key, response)
    }

    /// 带缓存的 POST（`__async_post`），返回共享对象。
    pub(crate) async fn post_shared(
        &self,
        path: &str,
        kwargs: &[(String, QueryValue)],
    ) -> Result<Option<Shared>, DoubanError> {
        let key = format!("post_{}", cache_key(path, kwargs));
        if !crate::cache::is_fresh()
            && let Some(hit) = self.cache.post.get(&key)
        {
            return Ok(Some(hit));
        }
        let (req_url, params) = self.prepare_post(path, kwargs);
        let options = RequestOptions {
            body: Body::Bytes(urlencode(&params).into_bytes()),
            ..RequestOptions::default()
        };
        let response = self
            .http(&self.config.normal_user_agent)
            .request(Method::POST, &req_url, options)
            .await;
        self.store(&self.cache.post, &key, response)
    }

    fn store(
        &self,
        region: &TlruCache<Shared>,
        key: &str,
        response: Result<mp_http::Response, mp_http::HttpError>,
    ) -> Result<Option<Shared>, DoubanError> {
        let value = match response {
            Ok(response) => {
                let status = response.status().as_u16();
                crate::outage::note_status(status);
                handle_response(Some(status), response.bytes())?
            }
            Err(err) => {
                crate::outage::note();
                tracing::debug!("豆瓣请求失败：{err}");
                None
            }
        };
        Ok(value.map(|value| {
            let shared: Shared = Arc::new(Mutex::new(value));
            region.set(key, shared.clone(), self.cache.ttl);
            shared
        }))
    }

    /// 通用 GET：`path` 为相对 `_base_url` 的路径，`kwargs` 为业务参数（可含 `_ts`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn get(
        &self,
        path: &str,
        kwargs: &[(String, QueryValue)],
    ) -> Result<Option<Value>, DoubanError> {
        Ok(self.get_shared(path, kwargs).await?.as_ref().map(snapshot))
    }

    fn page_kwargs(&self, mut head: Params, page: &Page) -> Params {
        head.push(("start".to_owned(), QueryValue::from(page.start)));
        head.push(("count".to_owned(), QueryValue::from(page.count)));
        head.push((
            "_ts".to_owned(),
            QueryValue::Str(
                page.ts
                    .clone()
                    .unwrap_or_else(|| self.config.load_ts.clone()),
            ),
        ));
        head
    }

    async fn search_like(
        &self,
        name: &str,
        head: Params,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        let kwargs = self.page_kwargs(head, page);
        self.get(url(name), &kwargs).await
    }

    /// 关键字搜索（`/search/weixin`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn search(&self, keyword: &str, page: &Page) -> Result<Option<Value>, DoubanError> {
        self.search_like("search", vec![("q".to_owned(), keyword.into())], page)
            .await
    }

    /// 电影搜索（`/search/movie`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_search(
        &self,
        keyword: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.search_like("movie_search", vec![("q".to_owned(), keyword.into())], page)
            .await
    }

    /// 电视剧搜索（Python 路径同电影搜索：`/search/movie`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_search(
        &self,
        keyword: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.search_like("tv_search", vec![("q".to_owned(), keyword.into())], page)
            .await
    }

    /// 图书搜索（`/search/book`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn book_search(
        &self,
        keyword: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.search_like("book_search", vec![("q".to_owned(), keyword.into())], page)
            .await
    }

    /// 小组搜索（`/search/group`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn group_search(
        &self,
        keyword: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.search_like("group_search", vec![("q".to_owned(), keyword.into())], page)
            .await
    }

    /// 人物搜索（`/search/subjects?type=person`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn person_search(
        &self,
        keyword: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        let head = vec![
            ("type".to_owned(), QueryValue::from("person")),
            ("q".to_owned(), keyword.into()),
        ];
        self.search_like("search_subject", head, page).await
    }

    pub(crate) async fn detail_shared(
        &self,
        name: &str,
        id: &str,
    ) -> Result<Option<Shared>, DoubanError> {
        match fill(name, id) {
            Some(path) => self.get_shared(&path, &[]).await,
            None => Ok(None),
        }
    }

    /// 电影详情（`/movie/{id}`，`_ts` 为调用时日期）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_detail(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("movie_detail", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    /// 电影演职员（`/movie/{id}/celebrities`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_celebrities(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("movie_celebrities", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    /// 电视剧详情（`/tv/{id}`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_detail(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("tv_detail", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    /// 电视剧演职员（`/tv/{id}/celebrities`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_celebrities(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("tv_celebrities", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    /// 图书详情（`/book/{id}`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn book_detail(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("book_detail", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    /// 豆列详情（`/doulist/{id}`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn doulist_detail(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("doulist", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    /// 人物详情（`/elessar/subject/{id}`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn person_detail(&self, subject_id: &str) -> Result<Option<Value>, DoubanError> {
        Ok(self
            .detail_shared("person_detail", subject_id)
            .await?
            .as_ref()
            .map(snapshot))
    }

    async fn paged(&self, name: &str, id: &str, page: &Page) -> Result<Option<Value>, DoubanError> {
        let Some(path) = fill(name, id) else {
            return Ok(None);
        };
        let kwargs = self.page_kwargs(Vec::new(), page);
        self.get(&path, &kwargs).await
    }

    /// 豆列条目（`/doulist/{id}/items`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn doulist_items(
        &self,
        subject_id: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.paged("doulist_items", subject_id, page).await
    }

    /// 电影推荐（`/movie/{id}/recommendations`，可能返回数组）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_recommendations(
        &self,
        subject_id: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.paged("movie_recommendations", subject_id, page).await
    }

    /// 电视剧推荐（`/tv/{id}/recommendations`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_recommendations(
        &self,
        subject_id: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.paged("tv_recommendations", subject_id, page).await
    }

    /// 电影剧照（`/movie/{id}/photos`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_photos(
        &self,
        subject_id: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.paged("movie_photos", subject_id, page).await
    }

    /// 电视剧剧照（`/tv/{id}/photos`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_photos(
        &self,
        subject_id: &str,
        page: &Page,
    ) -> Result<Option<Value>, DoubanError> {
        self.paged("tv_photos", subject_id, page).await
    }

    /// 人物作品集合（`/elessar/work_collections/{id}/works`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn person_work(
        &self,
        subject_id: &str,
        query: &PersonWorkQuery,
    ) -> Result<Option<Value>, DoubanError> {
        let Some(path) = fill("person_work", subject_id) else {
            return Ok(None);
        };
        let head = vec![
            (
                "sortby".to_owned(),
                QueryValue::from_option_str(query.sort_by.as_deref()),
            ),
            (
                "collection_title".to_owned(),
                QueryValue::from_option_str(query.collection_title.as_deref()),
            ),
        ];
        let kwargs = self.page_kwargs(head, &query.page);
        self.get(&path, &kwargs).await
    }

    pub(crate) async fn imdbid_shared(
        &self,
        imdbid: &str,
        ts: Option<&str>,
    ) -> Result<Option<Shared>, DoubanError> {
        let Some(path) = fill("imdbid", imdbid) else {
            return Ok(None);
        };
        let ts = ts.map_or_else(|| self.config.load_ts.clone(), str::to_owned);
        self.post_shared(&path, &[("_ts".to_owned(), QueryValue::Str(ts))])
            .await
    }

    /// `IMDb` 标识查询（POST `/movie/imdb/{imdbid}`；`ts` 只参与缓存键，不发送）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn imdbid(
        &self,
        imdbid: &str,
        ts: Option<&str>,
    ) -> Result<Option<Value>, DoubanError> {
        Ok(self.imdbid_shared(imdbid, ts).await?.as_ref().map(snapshot))
    }
}

impl DoubanApi {
    /// 连通性探测（`DoubanModule.test`）：同步 `RequestUtils` 请求豆瓣电影首页，取得任意 HTTP 响应即可。
    pub(crate) async fn http_test(&self) -> bool {
        let http = HttpClient::new(ClientOptions {
            proxy: self.config.proxy.clone(),
            ..ClientOptions::default()
        });
        http.request(
            Method::GET,
            "https://movie.douban.com/",
            RequestOptions::default(),
        )
        .await
        .is_ok()
    }
}

impl QueryValue {
    fn from_option_str(value: Option<&str>) -> Self {
        value.map_or(Self::None, Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_stay_in_one_path_segment() {
        assert_eq!(fill("movie_detail", "123").as_deref(), Some("/movie/123"));
        assert_eq!(
            fill("tv_celebrities", "1/../../x?apiKey=y#z").as_deref(),
            Some("/tv/1%2F..%2F..%2Fx%3FapiKey%3Dy%23z/celebrities")
        );
        assert_eq!(fill("movie_detail", ".."), None);
        assert_eq!(fill("person_work", ""), None);
    }

    #[test]
    fn known_signature() {
        assert_eq!(
            sign(
                "https://frodo.douban.com/api/v2/movie/123",
                "20261017",
                "GET"
            ),
            "8yExvTiaclGFwomN18sCsMQJt2c="
        );
        assert_eq!(
            url_path("https://frodo.douban.com/api/v2/movie/1;param/x;y"),
            "/api/v2/movie/1;param/x"
        );
        assert_eq!(url_path("https://frodo.douban.com"), "");
        assert_eq!(USER_AGENTS.len(), 3);
    }
}
