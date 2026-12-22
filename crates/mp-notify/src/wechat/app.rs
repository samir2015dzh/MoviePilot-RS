//! 企业微信自建应用客户端（Python `app/modules/wechat/wechat.py` 的 `WeChat`）。

use std::sync::Mutex;
use std::time::Duration;

use mp_http::{Method, Verify};
use serde_json::{Value, json};

use crate::cards::{MediaCard, TorrentCard};
use crate::fsio;
use crate::http::{self, Capped, FilePart, Multipart, Payload, Transport};
use crate::py::{self, JsonMap};
use crate::runtime::{NotifyEnv, Retry};

/// 默认 API 地址。
pub const DEFAULT_API: &str = "https://qyapi.weixin.qq.com";
/// 原生图片上限 10 MiB。
pub const IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;
/// 文件上限 20 MiB。
pub const FILE_MAX_BYTES: usize = 20 * 1024 * 1024;
/// 单条文本消息的字节上限。
pub const MAX_TEXT_BYTES: usize = 2048;

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=UTF-8";

/// 企业微信客户端错误（Python 抛出的异常）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WeChatError {
    /// `RetryException`
    Retry(String),
    /// `json.JSONDecodeError`
    Json(String),
    /// 其他异常（`Exception`、`AttributeError`、`OSError` 等）
    Other(&'static str, String),
}

impl WeChatError {
    /// Python 异常类型名。
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Retry(_) => "RetryException",
            Self::Json(_) => "JSONDecodeError",
            Self::Other(name, _) => name,
        }
    }
}

impl std::fmt::Display for WeChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retry(m) | Self::Json(m) | Self::Other(_, m) => f.write_str(m),
        }
    }
}

impl std::error::Error for WeChatError {}

#[derive(Debug, Default)]
struct TokenState {
    token: Option<String>,
    expires_in: Option<i64>,
    fetched_at: Option<f64>,
}

#[derive(Debug, Clone)]
struct Urls {
    send: String,
    token: String,
    create_menu: String,
    delete_menu: String,
    download: String,
    upload: String,
}

/// 企业微信应用客户端。
#[derive(Debug)]
pub struct WeChat {
    env: NotifyEnv,
    corpid: Option<String>,
    appsecret: Option<String>,
    appid: Option<String>,
    urls: Urls,
    state: Mutex<TokenState>,
}

/// 替换 `str.format` 风格的具名占位符。
fn fill(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (key, value) in pairs {
        out = out.replace(&format!("{{{key}}}"), value);
    }
    out
}

/// 按 Python `__split_content` 把文本按 UTF-8 字节数切块（逐行累加，超长行按字符边界硬切）。
#[must_use]
pub fn split_content(content: &str, max_bytes: usize) -> Vec<String> {
    let decode = |bytes: &[u8]| py::strip(&py::decode_replace(bytes)).to_owned();
    let mut chunks = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    for line in py::splitlines(content) {
        let encoded = format!("{line}\n").into_bytes();
        let length = encoded.len();
        if length > max_bytes {
            if !current.is_empty() {
                chunks.push(decode(&current));
                current.clear();
            }
            let mut start = 0;
            while start < length {
                let mut end = start + max_bytes;
                if end >= length {
                    end = length;
                } else {
                    while end > start && encoded[end] & 0xC0 == 0x80 {
                        end -= 1;
                    }
                    if end == start {
                        end = start + 1;
                        while end < length && encoded[end] & 0xC0 == 0x80 {
                            end += 1;
                        }
                    }
                }
                chunks.push(decode(&encoded[start..end]));
                start = end;
            }
            continue;
        }
        if current.len() + length > max_bytes {
            chunks.push(decode(&current));
            current.clear();
        }
        current.extend_from_slice(&encoded);
    }
    if !current.is_empty() {
        chunks.push(decode(&current));
    }
    chunks
}

fn opt(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

impl WeChat {
    /// `WeChat(**conf.config)`：配置完整时立即获取 `access_token（失败重试` 3 次后抛出）。
    pub async fn new(config: &JsonMap, env: NotifyEnv) -> Result<Self, WeChatError> {
        let corpid = py::config_str(config, "WECHAT_CORPID");
        let appsecret = py::config_str(config, "WECHAT_APP_SECRET");
        let appid = py::config_str(config, "WECHAT_APP_ID");
        let templates = Urls {
            send: "cgi-bin/message/send?access_token={access_token}".to_owned(),
            token: "cgi-bin/gettoken?corpid={corpid}&corpsecret={corpsecret}".to_owned(),
            create_menu: "cgi-bin/menu/create?access_token={access_token}&agentid={agentid}"
                .to_owned(),
            delete_menu: "cgi-bin/menu/delete?access_token={access_token}&agentid={agentid}"
                .to_owned(),
            download: "cgi-bin/media/get?access_token={access_token}&media_id={media_id}"
                .to_owned(),
            upload: "cgi-bin/media/upload?access_token={access_token}&type={media_type}".to_owned(),
        };
        let complete = corpid.is_some() && appsecret.is_some() && appid.is_some();
        if !complete {
            tracing::error!(target: "mp_notify", "企业微信配置不完整！");
            return Ok(Self {
                env,
                corpid: None,
                appsecret: None,
                appid: None,
                urls: templates,
                state: Mutex::new(TokenState::default()),
            });
        }
        let proxy =
            py::config_str(config, "WECHAT_PROXY").unwrap_or_else(|| DEFAULT_API.to_owned());
        let adapt = |t: &str| http::adapt_request_url(&proxy, t);
        let urls = Urls {
            send: adapt(&templates.send),
            token: adapt(&templates.token),
            create_menu: adapt(&templates.create_menu),
            delete_menu: adapt(&templates.delete_menu),
            download: adapt(&templates.download),
            upload: adapt(&templates.upload),
        };
        let client = Self {
            env,
            corpid,
            appsecret,
            appid,
            urls,
            state: Mutex::new(TokenState::default()),
        };
        client.access_token(false).await?;
        Ok(client)
    }

    fn transport(&self) -> Transport {
        Transport {
            proxy: None,
            trust_env: self.env.trust_env,
            verify: Verify::Disabled,
        }
    }

    fn appid_value(&self) -> Value {
        self.appid.clone().map_or(Value::Null, Value::String)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TokenState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `get_state()`：能取得 `access_token` 即为可用。
    pub async fn get_state(&self) -> Result<bool, WeChatError> {
        Ok(self.access_token(false).await?.is_some())
    }

    /// `__get_access_token`（带 `@retry(RetryException)`）。
    pub async fn access_token(&self, force: bool) -> Result<Option<String>, WeChatError> {
        let mut retry = Retry::default();
        loop {
            match self.access_token_once(force).await {
                Err(WeChatError::Retry(message)) => {
                    if !retry.again(self.env.hooks.as_ref(), &message).await {
                        return Err(WeChatError::Retry(message));
                    }
                }
                other => return other,
            }
        }
    }

    async fn access_token_once(&self, force: bool) -> Result<Option<String>, WeChatError> {
        let valid = {
            let state = self.lock();
            match (&state.token, state.fetched_at, state.expires_in) {
                (Some(token), Some(at), Some(lifetime)) if !token.is_empty() => {
                    #[allow(clippy::cast_precision_loss)]
                    let limit = lifetime as f64;
                    self.env.hooks.now() - at < limit
                }
                _ => false,
            }
        };
        if valid && !force {
            return Ok(self.lock().token.clone());
        }
        let (Some(corpid), Some(secret)) = (&self.corpid, &self.appsecret) else {
            return Ok(None);
        };
        let url = fill(
            &self.urls.token,
            &[("corpid", corpid), ("corpsecret", secret)],
        );
        let response = http::send(
            &self.transport(),
            Method::GET,
            &url,
            vec![("Content-Type".to_owned(), FORM_CONTENT_TYPE.to_owned())],
            Payload::None,
            Duration::from_secs(20),
        )
        .await
        .ok();
        match response {
            Some(res) if http::ok(&res) => {
                let body = http::response_json(&res).map_err(|e| WeChatError::Json(e.0))?;
                let errcode = py::dict_get(&body, "errcode")
                    .map_err(|e| WeChatError::Other("AttributeError", e))?;
                if py::eq_int(errcode, 0) {
                    let token = py::get(&body, "access_token").and_then(Value::as_str);
                    let expires = py::get(&body, "expires_in").and_then(|v| match v {
                        Value::Bool(b) => Some(i64::from(*b)),
                        Value::Number(n) => n.as_i64(),
                        _ => None,
                    });
                    if let (Some(token), Some(expires)) = (token, expires) {
                        let mut state = self.lock();
                        state.token = Some(token.to_owned());
                        state.expires_in = Some(expires);
                        state.fetched_at = Some(self.env.hooks.now());
                    }
                }
            }
            Some(res) => {
                tracing::error!(
                    target: "mp_notify",
                    "获取微信access_token失败，错误码：{}，错误原因：{}",
                    res.status().as_u16(),
                    http::reason(&res)
                );
            }
            None => {
                tracing::error!(target: "mp_notify", "获取微信access_token失败，未获取到返回信息");
                return Err(WeChatError::Retry(
                    "获取微信access_token失败，重试中...".to_owned(),
                ));
            }
        }
        Ok(self.lock().token.clone())
    }

    /// `__post_request`（带 `@retry(RetryException)`）。
    async fn post_request(&self, template: &str, body: &Value) -> Result<bool, WeChatError> {
        let mut retry = Retry::default();
        loop {
            match self.post_request_once(template, body).await {
                Err(WeChatError::Retry(message)) => {
                    if !retry.again(self.env.hooks.as_ref(), &message).await {
                        return Err(WeChatError::Retry(message));
                    }
                }
                other => return other,
            }
        }
    }

    async fn post_request_once(&self, template: &str, body: &Value) -> Result<bool, WeChatError> {
        let token = self.access_token(false).await?;
        let url = fill(
            template,
            &[("access_token", token.as_deref().unwrap_or("None"))],
        );
        let response = http::send(
            &self.transport(),
            Method::POST,
            &url,
            vec![("Content-Type".to_owned(), "application/json".to_owned())],
            Payload::Raw(py::dumps(body, false).into_bytes()),
            Duration::from_secs(20),
        )
        .await
        .ok();
        let Some(res) = response else {
            return Err(WeChatError::Other(
                "Exception",
                "发送请求失败，未获取到返回信息".to_owned(),
            ));
        };
        if res.status().as_u16() != 200 {
            return Err(WeChatError::Other(
                "Exception",
                format!(
                    "发送请求失败，错误码：{}，错误原因：{}",
                    res.status().as_u16(),
                    http::reason(&res)
                ),
            ));
        }
        let ret = http::response_json(&res).map_err(|e| WeChatError::Json(e.0))?;
        let errcode =
            py::dict_get(&ret, "errcode").map_err(|e| WeChatError::Other("AttributeError", e))?;
        if py::eq_int(errcode, 0) {
            return Ok(true);
        }
        if [40014, 41001, 42001]
            .iter()
            .any(|code| py::eq_int(errcode, *code))
        {
            self.access_token(true).await?;
            let errmsg = py::get(&ret, "errmsg").unwrap_or(&Value::Null);
            return Err(WeChatError::Retry(format!(
                "access_token 已失效，尝试重新获取 access_token,errcode: {}, errmsg: {}",
                py::py_str(errcode.unwrap_or(&Value::Null)),
                py::py_str(errmsg)
            )));
        }
        let errmsg = py::py_str(py::get(&ret, "errmsg").unwrap_or(&Value::Null));
        tracing::error!(target: "mp_notify", "发送请求失败，错误信息：{errmsg}");
        Ok(false)
    }

    /// `__send_message`：文本消息，按 2048 字节切块逐块发送。
    async fn send_text(
        &self,
        title: Option<&str>,
        text: Option<&str>,
        userid: Option<&str>,
        link: Option<&str>,
    ) -> bool {
        let (title, text, link) = (opt(title), opt(text), opt(link));
        if title.is_none() && text.is_none() {
            tracing::error!(target: "mp_notify", "消息标题和内容不能都为空");
            return false;
        }
        let mut content = match (title, text) {
            (Some(title), Some(text)) => format!("{title}\n{}", text.replace("\n\n", "\n")),
            (None, Some(text)) => text.replace("\n\n", "\n"),
            (title, None) => title.unwrap_or_default().to_owned(),
        };
        if let Some(link) = link {
            content = format!("{content}\n点击查看：{link}");
        }
        let userid = opt(userid).unwrap_or("@all");
        for chunk in split_content(&content, MAX_TEXT_BYTES) {
            let body = json!({
                "touser": userid,
                "msgtype": "text",
                "agentid": self.appid_value(),
                "text": {"content": chunk},
                "safe": 0,
                "enable_id_trans": 0,
                "enable_duplicate_check": 0,
            });
            match self.post_request(&self.urls.send, &body).await {
                Ok(true) => {}
                Ok(false) => return false,
                Err(e) => {
                    tracing::error!(target: "mp_notify", "发送消息块失败：{e}");
                    return false;
                }
            }
        }
        true
    }

    async fn send_news(
        &self,
        title: Option<&str>,
        text: Option<&str>,
        image_url: &str,
        userid: Option<&str>,
        link: Option<&str>,
    ) -> bool {
        let text = opt(text).map(|t| t.replace("\n\n", "\n"));
        let title = opt(title).map_or_else(
            || {
                py::splitlines(text.as_deref().unwrap_or(""))
                    .into_iter()
                    .map(py::strip)
                    .find(|l| !l.is_empty())
                    .unwrap_or("MoviePilot")
                    .to_owned()
            },
            str::to_owned,
        );
        let body = json!({
            "touser": opt(userid).unwrap_or("@all"),
            "msgtype": "news",
            "agentid": self.appid_value(),
            "news": {"articles": [{
                "title": title,
                "description": text,
                "picurl": self.env.map_image_url(image_url),
                "url": link,
            }]},
        });
        match self.post_request(&self.urls.send, &body).await {
            Ok(ok) => ok,
            Err(e) => {
                tracing::error!(target: "mp_notify", "发送图文消息失败：{e}");
                false
            }
        }
    }

    /// `send_msg`：有图片时发图文（`native_image` 时上传原图），否则发文本。
    /// 返回 `None` 表示 `access_token` 不可用。
    pub async fn send_msg(
        &self,
        title: Option<&str>,
        text: Option<&str>,
        image: Option<&str>,
        userid: Option<&str>,
        link: Option<&str>,
        native_image: bool,
    ) -> Option<bool> {
        match self
            .send_msg_inner(title, text, image, userid, link, native_image)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                tracing::error!(target: "mp_notify", "发送消息失败：{e}");
                Some(false)
            }
        }
    }

    async fn send_msg_inner(
        &self,
        title: Option<&str>,
        text: Option<&str>,
        image: Option<&str>,
        userid: Option<&str>,
        link: Option<&str>,
        native_image: bool,
    ) -> Result<Option<bool>, WeChatError> {
        if self.access_token(false).await?.is_none() {
            tracing::error!(target: "mp_notify", "获取微信access_token失败，请检查参数配置");
            return Ok(None);
        }
        match opt(image) {
            Some(image) if native_image => self
                .send_native_image(image, title, text, userid)
                .await
                .map(Some),
            Some(image) => Ok(Some(self.send_news(title, text, image, userid, link).await)),
            None => Ok(Some(self.send_text(title, text, userid, link).await)),
        }
    }

    async fn load_native_image(&self, image: &str) -> Result<Option<Vec<u8>>, WeChatError> {
        let content = if image.starts_with("data:image/") {
            let Some((header, encoded)) = image.split_once(',') else {
                tracing::error!(target: "mp_notify", "企业微信原生图片 Base64 数据无效");
                return Ok(None);
            };
            if !header.ends_with(";base64") || encoded.len() > IMAGE_MAX_BYTES.div_ceil(3) * 4 {
                tracing::error!(target: "mp_notify", "企业微信原生图片数据地址无效或超过 10MB");
                return Ok(None);
            }
            if let Ok(content) = py::b64decode_strict(encoded) {
                Some(content)
            } else {
                tracing::error!(target: "mp_notify", "企业微信原生图片 Base64 数据无效");
                return Ok(None);
            }
        } else if image.starts_with("https://") || image.starts_with("http://") {
            self.download_native_image(image).await
        } else if !image.contains("://") {
            Some(
                fsio::read_capped(image, IMAGE_MAX_BYTES + 1)
                    .map_err(|e| WeChatError::Other("OSError", e))?,
            )
        } else {
            tracing::error!(target: "mp_notify", "企业微信原生图片仅支持 HTTP(S)、Base64 或本地图片路径");
            return Ok(None);
        };
        let valid = content.as_ref().is_some_and(|c| {
            c.len() > 5
                && c.len() <= IMAGE_MAX_BYTES
                && matches!(fsio::guess_image_mime(c, ""), "image/jpeg" | "image/png")
        });
        if !valid {
            tracing::error!(target: "mp_notify", "企业微信原生图片必须为大于 5 字节且不超过 10MB 的 JPG/PNG");
            return Ok(None);
        }
        Ok(content)
    }

    async fn download_native_image(&self, url: &str) -> Option<Vec<u8>> {
        if let Some(images) = &self.env.images {
            return images.fetch_image(url).await;
        }
        let result = http::get_capped(
            &self.transport(),
            url,
            vec![("Content-Type".to_owned(), FORM_CONTENT_TYPE.to_owned())],
            Duration::from_secs(30),
            IMAGE_MAX_BYTES,
        )
        .await
        .ok()?;
        match result {
            (200, Capped::Body(body)) => Some(body),
            (200, Capped::TooLarge) => {
                tracing::error!(target: "mp_notify", "企业微信原生图片超过 10MB");
                None
            }
            (status, _) => {
                tracing::error!(target: "mp_notify", "下载企业微信原生图片失败，HTTP 状态码：{status}");
                None
            }
        }
    }

    async fn send_native_image(
        &self,
        image: &str,
        title: Option<&str>,
        text: Option<&str>,
        userid: Option<&str>,
    ) -> Result<bool, WeChatError> {
        let Some(content) = self.load_native_image(image).await? else {
            return Ok(false);
        };
        let suffix = if content.starts_with(b"\x89PNG\r\n\x1a\n") {
            ".png"
        } else {
            ".jpg"
        };
        let Some(media_id) = self
            .upload_temp_media(&format!("image{suffix}"), "image", content)
            .await?
        else {
            return Ok(false);
        };
        if (opt(title).is_some() || opt(text).is_some())
            && !self.send_text(title, text, userid, None).await
        {
            return Ok(false);
        }
        let body = json!({
            "touser": opt(userid).unwrap_or("@all"),
            "msgtype": "image",
            "agentid": self.appid_value(),
            "image": {"media_id": media_id},
        });
        self.post_request(&self.urls.send, &body).await
    }

    /// `_upload_temp_media`：上传临时素材，返回 `media_id`。
    async fn upload_temp_media(
        &self,
        file_name: &str,
        media_type: &str,
        content: Vec<u8>,
    ) -> Result<Option<String>, WeChatError> {
        let Some(token) = self.access_token(false).await? else {
            return Ok(None);
        };
        let url = fill(
            &self.urls.upload,
            &[("access_token", &token), ("media_type", media_type)],
        );
        let mime = match media_type {
            "voice" => "voice/amr",
            "image" => fsio::guess_image_mime(&content, "image/jpeg"),
            _ => "application/octet-stream",
        };
        let response = http::send(
            &self.transport(),
            Method::POST,
            &url,
            vec![("Accept".to_owned(), "application/json".to_owned())],
            Payload::Multipart(Multipart {
                fields: Vec::new(),
                files: vec![FilePart {
                    field: "media".to_owned(),
                    filename: fsio::basename(file_name).to_owned(),
                    content,
                    mime: Some(mime.to_owned()),
                }],
            }),
            Duration::from_mins(1),
        )
        .await
        .ok();
        let Some(response) = response.filter(http::ok) else {
            return Ok(None);
        };
        let ret = match http::response_json(&response) {
            Ok(ret) => ret,
            Err(e) => {
                tracing::error!(target: "mp_notify", "解析企业微信临时素材响应失败：{e}");
                return Ok(None);
            }
        };
        let errcode =
            py::dict_get(&ret, "errcode").map_err(|e| WeChatError::Other("AttributeError", e))?;
        if !py::eq_int(errcode, 0) {
            tracing::error!(target: "mp_notify", "上传企业微信临时素材失败：{}", py::py_repr(&ret));
            return Ok(None);
        }
        Ok(py::get(&ret, "media_id")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    /// `send_file`：上传文件素材后发送文件消息（可先发标题/正文）。
    pub async fn send_file(
        &self,
        file_path: &str,
        file_name: Option<&str>,
        title: Option<&str>,
        text: Option<&str>,
        userid: Option<&str>,
    ) -> Option<bool> {
        match self
            .send_file_inner(file_path, file_name, title, text, userid)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                tracing::error!(target: "mp_notify", "发送企业微信文件消息失败：{e}");
                Some(false)
            }
        }
    }

    async fn send_file_inner(
        &self,
        file_path: &str,
        file_name: Option<&str>,
        title: Option<&str>,
        text: Option<&str>,
        userid: Option<&str>,
    ) -> Result<Option<bool>, WeChatError> {
        if self.access_token(false).await?.is_none() {
            tracing::error!(target: "mp_notify", "获取微信access_token失败，请检查参数配置");
            return Ok(None);
        }
        let content = fsio::read_capped(file_path, FILE_MAX_BYTES + 1)
            .map_err(|e| WeChatError::Other("OSError", e))?;
        if !(content.len() > 5 && content.len() <= FILE_MAX_BYTES) {
            tracing::error!(target: "mp_notify", "企业微信文件必须大于 5 字节且不超过 20MB");
            return Ok(Some(false));
        }
        let expanded = fsio::expanduser(file_path);
        let source_name = expanded
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = opt(file_name).map_or(source_name, str::to_owned);
        let Some(media_id) = self.upload_temp_media(&name, "file", content).await? else {
            return Ok(Some(false));
        };
        if (opt(title).is_some() || opt(text).is_some())
            && !self.send_text(title, text, userid, None).await
        {
            return Ok(Some(false));
        }
        let body = json!({
            "touser": opt(userid).unwrap_or("@all"),
            "msgtype": "file",
            "agentid": self.appid_value(),
            "file": {"media_id": media_id},
        });
        self.post_request(&self.urls.send, &body).await.map(Some)
    }

    async fn download_media(
        &self,
        media_id: &str,
    ) -> Result<Option<(Vec<u8>, String)>, WeChatError> {
        if media_id.is_empty() {
            return Ok(None);
        }
        let Some(token) = self.access_token(false).await? else {
            tracing::error!(target: "mp_notify", "下载企业微信媒体失败：access_token 获取失败");
            return Ok(None);
        };
        let url = fill(
            &self.urls.download,
            &[("access_token", &token), ("media_id", media_id)],
        );
        let response = http::send(
            &self.transport(),
            Method::GET,
            &url,
            vec![("Content-Type".to_owned(), FORM_CONTENT_TYPE.to_owned())],
            Payload::None,
            Duration::from_secs(30),
        )
        .await
        .ok();
        let Some(response) = response.filter(|r| http::ok(r) && !r.bytes().is_empty()) else {
            return Ok(None);
        };
        let content_type = py::strip(
            http::header(&response, "content-type")
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or(""),
        )
        .to_owned();
        if content_type == "application/json" {
            match http::response_json(&response) {
                Ok(value) => {
                    tracing::error!(target: "mp_notify", "企业微信媒体下载失败：{}", py::py_repr(&value));
                }
                Err(_) => {
                    tracing::error!(target: "mp_notify", "企业微信媒体下载失败：{}", http::response_text(&response));
                }
            }
            return Ok(None);
        }
        Ok(Some((response.into_bytes(), content_type)))
    }

    /// `download_media_to_data_url`：下载媒体并转成 data URL。
    pub async fn download_media_to_data_url(
        &self,
        media_id: &str,
    ) -> Result<Option<String>, WeChatError> {
        let Some((content, content_type)) = self.download_media(media_id).await? else {
            return Ok(None);
        };
        let default = if content_type.is_empty() {
            "image/jpeg"
        } else {
            content_type.as_str()
        };
        let mime = fsio::guess_image_mime(&content, default);
        Ok(Some(format!(
            "data:{mime};base64,{}",
            py::b64encode(&content)
        )))
    }

    /// `download_media_bytes`：下载媒体原始字节。
    pub async fn download_media_bytes(
        &self,
        media_id: &str,
    ) -> Result<Option<Vec<u8>>, WeChatError> {
        Ok(self
            .download_media(media_id)
            .await?
            .map(|(content, _)| content))
    }

    /// `send_medias_msg`：媒体列表图文。
    pub async fn send_medias_msg(
        &self,
        medias: &[MediaCard],
        userid: Option<&str>,
    ) -> Option<bool> {
        let result: Result<Option<bool>, WeChatError> = async {
            if self.access_token(false).await?.is_none() {
                tracing::error!(target: "mp_notify", "获取微信access_token失败，请检查参数配置");
                return Ok(None);
            }
            let articles: Vec<Value> = medias
                .iter()
                .enumerate()
                .map(|(i, media)| {
                    let index = i + 1;
                    let media_type = media.media_type.as_deref().unwrap_or("");
                    let title = if py::truthy(&media.vote_average) {
                        format!(
                            "{index}. {}\n类型：{media_type}，评分：{}",
                            media.title_year,
                            py::py_str(&media.vote_average)
                        )
                    } else {
                        format!("{index}. {}\n类型：{media_type}", media.title_year)
                    };
                    let image = if index == 1 {
                        &media.message_image
                    } else {
                        &media.poster_image
                    };
                    json!({
                        "title": title,
                        "description": "",
                        "picurl": self.env.map_image_url(image.as_deref().unwrap_or("")),
                        "url": media.detail_link,
                    })
                })
                .collect();
            let body = json!({
                "touser": opt(userid).unwrap_or("@all"),
                "msgtype": "news",
                "agentid": self.appid_value(),
                "news": {"articles": articles},
            });
            self.post_request(&self.urls.send, &body).await.map(Some)
        }
        .await;
        result.unwrap_or_else(|e| {
            tracing::error!(target: "mp_notify", "发送消息失败：{e}");
            Some(false)
        })
    }

    /// `send_torrents_msg`：种子列表图文（有标题时先单独发送标题与链接）。
    pub async fn send_torrents_msg(
        &self,
        torrents: &[TorrentCard],
        userid: Option<&str>,
        title: Option<&str>,
        link: Option<&str>,
    ) -> Option<bool> {
        let result: Result<Option<bool>, WeChatError> = async {
            if self.access_token(false).await?.is_none() {
                tracing::error!(target: "mp_notify", "获取微信access_token失败，请检查参数配置");
                return Ok(None);
            }
            if opt(title).is_some() {
                self.send_text(title, None, userid, link).await;
            }
            let articles: Vec<Value> = torrents
                .iter()
                .enumerate()
                .map(|(i, torrent)| {
                    let index = i + 1;
                    let raw = format!(
                        "{index}.【{}】{} {} {} {} {} {} {}↑",
                        torrent.site_name.as_deref().unwrap_or("None"),
                        torrent.season_episode,
                        torrent.resource_term,
                        torrent.video_term,
                        torrent.release_group,
                        py::format_compact_size(&torrent.size),
                        torrent.volume_factor,
                        py::py_str(&torrent.seeders)
                    );
                    let picurl = match (&torrent.media, index) {
                        (Some(media), 1) => media.message_image.clone().unwrap_or_default(),
                        _ => String::new(),
                    };
                    json!({
                        "title": py::strip(&py::collapse_whitespace(&raw)),
                        "description": if index == 1 { torrent.description.clone().map_or(Value::Null, Value::String) } else { json!("") },
                        "picurl": self.env.map_image_url(&picurl),
                        "url": torrent.page_url,
                    })
                })
                .collect();
            let body = json!({
                "touser": opt(userid).unwrap_or("@all"),
                "msgtype": "news",
                "agentid": self.appid_value(),
                "news": {"articles": articles},
            });
            self.post_request(&self.urls.send, &body).await.map(Some)
        }
        .await;
        result.unwrap_or_else(|e| {
            tracing::error!(target: "mp_notify", "发送消息失败：{e}");
            Some(false)
        })
    }

    /// `create_menus`：按命令的 `category` 分组建菜单（最多 3 组、每组 5 项）。
    pub async fn create_menus(&self, commands: &JsonMap) {
        let template = fill(
            &self.urls.create_menu,
            &[("agentid", self.appid.as_deref().unwrap_or("None"))],
        );
        let mut groups: Vec<(String, Vec<(String, Value)>)> = Vec::new();
        for (key, value) in commands {
            let category = match py::dict_get(value, "category") {
                Ok(Some(Value::String(c))) => c.clone(),
                Ok(_) => continue,
                Err(e) => {
                    tracing::error!(target: "mp_notify", "创建菜单失败：{e}");
                    return;
                }
            };
            if category.is_empty() {
                continue;
            }
            let description = py::get(value, "description")
                .cloned()
                .unwrap_or(Value::Null);
            match groups.iter_mut().find(|(c, _)| *c == category) {
                Some((_, items)) => items.push((key.clone(), description)),
                None => groups.push((category, vec![(key.clone(), description)])),
            }
        }
        let buttons: Vec<Value> = groups
            .into_iter()
            .take(3)
            .map(|(category, items)| {
                let subs: Vec<Value> = items
                    .into_iter()
                    .take(5)
                    .map(|(key, name)| json!({"type": "click", "name": name, "key": key}))
                    .collect();
                json!({"name": category, "sub_button": subs})
            })
            .collect();
        if buttons.is_empty() {
            return;
        }
        if let Err(e) = self
            .post_request(&template, &json!({"button": buttons}))
            .await
        {
            tracing::error!(target: "mp_notify", "创建菜单失败：{e}");
        }
    }

    /// `delete_menus`。
    pub async fn delete_menus(&self) {
        let token = match self.access_token(false).await {
            Ok(token) => token,
            Err(e) => {
                tracing::error!(target: "mp_notify", "删除菜单失败：{e}");
                return;
            }
        };
        let url = fill(
            &self.urls.delete_menu,
            &[
                ("access_token", token.as_deref().unwrap_or("None")),
                ("agentid", self.appid.as_deref().unwrap_or("None")),
            ],
        );
        let _ = http::send(
            &self.transport(),
            Method::GET,
            &url,
            vec![("Content-Type".to_owned(), FORM_CONTENT_TYPE.to_owned())],
            Payload::None,
            Duration::from_secs(20),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_content_respects_utf8() {
        let long = "中".repeat(1000);
        let chunks = split_content(&format!("a\n{long}\nb"), 2048);
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0], "a");
        assert_eq!(chunks[1].len() + chunks[2].len(), 3000);
        assert_eq!(chunks[3], "b");
    }
}
