//! qBittorrent Web API 客户端：`qbittorrent-api` 2026.6.0 中 MoviePilot 用到的部分。
//!
//! 请求生命周期与库一致：
//!
//! - 基础地址在首次请求时按 `host`/`port` 构造（未写协议时先用 HEAD 探测 HTTP/HTTPS），构造后
//!   重建会话；
//! - 非 `auth` 命名空间的请求收到 403 时登录一次再重放（`_auth_request`）；
//! - 每次请求最多两次尝试：5xx 与连接类错误在重建上下文（基础地址与会话，会话 Cookie 随之丢弃）
//!   后重试一次，其余 4xx 与响应解析错误立即返回（`_request_manager`）；
//! - 声明了引入版本的接口每次都先查询 `app/webapiVersion`，低于引入版本时返回 `None`。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mp_http::{
    Body, ClientOptions, HttpClient, HttpError, Method, RequestOptions, Response, Verify,
};
use serde_json::{Map, Value};

use super::encode::{self, FormField};
use super::error::ApiError;
use super::version;
use crate::pyfmt::{py_str, truthy};
use crate::pyurl::{self, ParseResult};

/// 客户端选项（`qbittorrentapi.Client(...)` 的参数）。
#[derive(Debug, Clone)]
pub struct ApiOptions {
    /// 主机（可含协议、端口和路径）
    pub host: String,
    /// 端口原文（`str(port)`），主机未带端口时追加
    pub port: Option<String>,
    /// 用户名（`None` 已归一为空串）
    pub username: String,
    /// 密码（`None` 已归一为空串）
    pub password: String,
    /// 每个请求都带的额外请求头（`EXTRA_HEADERS`）
    pub extra_headers: Vec<(String, String)>,
    /// 主机写了协议时直接采用，不做 HEAD 探测（`FORCE_SCHEME_FROM_HOST`）
    pub force_scheme_from_host: bool,
    /// 建连超时
    pub connect_timeout: Duration,
    /// 读取超时
    pub read_timeout: Duration,
    /// 是否读取 `HTTP(S)_PROXY` 等环境变量（requests 的 `trust_env`）
    pub trust_env: bool,
}

/// 请求失败：库能识别的 API 错误，或其余异常（连接、地址解析等，可重试）。
enum Failure {
    Api(ApiError),
    Other(String),
}

/// 一次 API 调用。
struct Call {
    method: Method,
    namespace: &'static str,
    name: &'static str,
    data: Vec<FormField>,
    files: Vec<(String, Vec<u8>)>,
    version_introduced: Option<&'static str>,
}

impl Call {
    fn get(namespace: &'static str, name: &'static str) -> Self {
        Self {
            method: Method::GET,
            namespace,
            name,
            data: Vec::new(),
            files: Vec::new(),
            version_introduced: None,
        }
    }

    fn post(namespace: &'static str, name: &'static str, data: Vec<FormField>) -> Self {
        Self {
            method: Method::POST,
            data,
            ..Self::get(namespace, name)
        }
    }

    fn since(mut self, version: &'static str) -> Self {
        self.version_introduced = Some(version);
        self
    }
}

#[derive(Default)]
struct State {
    base_url: Option<String>,
    session: Option<Arc<HttpClient>>,
}

/// `torrents/add` 的响应：旧版文本或 5.x 的添加结果对象（`TorrentsAddedMetadata`）。
#[derive(Debug, Clone, PartialEq)]
pub enum AddResponse {
    /// 非 JSON 响应原文（如 `Ok.`、`Fails.`）
    Text(String),
    /// JSON 对象
    Metadata(Map<String, Value>),
}

impl AddResponse {
    /// 转为 JSON 值（文本为字符串）。
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Text(text) => Value::String(text.clone()),
            Self::Metadata(map) => Value::Object(map.clone()),
        }
    }
}

/// `torrents_add` 的参数，值语义同 Python（`Null` 即 `None`，不发送）。
#[derive(Debug, Clone, Default)]
#[allow(missing_docs)]
pub struct TorrentsAddParams {
    pub urls: Value,
    pub torrent_files: Vec<Vec<u8>>,
    pub save_path: Value,
    pub cookie: Value,
    pub category: Value,
    pub is_skip_checking: Value,
    pub is_paused: Value,
    pub is_root_folder: Value,
    pub rename: Value,
    pub upload_limit: Value,
    pub download_limit: Value,
    pub use_auto_torrent_management: Value,
    pub is_sequential_download: Value,
    pub is_first_last_piece_priority: Value,
    pub tags: Value,
    pub content_layout: Value,
    pub ratio_limit: Value,
    pub seeding_time_limit: Value,
    pub download_path: Value,
    pub use_download_path: Value,
    pub stop_condition: Value,
    pub add_to_top_of_queue: Value,
    pub inactive_seeding_time_limit: Value,
    pub share_limit_action: Value,
    pub ssl_certificate: Value,
    pub ssl_private_key: Value,
    pub ssl_dh_params: Value,
    pub is_stopped: Value,
    pub forced: Value,
    /// 其余关键字参数，原样追加为表单字段（`**kwargs`）
    pub extra: Vec<(String, Value)>,
}

impl TorrentsAddParams {
    /// 按 Python 关键字参数名设置命名参数；不是命名参数时返回 `false`。
    pub fn set_named(&mut self, name: &str, value: Value) -> bool {
        let slot = match name {
            "is_skip_checking" => &mut self.is_skip_checking,
            "is_root_folder" => &mut self.is_root_folder,
            "rename" => &mut self.rename,
            "upload_limit" => &mut self.upload_limit,
            "download_limit" => &mut self.download_limit,
            "content_layout" => &mut self.content_layout,
            "ratio_limit" => &mut self.ratio_limit,
            "seeding_time_limit" => &mut self.seeding_time_limit,
            "download_path" => &mut self.download_path,
            "use_download_path" => &mut self.use_download_path,
            "stop_condition" => &mut self.stop_condition,
            "add_to_top_of_queue" => &mut self.add_to_top_of_queue,
            "inactive_seeding_time_limit" => &mut self.inactive_seeding_time_limit,
            "share_limit_action" => &mut self.share_limit_action,
            "ssl_certificate" => &mut self.ssl_certificate,
            "ssl_private_key" => &mut self.ssl_private_key,
            "ssl_dh_params" => &mut self.ssl_dh_params,
            "is_stopped" => &mut self.is_stopped,
            "forced" => &mut self.forced,
            _ => return false,
        };
        *slot = value;
        true
    }
}

/// `torrents_info` 的筛选参数。
#[derive(Debug, Clone, Default)]
pub struct TorrentsInfoQuery {
    /// 状态筛选（`status_filter`），`stopped`/`paused`、`running`/`resumed` 按服务端版本互换
    pub status_filter: Option<String>,
    /// 分类
    pub category: Option<String>,
    /// 哈希（字符串或列表，列表以 `|` 连接）
    pub torrent_hashes: Value,
    /// 标签
    pub tag: Option<String>,
}

/// qBittorrent Web API 客户端。
#[derive(Debug)]
pub struct QbApi {
    options: ApiOptions,
    state: Mutex<StateCell>,
}

/// `State` 不实现 `Debug`（内含客户端），单独包一层。
struct StateCell(State);

impl std::fmt::Debug for StateCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("base_url", &self.0.base_url)
            .finish_non_exhaustive()
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn is_ssl_error(error: &HttpError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        let text = err.to_string().to_ascii_lowercase();
        if text.contains("tls") || text.contains("ssl") || text.contains("certificate") {
            return true;
        }
        current = err.source();
    }
    false
}

impl QbApi {
    /// 创建客户端，不发起请求。
    #[must_use]
    pub fn new(options: ApiOptions) -> Self {
        Self {
            options,
            state: Mutex::new(StateCell(State::default())),
        }
    }

    /// 客户端选项。
    #[must_use]
    pub fn options(&self) -> &ApiOptions {
        &self.options
    }

    fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner).0)
    }

    /// `_initialize_context`：丢弃基础地址与会话（含登录 Cookie）。
    pub fn initialize_context(&self) {
        self.with_state(|state| *state = State::default());
    }

    fn reset_session(&self) {
        self.with_state(|state| state.session = None);
    }

    /// 当前会话（`requests.Session`），不存在时新建。
    fn session(&self) -> Arc<HttpClient> {
        self.with_state(|state| {
            state
                .session
                .get_or_insert_with(|| {
                    Arc::new(HttpClient::new(ClientOptions {
                        headers: Some(Vec::new()),
                        timeout: Some(self.options.read_timeout),
                        connect_timeout: Some(self.options.connect_timeout),
                        follow_redirects: true,
                        http2: false,
                        trust_env: self.options.trust_env,
                        persist_cookies: true,
                        // requests 默认校验证书（`VERIFY_WEBUI_CERTIFICATE=True`）
                        verify: Verify::System,
                        ..ClientOptions::default()
                    }))
                })
                .clone()
        })
    }

    /// `QbittorrentURL.build_base_url`。
    async fn base_url(&self) -> Result<String, String> {
        if let Some(url) = self.with_state(|state| state.base_url.clone()) {
            return Ok(url);
        }
        let host = &self.options.host;
        let lower = host.to_lowercase();
        let host =
            if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("//")
            {
                host.clone()
            } else {
                format!("//{host}")
            };
        let mut base = pyurl::urlparse(&host).map_err(|e| e.0)?;
        let user_scheme = base.scheme.clone();
        let default_scheme = if user_scheme.is_empty() {
            "http"
        } else {
            user_scheme.as_str()
        };
        let alt_scheme = if default_scheme == "http" {
            "https"
        } else {
            "http"
        };
        if let Some(port) = &self.options.port
            && base.port().map_err(|e| e.0)?.unwrap_or(0) == 0
        {
            base.netloc = format!("{}:{port}", base.netloc);
        }
        if user_scheme.is_empty() || !self.options.force_scheme_from_host {
            let scheme = self
                .detect_scheme(&base, default_scheme.to_owned(), alt_scheme)
                .await;
            base.scheme = scheme;
        }
        let mut url = base.geturl();
        if !url.ends_with('/') {
            url.push('/');
        }
        self.reset_session();
        self.with_state(|state| state.base_url = Some(url.clone()));
        Ok(url)
    }

    /// `QbittorrentURL.detect_scheme`：依次 HEAD 两种协议，以首个得到响应的最终地址协议为准。
    async fn detect_scheme(&self, base: &ParseResult, default: String, alt: &str) -> String {
        let mut prefer_https = false;
        for scheme in [default, alt.to_owned()] {
            let url = ParseResult {
                scheme,
                ..base.clone()
            }
            .geturl();
            let result = self
                .session()
                .request(
                    Method::HEAD,
                    &url,
                    RequestOptions {
                        headers: Some(self.options.extra_headers.clone()),
                        ..RequestOptions::default()
                    },
                )
                .await;
            match result {
                Ok(response) => return response.url().scheme().to_owned(),
                Err(err) if is_ssl_error(&err) => prefer_https = true,
                Err(err) => tracing::debug!("探测 qBittorrent 协议失败：{err}"),
            }
        }
        if prefer_https { "https" } else { "http" }.to_owned()
    }

    /// `_request`：发送一次请求并按状态码抛错。
    async fn request(&self, call: &Call) -> Result<Response, Failure> {
        let base = self.base_url().await.map_err(Failure::Other)?;
        let url = pyurl::urljoin_path(&base, &format!("api/v2/{}/{}", call.namespace, call.name))
            .map_err(|e| Failure::Other(e.0))?;
        let session = self.session();
        let mut headers = self.options.extra_headers.clone();
        let body = if call.method == Method::POST {
            let (content_type, bytes) = if !call.files.is_empty() {
                let boundary = encode::new_boundary();
                (
                    Some(format!("multipart/form-data; boundary={boundary}")),
                    encode::multipart(&call.data, &call.files, &boundary),
                )
            } else if !call.data.is_empty() {
                (
                    Some("application/x-www-form-urlencoded".to_owned()),
                    encode::urlencode(&call.data).into_bytes(),
                )
            } else {
                (None, Vec::new())
            };
            if let Some(content_type) = content_type {
                headers.push(("Content-Type".to_owned(), content_type));
            }
            if bytes.is_empty() {
                headers.push(("Content-Length".to_owned(), "0".to_owned()));
            }
            Body::Bytes(bytes)
        } else {
            Body::Empty
        };
        let response = session
            .request(
                call.method.clone(),
                &url,
                RequestOptions {
                    headers: Some(headers),
                    body,
                    ..RequestOptions::default()
                },
            )
            .await
            .map_err(|e| Failure::Other(e.to_string()))?;
        let status = response.status().as_u16();
        if status >= 400 {
            return Err(Failure::Api(ApiError::Http {
                status,
                text: response.text(),
            }));
        }
        Ok(response)
    }

    /// `_request_manager`。
    async fn request_manager(&self, call: &Call) -> Result<Option<Response>, ApiError> {
        if let Some(introduced) = call.version_introduced {
            let current = self.app_web_api_version().await?;
            if !version::at_least(&current, introduced)? {
                tracing::debug!(
                    "qBittorrent 接口 {}/{} 自 Web API v{introduced} 起才可用",
                    call.namespace,
                    call.name
                );
                return Ok(None);
            }
        }
        for attempt in 0..2 {
            match self.request(call).await {
                Ok(response) => return Ok(Some(response)),
                Err(Failure::Api(err)) => {
                    if !err.is_server_error() || attempt == 1 {
                        return Err(err);
                    }
                }
                Err(Failure::Other(message)) => {
                    if attempt == 1 {
                        return Err(ApiError::Connection(message));
                    }
                }
            }
            tracing::debug!("qBittorrent 请求重试第 {} 次", attempt + 1);
            self.initialize_context();
        }
        unreachable!("两次尝试内必定返回")
    }

    /// `_auth_request`：403 时（`auth` 命名空间除外）登录后重放一次。
    fn auth_request<'a>(
        &'a self,
        call: &'a Call,
    ) -> BoxFuture<'a, Result<Option<Response>, ApiError>> {
        Box::pin(async move {
            match self.request_manager(call).await {
                Err(ApiError::Http { status: 403, .. }) if call.namespace != "auth" => {
                    tracing::debug!("qBittorrent 登录可能已过期，重新登录");
                    self.auth_log_in().await?;
                    self.request_manager(call).await
                }
                other => other,
            }
        })
    }

    async fn required(&self, call: Call) -> Result<Response, ApiError> {
        self.auth_request(&call)
            .await?
            .ok_or_else(|| ApiError::Parse("接口不受当前版本支持".to_owned()))
    }

    async fn json(&self, call: Call) -> Result<Value, ApiError> {
        let response = self.required(call).await?;
        serde_json::from_str(&response.text())
            .map_err(|e| ApiError::Parse(format!("Exception during response parsing. Error: {e}")))
    }

    async fn dict(&self, call: Call) -> Result<Map<String, Value>, ApiError> {
        match self.json(call).await? {
            Value::Object(map) => Ok(map),
            other => Err(ApiError::Parse(format!(
                "Exception during response parsing. Error: 期望 JSON 对象，得到 {}",
                py_str(&other)
            ))),
        }
    }

    async fn list(&self, call: Call) -> Result<Vec<Value>, ApiError> {
        to_list(self.json(call).await?)
    }

    async fn int(&self, call: Call) -> Result<i128, ApiError> {
        let text = self.required(call).await?.text();
        mp_config::parse_py_int(&text).ok_or_else(|| {
            ApiError::Parse(format!(
                "Exception during response parsing. Error: ValueError(\"invalid literal for int() with base 10: {}\")",
                mp_config::str_repr(&text)
            ))
        })
    }

    async fn none(&self, call: Call) -> Result<(), ApiError> {
        self.auth_request(&call).await.map(|_| ())
    }

    /// `auth_log_in`：重建上下文后用户名密码登录；401 或响应非 `Ok.`/空为 `LoginFailed`。
    pub async fn auth_log_in(&self) -> Result<(), ApiError> {
        self.initialize_context();
        let call = Call::post(
            "auth",
            "login",
            vec![
                encode::text("username", self.options.username.clone()),
                encode::text("password", self.options.password.clone()),
            ],
        );
        match self.auth_request(&call).await {
            Err(ApiError::Http { status: 401, .. }) => Err(ApiError::LoginFailed),
            Err(err) => Err(err),
            Ok(response) => {
                let text = response.map(|r| r.text()).unwrap_or_default();
                if text.is_empty() || text == "Ok." {
                    Ok(())
                } else {
                    Err(ApiError::LoginFailed)
                }
            }
        }
    }

    /// `app_version`。
    pub async fn app_version(&self) -> Result<String, ApiError> {
        Ok(self.required(Call::get("app", "version")).await?.text())
    }

    /// `app_web_api_version`。
    pub async fn app_web_api_version(&self) -> Result<String, ApiError> {
        Ok(self
            .required(Call::get("app", "webapiVersion"))
            .await?
            .text())
    }

    /// `app_preferences`。
    pub async fn app_preferences(&self) -> Result<Map<String, Value>, ApiError> {
        self.dict(Call::get("app", "preferences")).await
    }

    /// `app_set_preferences`：`json=` 为紧凑 JSON（`ensure_ascii=True`）。
    pub async fn app_set_preferences(&self, prefs: &Value) -> Result<(), ApiError> {
        self.none(Call::post(
            "app",
            "setPreferences",
            vec![encode::text("json", compact_json(prefs))],
        ))
        .await
    }

    /// `app_cookies`（Web API 2.11.3 起），版本不支持时为 `None`。
    pub async fn app_cookies(&self) -> Result<Option<Vec<Value>>, ApiError> {
        match self
            .auth_request(&Call::get("app", "cookies").since("2.11.3"))
            .await?
        {
            None => Ok(None),
            Some(response) => {
                let value = serde_json::from_str(&response.text()).map_err(|e| {
                    ApiError::Parse(format!("Exception during response parsing. Error: {e}"))
                })?;
                to_list(value).map(Some)
            }
        }
    }

    /// `app_set_cookies`（Web API 2.11.3 起）。
    pub async fn app_set_cookies(&self, cookies: &[Value]) -> Result<(), ApiError> {
        self.none(
            Call::post(
                "app",
                "setCookies",
                vec![encode::text(
                    "cookies",
                    compact_json(&Value::Array(cookies.to_vec())),
                )],
            )
            .since("2.11.3"),
        )
        .await
    }

    /// `transfer_info`。
    pub async fn transfer_info(&self) -> Result<Map<String, Value>, ApiError> {
        self.dict(Call::get("transfer", "info")).await
    }

    /// `transfer_download_limit`（字节/秒）。
    pub async fn transfer_download_limit(&self) -> Result<i128, ApiError> {
        self.int(Call::get("transfer", "downloadLimit")).await
    }

    /// `transfer_upload_limit`（字节/秒）。
    pub async fn transfer_upload_limit(&self) -> Result<i128, ApiError> {
        self.int(Call::get("transfer", "uploadLimit")).await
    }

    /// `transfer_set_download_limit`。
    pub async fn transfer_set_download_limit(&self, limit: &Value) -> Result<(), ApiError> {
        self.none(Call::post(
            "transfer",
            "setDownloadLimit",
            vec![encode::field("limit", limit)],
        ))
        .await
    }

    /// `transfer_set_upload_limit`。
    pub async fn transfer_set_upload_limit(&self, limit: &Value) -> Result<(), ApiError> {
        self.none(Call::post(
            "transfer",
            "setUploadLimit",
            vec![encode::field("limit", limit)],
        ))
        .await
    }

    /// 状态筛选需要按版本改名时查询 Web API 版本（>= 2.11.0 为 `stopped`/`running`）。
    async fn is_post_2_11(&self) -> Result<bool, ApiError> {
        Ok(version::at_least(
            &self.app_web_api_version().await?,
            "2.11.0",
        )?)
    }

    /// `torrents_info`：任务列表，`reannounce` 字段改名为 `reannounce_in`。
    pub async fn torrents_info(&self, query: &TorrentsInfoQuery) -> Result<Vec<Value>, ApiError> {
        let mut status = query.status_filter.clone();
        if let Some(filter) = status.as_deref()
            && matches!(filter, "stopped" | "paused" | "running" | "resumed")
        {
            let post = self.is_post_2_11().await?;
            status = Some(
                match (filter, post) {
                    ("stopped", false) => "paused",
                    ("paused", true) => "stopped",
                    ("running", false) => "resumed",
                    ("resumed", true) => "running",
                    (other, _) => other,
                }
                .to_owned(),
            );
        }
        let data = vec![
            encode::opt_text("filter", status),
            encode::opt_text("category", query.category.clone()),
            ("sort".to_owned(), None),
            ("reverse".to_owned(), None),
            ("limit".to_owned(), None),
            ("offset".to_owned(), None),
            encode::field("hashes", &encode::list2string(&query.torrent_hashes, "|")),
            encode::opt_text("tag", query.tag.clone()),
            ("private".to_owned(), None),
            ("includeTrackers".to_owned(), None),
            ("includeFiles".to_owned(), None),
        ];
        let entries = self.list(Call::post("torrents", "info", data)).await?;
        Ok(entries
            .into_iter()
            .map(|entry| match entry {
                Value::Object(mut map) => {
                    if let Some(value) = map.shift_remove("reannounce") {
                        map.insert("reannounce_in".to_owned(), value);
                    }
                    Value::Object(map)
                }
                other => other,
            })
            .collect())
    }

    /// `torrents_add`。
    pub async fn torrents_add(&self, params: &TorrentsAddParams) -> Result<AddResponse, ApiError> {
        let api_version = version::ApiVersion::parse(&self.app_web_api_version().await?)?;
        let v2_7 = version::ApiVersion::from_release(&[2, 7]);
        let mut content_layout = params.content_layout.clone();
        let mut is_root_folder = params.is_root_folder.clone();
        if content_layout.is_null() && !is_root_folder.is_null() && api_version >= v2_7 {
            content_layout = Value::String(
                if truthy(&is_root_folder) {
                    "Original"
                } else {
                    "NoSubfolder"
                }
                .to_owned(),
            );
            is_root_folder = Value::Null;
        } else if !content_layout.is_null() && is_root_folder.is_null() && api_version < v2_7 {
            is_root_folder = Value::Bool(matches!(
                content_layout.as_str(),
                Some("Subfolder" | "Original")
            ));
            content_layout = Value::Null;
        }
        let mut use_download_path = params.use_download_path.clone();
        if use_download_path.is_null() && !params.download_path.is_null() {
            use_download_path = Value::Bool(true);
        }
        let is_stopped = if params.is_paused.is_null() && params.is_stopped.is_null() {
            Value::Null
        } else if truthy(&params.is_paused) {
            params.is_paused.clone()
        } else {
            params.is_stopped.clone()
        };
        let wrapped = |name: &str, value: &Value| (name.to_owned(), encode::wrapped_values(value));
        let mut data = vec![
            wrapped("urls", &encode::list2string(&params.urls, "\n")),
            wrapped("cookie", &params.cookie),
            wrapped("rename", &params.rename),
            wrapped("category", &params.category),
            wrapped("tags", &encode::list2string(&params.tags, ",")),
            wrapped("savepath", &params.save_path),
            wrapped("useDownloadPath", &use_download_path),
            wrapped("downloadPath", &params.download_path),
            wrapped("sequentialDownload", &params.is_sequential_download),
            wrapped("firstLastPiecePrio", &params.is_first_last_piece_priority),
            wrapped("addToTopOfQueue", &params.add_to_top_of_queue),
            wrapped("paused", &is_stopped),
            wrapped("stopped", &is_stopped),
            wrapped("stopCondition", &params.stop_condition),
            wrapped("skip_checking", &params.is_skip_checking),
            wrapped("root_folder", &is_root_folder),
            wrapped("contentLayout", &content_layout),
            wrapped("autoTMM", &params.use_auto_torrent_management),
            wrapped("upLimit", &params.upload_limit),
            wrapped("dlLimit", &params.download_limit),
            wrapped("seedingTimeLimit", &params.seeding_time_limit),
            wrapped(
                "inactiveSeedingTimeLimit",
                &params.inactive_seeding_time_limit,
            ),
            wrapped("ratioLimit", &params.ratio_limit),
            wrapped("shareLimitAction", &params.share_limit_action),
            wrapped("ssl_certificate", &params.ssl_certificate),
            wrapped("ssl_private_key", &params.ssl_private_key),
            wrapped("ssl_dh_params", &params.ssl_dh_params),
            wrapped("forced", &params.forced),
        ];
        // `data.update(kwargs)`：同名键替换原值并保持位置，新键追加在末尾
        for (name, value) in &params.extra {
            let entry = encode::field(name, value);
            match data.iter_mut().find(|(key, _)| key == name) {
                Some(slot) => *slot = entry,
                None => data.push(entry),
            }
        }
        let files = params
            .torrent_files
            .iter()
            .enumerate()
            .map(|(i, bytes)| (format!("torrent__{i}"), bytes.clone()))
            .collect();
        let call = Call {
            files,
            ..Call::post("torrents", "add", data)
        };
        let text = self.required(call).await?.text();
        match serde_json::from_str::<Value>(&text) {
            Err(_) => Ok(AddResponse::Text(text)),
            Ok(Value::Object(map)) => Ok(AddResponse::Metadata(map)),
            Ok(other) => Err(ApiError::Parse(format!(
                "无法把添加结果 {} 转为 TorrentsAddedMetadata",
                py_str(&other)
            ))),
        }
    }

    async fn hashes_command(&self, name: &'static str, hashes: &Value) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            name,
            vec![encode::field("hashes", &encode::list2string(hashes, "|"))],
        ))
        .await
    }

    /// `torrents_start`/`torrents_resume`：Web API 2.11.0 起为 `start`，之前为 `resume`。
    pub async fn torrents_start(&self, hashes: &Value) -> Result<(), ApiError> {
        let name = if self.is_post_2_11().await? {
            "start"
        } else {
            "resume"
        };
        self.hashes_command(name, hashes).await
    }

    /// `torrents_stop`/`torrents_pause`：Web API 2.11.0 起为 `stop`，之前为 `pause`。
    pub async fn torrents_stop(&self, hashes: &Value) -> Result<(), ApiError> {
        let name = if self.is_post_2_11().await? {
            "stop"
        } else {
            "pause"
        };
        self.hashes_command(name, hashes).await
    }

    /// `torrents_reannounce`（Web API 2.0.2 起）。
    pub async fn torrents_reannounce(&self, hashes: &Value) -> Result<(), ApiError> {
        let data = vec![encode::field("hashes", &encode::list2string(hashes, "|"))];
        self.none(Call::post("torrents", "reannounce", data).since("2.0.2"))
            .await
    }

    /// `torrents_top_priority`：移到队首；没有开启任务队列时为 409。
    pub async fn torrents_top_priority(&self, hashes: &Value) -> Result<(), ApiError> {
        self.hashes_command("topPrio", hashes).await
    }

    /// `torrents_increase_priority`：上移一位。
    pub async fn torrents_increase_priority(&self, hashes: &Value) -> Result<(), ApiError> {
        self.hashes_command("increasePrio", hashes).await
    }

    /// `torrents_decrease_priority`：下移一位。
    pub async fn torrents_decrease_priority(&self, hashes: &Value) -> Result<(), ApiError> {
        self.hashes_command("decreasePrio", hashes).await
    }

    /// `torrents_bottom_priority`：移到队尾。
    pub async fn torrents_bottom_priority(&self, hashes: &Value) -> Result<(), ApiError> {
        self.hashes_command("bottomPrio", hashes).await
    }

    /// `sync_torrent_peers`：任务当前连接的节点（完整数据，`rid` 固定为 0）。
    pub async fn sync_torrent_peers(
        &self,
        torrent_hash: &str,
    ) -> Result<Map<String, Value>, ApiError> {
        self.dict(Call::post(
            "sync",
            "torrentPeers",
            vec![
                encode::text("hash", torrent_hash),
                encode::field("rid", &Value::from(0)),
            ],
        ))
        .await
    }

    /// `sync_maindata`：相对上次应答编号 `rid` 的变化，0 为完整数据。
    pub async fn sync_maindata(&self, rid: &Value) -> Result<Map<String, Value>, ApiError> {
        self.dict(Call::post(
            "sync",
            "maindata",
            vec![encode::field("rid", rid)],
        ))
        .await
    }

    /// `torrents_recheck`。
    pub async fn torrents_recheck(&self, hashes: &Value) -> Result<(), ApiError> {
        self.hashes_command("recheck", hashes).await
    }

    /// `torrents_delete`。
    pub async fn torrents_delete(
        &self,
        hashes: &Value,
        delete_files: bool,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "delete",
            vec![
                encode::field("hashes", &encode::list2string(hashes, "|")),
                encode::field("deleteFiles", &Value::Bool(delete_files)),
            ],
        ))
        .await
    }

    async fn tags_command(
        &self,
        name: &'static str,
        hashes: Option<&Value>,
        tags: &Value,
    ) -> Result<(), ApiError> {
        let mut data = Vec::new();
        if let Some(hashes) = hashes {
            data.push(encode::field("hashes", &encode::list2string(hashes, "|")));
        }
        data.push(encode::field("tags", &encode::list2string(tags, ",")));
        self.none(Call::post("torrents", name, data).since("2.3.0"))
            .await
    }

    /// `torrents_add_tags`（Web API 2.3.0 起）。
    pub async fn torrents_add_tags(&self, hashes: &Value, tags: &Value) -> Result<(), ApiError> {
        self.tags_command("addTags", Some(hashes), tags).await
    }

    /// `torrents_remove_tags`（Web API 2.3.0 起）。
    pub async fn torrents_remove_tags(&self, hashes: &Value, tags: &Value) -> Result<(), ApiError> {
        self.tags_command("removeTags", Some(hashes), tags).await
    }

    /// `torrents_delete_tags`（Web API 2.3.0 起）。
    pub async fn torrents_delete_tags(&self, tags: &Value) -> Result<(), ApiError> {
        self.tags_command("deleteTags", None, tags).await
    }

    /// `torrents_tags`（Web API 2.3.0 起）：全部标签定义，不论是否有任务在用。
    pub async fn torrents_tags(&self) -> Result<Vec<Value>, ApiError> {
        self.list(Call::get("torrents", "tags").since("2.3.0"))
            .await
    }

    /// `torrents_set_force_start`。
    pub async fn torrents_set_force_start(
        &self,
        hashes: &Value,
        enable: bool,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "setForceStart",
            vec![
                encode::field("hashes", &encode::list2string(hashes, "|")),
                encode::field("value", &Value::Bool(enable)),
            ],
        ))
        .await
    }

    /// `torrents_files`：每项补 `index`（缺失时为序号）并令 `id` 等于 `index`。
    pub async fn torrents_files(&self, torrent_hash: &str) -> Result<Vec<Value>, ApiError> {
        let entries = self
            .list(Call::post(
                "torrents",
                "files",
                vec![encode::text("hash", torrent_hash)],
            ))
            .await?;
        entries
            .into_iter()
            .enumerate()
            .map(|(i, entry)| match entry {
                Value::Object(mut map) => {
                    let index = map
                        .entry("index".to_owned())
                        .or_insert_with(|| Value::from(i))
                        .clone();
                    map.insert("id".to_owned(), index);
                    Ok(Value::Object(map))
                }
                other => Err(ApiError::Parse(format!(
                    "Exception during response parsing. Error: 文件项不是对象：{}",
                    py_str(&other)
                ))),
            })
            .collect()
    }

    /// `torrents_file_priority`。
    pub async fn torrents_file_priority(
        &self,
        torrent_hash: &Value,
        file_ids: &Value,
        priority: &Value,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "filePrio",
            vec![
                encode::field("hash", torrent_hash),
                encode::field("id", &encode::list2string(file_ids, "|")),
                encode::field("priority", priority),
            ],
        ))
        .await
    }

    /// `torrents_trackers`。
    pub async fn torrents_trackers(&self, torrent_hash: &str) -> Result<Vec<Value>, ApiError> {
        self.list(Call::post(
            "torrents",
            "trackers",
            vec![encode::text("hash", torrent_hash)],
        ))
        .await
    }

    /// `torrents_add_trackers`：多个地址以换行连接。
    pub async fn torrents_add_trackers(
        &self,
        torrent_hash: &str,
        urls: &Value,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "addTrackers",
            vec![
                encode::text("hash", torrent_hash),
                encode::field("urls", &encode::list2string(urls, "\n")),
            ],
        ))
        .await
    }

    /// `torrents_set_location`。
    pub async fn torrents_set_location(
        &self,
        hashes: &Value,
        location: &str,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "setLocation",
            vec![
                encode::field("hashes", &encode::list2string(hashes, "|")),
                encode::text("location", location),
            ],
        ))
        .await
    }

    /// `torrents_rename_folder`：qBittorrent ≥ v4.3.3 才发 `torrents/renameFolder`
    /// （Web API 2.7 引入；v4.3.2 同为 2.7 但没有该端点，按库默认静默跳过）。
    pub async fn torrents_rename_folder(
        &self,
        torrent_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<(), ApiError> {
        let app = self.app_version().await?;
        if !version::at_least(&app, "v4.3.3")? {
            return Ok(());
        }
        self.none(
            Call::post(
                "torrents",
                "renameFolder",
                vec![
                    encode::text("hash", torrent_hash),
                    encode::text("oldPath", old_path),
                    encode::text("newPath", new_path),
                ],
            )
            .since("2.7"),
        )
        .await
    }

    /// `torrents_create_category`：新建分类，不指定保存路径。
    pub async fn torrents_create_category(&self, name: &str) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "createCategory",
            vec![encode::text("category", name)],
        ))
        .await
    }

    /// `torrents_set_category`。
    pub async fn torrents_set_category(
        &self,
        hashes: &Value,
        category: &str,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "setCategory",
            vec![
                encode::field("hashes", &encode::list2string(hashes, "|")),
                encode::text("category", category),
            ],
        ))
        .await
    }

    /// `torrents_set_upload_limit`（字节/秒）。
    pub async fn torrents_set_upload_limit(
        &self,
        hashes: &Value,
        limit: &Value,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "setUploadLimit",
            vec![
                encode::field("hashes", &encode::list2string(hashes, "|")),
                encode::field("limit", limit),
            ],
        ))
        .await
    }

    /// `torrents_set_download_limit`（字节/秒）。
    pub async fn torrents_set_download_limit(
        &self,
        hashes: &Value,
        limit: &Value,
    ) -> Result<(), ApiError> {
        self.none(Call::post(
            "torrents",
            "setDownloadLimit",
            vec![
                encode::field("hashes", &encode::list2string(hashes, "|")),
                encode::field("limit", limit),
            ],
        ))
        .await
    }

    /// `torrents_set_share_limits`（Web API 2.0.1 起）。
    pub async fn torrents_set_share_limits(
        &self,
        hashes: &Value,
        ratio_limit: &Value,
        seeding_time_limit: &Value,
        inactive_seeding_time_limit: &Value,
    ) -> Result<(), ApiError> {
        self.none(
            Call::post(
                "torrents",
                "setShareLimits",
                vec![
                    encode::field("hashes", &encode::list2string(hashes, "|")),
                    encode::field("ratioLimit", ratio_limit),
                    encode::field("seedingTimeLimit", seeding_time_limit),
                    encode::field("inactiveSeedingTimeLimit", inactive_seeding_time_limit),
                    ("shareLimitAction".to_owned(), None),
                    ("shareLimitsMode".to_owned(), None),
                ],
            )
            .since("2.0.1"),
        )
        .await
    }
}

/// `json.dumps(value, separators=(",", ":"))`。
fn compact_json(value: &Value) -> String {
    mp_core::pyjson::dumps(
        value,
        &mp_core::pyjson::DumpOptions {
            item_separator: ",",
            key_separator: ":",
            ..mp_core::pyjson::DumpOptions::PYTHON_DEFAULT
        },
    )
}

/// `List(list_entries)`：`list_entries or []` 后迭代（字典取键、字符串取字符）。
fn to_list(value: Value) -> Result<Vec<Value>, ApiError> {
    match value {
        Value::Array(items) => Ok(items),
        Value::Object(map) => Ok(map.into_iter().map(|(k, _)| Value::String(k)).collect()),
        Value::String(text) => Ok(text.chars().map(|c| Value::String(c.to_string())).collect()),
        other if !truthy(&other) => Ok(Vec::new()),
        other => Err(ApiError::Parse(format!(
            "Exception during response parsing. Error: TypeError(\"'{}' object is not iterable\")",
            match other {
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_f64() => "float",
                _ => "int",
            }
        ))),
    }
}
