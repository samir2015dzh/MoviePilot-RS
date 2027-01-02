//! MoviePilot HTTP 客户端基础设施：基于 reqwest（rustls/ring、SOCKS、gzip/brotli/deflate），
//! 行为对应 Python `app/adapters/network/http.py` 的 `AsyncRequestUtils`/`RequestUtils`。
//!
//! 只提供客户端能力，不包含任何具体站点或外部服务的调用。
//!
//! # 与 Python 版的对应
//!
//! | Python | Rust |
//! |---|---|
//! | `AsyncRequestUtils(headers, ua, cookies, proxies, timeout, referer, content_type, accept_type, verify, follow_redirects, http2, trust_env)` | [`ClientOptions`] + [`HttpClient::new`] |
//! | `RequestUtils(use_session=True)` | [`ClientOptions::persist_cookies`] |
//! | `request`/`get_res`/`post_res`/`put_res`/`delete_res` | [`HttpClient::request`]，失败返回 `Err`（Python 返回 `None`，`raise_exception=True` 时抛出） |
//! | `get`/`get_json`/`post_json` | [`HttpClient::get_text`]/[`HttpClient::get_json`]/[`HttpClient::post_json`] |
//! | `get_stream` | [`HttpClient::request_stream`] |
//! | `cookie_parse` | [`cookie_parse`] |
//! | `_convert_proxies_for_httpx`、`settings.PROXY` | [`convert_proxies`]、[`proxy_from_settings`] |
//! | `get_decoded_html_content`/`get_decoded_xml_content` | [`Response::decoded_html`]/[`Response::decoded_xml`]、[`decode`] |
//! | `with_correlation_header` | 自动从当前 tracing span 的 `correlation_id` 填 `X-Request-ID` |
//!
//! # 与 Python 版的差异
//!
//! - 未指定 `ua` 时不发送 User-Agent（httpx 会发 `python-httpx/x.y`）；插件来源的
//!   `Plugin/<名称>` 标记不适用（Rust 侧没有进程内 Python 插件）。
//! - 超时：实例超时同时作为连接超时和单次读取超时（httpx 还有写入与取连接超时），可用
//!   [`ClientOptions::connect_timeout`] 单独设置建连超时（对应 requests 的 `timeout=(connect, read)`）；按请求覆盖的
//!   超时是整次请求的总时限。
//! - 连接池按配置在进程内共享（最多 32 组，按最久未用淘汰），每主机最多 20 个空闲连接、30 秒过期；
//!   没有 httpx 的总连接数上限 40，也没有连续 `PoolTimeout` 后换池的逻辑（reqwest 不会因取连接超时而卡池）。
//! - 错误分类映射到 reqwest：连接/握手失败为 `Connect`，已建连后的协议与读写错误为 `Protocol`。
//! - 编码探测用 chardetng（无数值置信度），见 [`decode`]。
//! - 不做 SSRF 防护：Python 的 `RequestUtils` 本身也没有，内网地址策略在 URL 安全策略层（图片代理见 `mp-image`）。
//!   先检查地址再请求的调用方用 [`ClientOptions::pin`] 固定连接地址，避免两次解析结果不同（Python 没有）。

mod client;
mod cookies;
pub mod decode;
mod error;
mod response;
mod transport;

pub use client::{
    Body, CORRELATION_ID_HEADER, ClientOptions, DEFAULT_CONTENT_TYPE, DEFAULT_MAX_BODY,
    DEFAULT_TIMEOUT, HttpClient, IDEMPOTENT_METHODS, ProxyInput, RequestOptions, convert_proxies,
    proxy_from_settings,
};
pub use cookies::{Cookies, cookie_header, cookie_parse};
pub use decode::DetectMode;
pub use error::{ErrorKind, HttpError};
pub use reqwest::{Method, StatusCode, Url};
pub use response::Response;
pub use transport::{
    H2_PROXY_BREAKER_COOLDOWN, KEEPALIVE_EXPIRY, MAX_KEEPALIVE_CONNECTIONS, MAX_PINNED_TRANSPORTS,
    MAX_REDIRECTS, MAX_SHARED_TRANSPORTS, Pin, Verify,
};
