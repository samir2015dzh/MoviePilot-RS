//! 读取条目的原始内容与改写条目。Python 主仓没有这几个方法：插件用 `get_data`、`post_data` 自己拼地址，这里收在一处，
//! 供会改写媒体库的功能使用。
//!
//! 与 [`Emby::get_data`]、[`Emby::post_data`] 不同：
//!
//! - 失败有明确的原因（[`EditError`]），调用方据此决定不写；文字里没有地址，不会带出 API 密钥；
//! - 应答有大小上限（[`MAX_JSON_BYTES`]），请求有总时限；
//! - 不跟随重定向：改写请求被重定向后会变成没有正文的 GET，看上去成功，其实没有写。

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_http::{Body, ClientOptions, ErrorKind, HttpClient, HttpError, Method, RequestOptions};
use serde_json::{Map, Value};

use super::client::Emby;
use crate::http::Params;
use crate::pyval::{py_str, truthy};

/// 一次应答的大小上限。
pub const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
/// 一次请求从发出到读完的时限。
const TOTAL_TIMEOUT: Duration = Duration::from_mins(1);

/// 读取或改写失败的原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// 没有配置地址、密钥，或没有可用的用户。
    #[error("Emby 没有配置好或没有连接")]
    NotConnected,
    /// 条目编号里有不该出现的字符。
    #[error("条目编号的格式不对")]
    InvalidId,
    /// 超时。
    #[error("请求超时")]
    Timeout,
    /// 连接失败或中断。
    #[error("请求失败，没有收到完整的应答")]
    Transport,
    /// 状态码不对。
    #[error("状态码 {0}")]
    Status(u16),
    /// 应答太大。
    #[error("应答超过 {} MB", MAX_JSON_BYTES / 1024 / 1024)]
    TooLarge,
    /// 应答不是期望的 JSON。
    #[error("应答的格式不对")]
    Format,
}

impl From<HttpError> for EditError {
    fn from(error: HttpError) -> Self {
        if error.kind() == ErrorKind::Timeout {
            Self::Timeout
        } else {
            Self::Transport
        }
    }
}

/// 一次列表查询的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct RawItems {
    /// 条目。
    pub items: Vec<Map<String, Value>>,
    /// 服务器报告的总数，没有时为 `None`。
    pub total: Option<i64>,
}

/// 编号只能有字母、数字与连字符，不能改变请求的路径。
fn checked_id(id: &str) -> Result<&str, EditError> {
    let valid = !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    valid.then_some(id).ok_or(EditError::InvalidId)
}

impl Emby {
    /// 发送一次请求并读完应答；只有 200 与 204 算成功。
    async fn exchange(
        &self,
        method: Method,
        path: &str,
        params: Params,
        content: Option<(&str, Vec<u8>)>,
    ) -> Result<Vec<u8>, EditError> {
        let (host, apikey) = self.configured().ok_or(EditError::NotConnected)?;
        let query = params.with("api_key", apikey).encode();
        let url = format!("{host}{path}?{query}");
        let (kind, body) = content.map_or(("application/json", Body::Empty), |(kind, bytes)| {
            (kind, Body::Bytes(bytes))
        });
        let client = HttpClient::new(ClientOptions {
            follow_redirects: false,
            trust_env: self.trust_env(),
            ..ClientOptions::default()
        });
        let options = RequestOptions {
            headers: Some(vec![("Content-Type".to_owned(), kind.to_owned())]),
            body,
            follow_redirects: Some(false),
            timeout: Some(TOTAL_TIMEOUT),
            ..RequestOptions::default()
        };
        let mut response = client.request_stream(method, &url, options).await?;
        let status = response.status().as_u16();
        if !matches!(status, 200 | 204) {
            return Err(EditError::Status(status));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(HttpError::from)? {
            if bytes.len() + chunk.len() > MAX_JSON_BYTES {
                return Err(EditError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn read_object(
        &self,
        path: &str,
        params: Params,
    ) -> Result<Map<String, Value>, EditError> {
        let bytes = self.exchange(Method::GET, path, params, None).await?;
        serde_json::from_slice(&bytes).map_err(|_| EditError::Format)
    }

    /// 查询条目列表；`path` 相对服务器地址（如 `emby/Items`），不带查询参数。
    ///
    /// # Errors
    ///
    /// 请求失败、应答太大，或 `Items` 不是对象列表。
    pub async fn raw_items(&self, path: &str, params: Params) -> Result<RawItems, EditError> {
        let mut found = self.read_object(path, params).await?;
        let Some(Value::Array(items)) = found.remove("Items") else {
            return Err(EditError::Format);
        };
        let items = items
            .into_iter()
            .map(|item| match item {
                Value::Object(item) => Ok(item),
                _ => Err(EditError::Format),
            })
            .collect::<Result<_, _>>()?;
        let total = found.get("TotalRecordCount").and_then(Value::as_i64);
        Ok(RawItems { items, total })
    }

    /// 一部剧现有的全部分集，带文件路径。
    ///
    /// # Errors
    ///
    /// 同 [`Self::raw_items`]，或编号的格式不对。
    pub async fn raw_episodes(&self, series: &str) -> Result<RawItems, EditError> {
        let path = format!("emby/Shows/{}/Episodes", checked_id(series)?);
        let params = Params::new()
            .with("Season", "")
            .with("IsMissing", "false")
            .with("Fields", "Path");
        self.raw_items(&path, params).await
    }

    /// 一个条目的全部内容。
    ///
    /// # Errors
    ///
    /// 请求失败、应答太大或不是对象，编号的格式不对，或没有可用的用户。
    pub async fn raw_item(&self, id: &str) -> Result<Map<String, Value>, EditError> {
        let user = self.user();
        if !truthy(&user) {
            return Err(EditError::NotConnected);
        }
        let user = py_str(&user);
        let path = format!(
            "emby/Users/{}/Items/{}",
            checked_id(&user)?,
            checked_id(id)?
        );
        let params = Params::new().with("Fields", "ChannelMappingInfo");
        self.read_object(&path, params).await
    }

    /// 改写一个条目。`item` 要从 [`Self::raw_item`] 取回的内容改出来：没有带上的字段会被服务器清空。
    ///
    /// # Errors
    ///
    /// 请求失败、状态码不是 200 或 204，或编号的格式不对。
    pub async fn update_item(&self, id: &str, item: &Map<String, Value>) -> Result<(), EditError> {
        let path = format!("emby/Items/{}", checked_id(id)?);
        let params = Params::new().with("reqformat", "json");
        let body = serde_json::to_vec(item).map_err(|_| EditError::Format)?;
        self.exchange(
            Method::POST,
            &path,
            params,
            Some(("application/json", body)),
        )
        .await?;
        Ok(())
    }

    /// 换掉一个条目的主图；`mime` 是图片的类型，如 `image/jpeg`。
    ///
    /// # Errors
    ///
    /// 同 [`Self::update_item`]。
    pub async fn upload_primary_image(
        &self,
        id: &str,
        mime: &str,
        image: &[u8],
    ) -> Result<(), EditError> {
        let path = format!("emby/Items/{}/Images/Primary", checked_id(id)?);
        // Emby 要求正文是 Base64。
        let body = STANDARD.encode(image).into_bytes();
        self.exchange(Method::POST, &path, Params::new(), Some((mime, body)))
            .await?;
        Ok(())
    }
}
