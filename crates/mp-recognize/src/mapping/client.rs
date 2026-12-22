//! 中心服务的共享关系客户端（Python `app/adapters/external/mapping.py` 的 `MediaMappingClient`）。
//!
//! 发往外部的内容：
//! - 查询：`GET {MP_SERVER_HOST}/recognize/mapping?media_source=&media_id=&type=&season=`（没有值的参数不带）；
//! - 上报：`POST` 同一地址，JSON 为 [`MediaMapping`] 的七个字段（来源、标识、类型、季号与 TMDB 的标识、类型、季号）。
//!
//! 两者只带 `Content-Type: application/json`，不带安装实例标识、用户信息或标题。`MP_SERVER_HOST` 为空或
//! `MEDIA_RECOGNIZE_SHARE` 关闭时完全不发请求；开关在每次调用时读取。
//!
//! 有界缓存、在途合并、全局冷却与总超时保证中心服务故障时不拖慢详情页和订阅转换。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use mp_http::{Body, ClientOptions, HttpClient, Method, RequestOptions, Verify};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};

use super::tasks::BackgroundTasks;
use super::{BoxFuture, MappingKind, MediaMapping, MediaMappingPort, MediaMappingQuery};

/// 中心服务的关系接口路径。
pub const MAPPING_PATH: &str = "/recognize/mapping";
/// 一次查询的总时限（含解析、建连、读取与重试）。
pub const QUERY_TIMEOUT: Duration = Duration::from_millis(800);
/// 一次上报的总时限。
pub const REPORT_TIMEOUT: Duration = Duration::from_millis(500);
/// 命中的缓存时长。
pub const POSITIVE_TTL: Duration = Duration::from_hours(1);
/// 未命中的缓存时长。
pub const NEGATIVE_TTL: Duration = Duration::from_mins(10);
/// 故障后的全局冷却时长。
pub const FAILURE_TTL: Duration = Duration::from_secs(30);
/// 缓存条数上限。
pub const CACHE_LIMIT: usize = 4096;
/// 查询与上报合计的在途上限。
pub const INFLIGHT_LIMIT: usize = 8;

/// 客户端用到的部署配置，每次调用读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingConfig {
    /// `MP_SERVER_HOST`
    pub server_host: String,
    /// `MEDIA_RECOGNIZE_SHARE`
    pub enabled: bool,
    /// `PROXY`
    pub proxy: Option<String>,
}

impl MappingConfig {
    /// 由部署配置构造。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            server_host: settings.mp_server_host.clone(),
            enabled: settings.media_recognize_share,
            proxy: mp_http::proxy_from_settings(settings),
        }
    }

    /// 关系接口地址；未启用时为 `None`。
    #[must_use]
    pub fn url(&self) -> Option<String> {
        let host = mp_config::py_strip(&self.server_host).trim_end_matches('/');
        (self.enabled && !host.is_empty()).then(|| format!("{host}{MAPPING_PATH}"))
    }
}

/// 配置来源。
pub type ConfigSource = Arc<dyn Fn() -> MappingConfig + Send + Sync>;

/// 在途查询的结果；发送端丢弃（查询被取消）时等待方得到 `None`。
type Completion = watch::Receiver<Option<Option<MediaMapping>>>;

#[derive(Debug, Default)]
struct State {
    cache: IndexMap<String, (Instant, Option<MediaMapping>)>,
    /// 查询与上报共用的在途键
    inflight: HashSet<String>,
    queries: HashMap<String, Completion>,
    retry_at: Option<Instant>,
}

impl State {
    fn remember(&mut self, key: &str, value: Option<MediaMapping>, ttl: Duration) {
        self.cache.shift_remove(key);
        self.cache
            .insert(key.to_owned(), (Instant::now() + ttl, value));
        while self.cache.len() > CACHE_LIMIT {
            self.cache.shift_remove_index(0);
        }
    }

    /// 未过期的缓存（外层 `None` 表示没有缓存），命中时移到最近使用。
    #[allow(clippy::option_option)] // 外层表示是否有缓存，内层是缓存的“没有关系”
    fn cached(&mut self, key: &str) -> Option<Option<MediaMapping>> {
        let index = self.cache.get_index_of(key)?;
        if self.cache[index].0 <= Instant::now() {
            return None;
        }
        let last = self.cache.len() - 1;
        self.cache.move_index(index, last);
        Some(self.cache[last].1.clone())
    }

    fn cooling(&self) -> bool {
        self.retry_at.is_some_and(|at| Instant::now() < at)
    }

    /// 是否可以再发一个请求。
    fn available(&self, key: &str) -> bool {
        !self.cooling() && !self.inflight.contains(key) && self.inflight.len() < INFLIGHT_LIMIT
    }
}

struct Inner {
    config: ConfigSource,
    state: Mutex<State>,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 总时限内完成一次请求并校验响应；失败进入全局冷却并返回 `None`。
    async fn request(
        &self,
        url: &str,
        proxy: Option<String>,
        payload: Payload<'_>,
    ) -> Option<MediaMapping> {
        let limit = match payload {
            Payload::Query(_) => QUERY_TIMEOUT,
            Payload::Report(_) => REPORT_TIMEOUT,
        };
        if let Ok(Ok(item)) = timeout(limit, send(url, proxy, payload, limit)).await {
            return item;
        }
        self.state().retry_at = Some(Instant::now() + FAILURE_TTL);
        None
    }
}

/// 请求内容。
#[derive(Clone, Copy)]
enum Payload<'a> {
    Query(&'a MediaMappingQuery),
    Report(&'a MediaMapping),
}

/// 响应无效：状态码、JSON、业务码或关系字段不符合协议。
struct InvalidResponse;

async fn send(
    url: &str,
    proxy: Option<String>,
    payload: Payload<'_>,
    limit: Duration,
) -> Result<Option<MediaMapping>, InvalidResponse> {
    let client = HttpClient::new(ClientOptions {
        content_type: Some("application/json".to_owned()),
        proxy,
        timeout: Some(limit),
        verify: Verify::System,
        follow_redirects: false,
        http2: false,
        ..ClientOptions::default()
    });
    let (method, options) = match payload {
        Payload::Query(query) => (
            Method::GET,
            RequestOptions {
                params: query_params(query),
                // Python 构造客户端时关闭了重定向，但 `get_res` 的缺省参数又打开了它。
                follow_redirects: Some(true),
                ..RequestOptions::default()
            },
        ),
        Payload::Report(mapping) => (
            Method::POST,
            RequestOptions {
                body: Body::Json(mapping.to_value()),
                ..RequestOptions::default()
            },
        ),
    };
    let response = client
        .request(method, url, options)
        .await
        .map_err(|_| InvalidResponse)?;
    if response.status().as_u16() != 200 {
        return Err(InvalidResponse);
    }
    let body: Value = response.json().map_err(|_| InvalidResponse)?;
    // Python 用 `!= 0` 比较业务码，`False` 与 `0.0` 也算 0。
    let succeeded = match body.get("code") {
        Some(Value::Bool(flag)) => !flag,
        Some(code) => code.as_f64() == Some(0.0),
        None => false,
    };
    let data = body.get("data").and_then(Value::as_object);
    match data.filter(|_| succeeded).map(|data| data.get("item")) {
        None => Err(InvalidResponse),
        Some(None | Some(Value::Null)) => Ok(None),
        Some(Some(item)) => MediaMapping::from_value(item)
            .map(Some)
            .ok_or(InvalidResponse),
    }
}

/// 查询参数，没有值的字段不发送。
fn query_params(query: &MediaMappingQuery) -> Vec<(String, String)> {
    [
        ("media_source", Some(query.media_source().to_owned())),
        ("media_id", Some(query.media_id().to_owned())),
        (
            "type",
            query
                .kind()
                .map(|kind: MappingKind| kind.as_str().to_owned()),
        ),
        ("season", query.season().map(|season| season.to_string())),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_owned(), value?)))
    .collect()
}

/// 释放在途名额；请求正常结束或被取消都会执行。
struct Inflight<'a> {
    inner: &'a Inner,
    key: &'a str,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        state.inflight.remove(self.key);
        state.queries.remove(self.key);
    }
}

/// 中心服务的共享关系客户端；进程内共用一个实例，缓存与冷却才能对所有调用方生效。
#[derive(Clone)]
pub struct MediaMappingClient {
    inner: Arc<Inner>,
    tasks: BackgroundTasks,
}

impl std::fmt::Debug for MediaMappingClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaMappingClient").finish_non_exhaustive()
    }
}

impl MediaMappingClient {
    /// 由配置来源与后台任务登记构造。
    #[must_use]
    pub fn new(config: ConfigSource, tasks: BackgroundTasks) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(State::default()),
            }),
            tasks,
        }
    }

    async fn lookup(&self, query: &MediaMappingQuery) -> Option<MediaMapping> {
        let config = (self.inner.config)();
        let url = config.url()?;
        let key = format!("{url}:{}", query.cache_key());
        let (sender, pending) = {
            let mut state = self.inner.state();
            if let Some(cached) = state.cached(&key) {
                return cached;
            }
            if let Some(pending) = state.queries.get(&key) {
                (None, pending.clone())
            } else {
                if !state.available(&key) {
                    return None;
                }
                let (sender, receiver) = watch::channel(None);
                state.inflight.insert(key.clone());
                state.queries.insert(key.clone(), receiver.clone());
                (Some(sender), receiver)
            }
        };
        let Some(sender) = sender else {
            return wait_pending(pending).await;
        };
        let flight = Inflight {
            inner: &self.inner,
            key: &key,
        };
        let result = self
            .inner
            .request(&url, config.proxy, Payload::Query(query))
            .await
            .filter(|mapping| mapping.matches(query));
        {
            let mut state = self.inner.state();
            let ttl = if state.cooling() {
                FAILURE_TTL
            } else if result.is_some() {
                POSITIVE_TTL
            } else {
                NEGATIVE_TTL
            };
            state.remember(&key, result.clone(), ttl);
        }
        drop(flight);
        let _ = sender.send(Some(result.clone()));
        result
    }
}

/// 等待同键的在途查询；等待方放弃不影响查询本身。
async fn wait_pending(mut pending: Completion) -> Option<MediaMapping> {
    let result = timeout(QUERY_TIMEOUT, pending.wait_for(Option::is_some)).await;
    result.ok()?.ok()?.clone().flatten()
}

impl MediaMappingPort for MediaMappingClient {
    fn query<'a>(&'a self, query: &'a MediaMappingQuery) -> BoxFuture<'a, Option<MediaMapping>> {
        Box::pin(self.lookup(query))
    }

    fn share(&self, mapping: MediaMapping) {
        let config = (self.inner.config)();
        let Some(url) = config.url() else {
            return;
        };
        let key = format!("{url}:{}", mapping.query().cache_key());
        {
            let mut state = self.inner.state();
            state.remember(&key, Some(mapping.clone()), POSITIVE_TTL);
            if !state.available(&key) {
                return;
            }
            state.inflight.insert(key.clone());
        }
        let inner = Arc::clone(&self.inner);
        let report_key = key.clone();
        let spawned = self.tasks.spawn(async move {
            let _flight = Inflight {
                inner: &inner,
                key: &report_key,
            };
            let confirmed = inner
                .request(&url, config.proxy, Payload::Report(&mapping))
                .await;
            let mut state = inner.state();
            // 服务器已有不同关系时以它为准；上报失败保留本地结果。
            if !state.cooling() {
                let ttl = if confirmed.is_some() {
                    POSITIVE_TTL
                } else {
                    NEGATIVE_TTL
                };
                state.remember(&report_key, confirmed, ttl);
            }
        });
        if !spawned {
            self.inner.state().inflight.remove(&key);
        }
    }
}
