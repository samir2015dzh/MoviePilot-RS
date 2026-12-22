//! Telegram Bot API 调用（Python `app/modules/telegram/botapi.py` 的 `TelegramBotApi`）。

use std::time::Duration;

use mp_http::{Method, Verify};
use serde_json::{Value, json};

use crate::http::{self, FilePart, Multipart, Payload, Transport};
use crate::py::{self, JsonMap};

/// 默认 API 地址。
pub const DEFAULT_API_URL: &str = "https://api.telegram.org";
/// 默认解析模式。
pub const DEFAULT_PARSE_MODE: &str = "MarkdownV2";
/// 连接超时（秒）。mp-http 只支持总时限，这里与读超时相加作为整次请求时限。
pub const CONNECT_TIMEOUT_SECONDS: u64 = 15;
/// 读超时（秒）。
pub const READ_TIMEOUT_SECONDS: u64 = 30;
/// 轮询只接收的更新类型。
pub const ALLOWED_UPDATES: [&str; 2] = ["message", "callback_query"];
/// 会转发给消息链的消息内容类型。
pub const FORWARDED_CONTENT_TYPES: [&str; 9] = [
    "text",
    "photo",
    "video",
    "document",
    "animation",
    "audio",
    "voice",
    "sticker",
    "video_note",
];

/// Telegram 调用失败（Python 各异常类型）。
#[derive(Debug, Clone, PartialEq)]
pub enum TelegramError {
    /// `TelegramApiError`：接口返回 `ok=false` 或非 JSON
    Api {
        /// 方法名
        method: String,
        /// 描述
        description: String,
        /// 错误码（原始 JSON 值）
        error_code: Box<Value>,
        /// `parameters`
        parameters: Box<Value>,
    },
    /// `TelegramNetworkError`：请求未完成
    Network {
        /// 方法名
        method: String,
        /// 描述（令牌已替换为 `<token>`）
        description: String,
    },
    /// `RetryException`（`raise ... from err` 时保留原因）
    Retry(String, Option<Box<TelegramError>>),
    /// `_TelegramRateLimitError`（立即异常，不被 `retry` 重试）
    RateLimited(String, Box<TelegramError>),
    /// 其他异常（类型名, 消息）
    Other(&'static str, String),
}

impl std::fmt::Display for TelegramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api {
                method,
                description,
                error_code,
                ..
            } => write!(
                f,
                "Telegram API {method} 调用失败，错误码：{}，描述：{description}",
                py::py_str(error_code)
            ),
            Self::Network {
                method,
                description,
            } => write!(f, "Telegram API {method} 请求失败：{description}"),
            Self::Retry(message, _) | Self::RateLimited(message, _) | Self::Other(_, message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for TelegramError {}

impl TelegramError {
    /// Python 异常类型名。
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Api { .. } => "TelegramApiError",
            Self::Network { .. } => "TelegramNetworkError",
            Self::Retry(..) => "RetryException",
            Self::RateLimited(..) => "_TelegramRateLimitError",
            Self::Other(name, _) => name,
        }
    }

    /// `_find_api_error`：沿异常原因链查找 `TelegramApiError`。
    #[must_use]
    pub fn find_api_error(&self) -> Option<&Self> {
        match self {
            Self::Api { .. } => Some(self),
            Self::Retry(_, Some(cause)) | Self::RateLimited(_, cause) => cause.find_api_error(),
            _ => None,
        }
    }

    /// `_retry_after_seconds`：429 错误的 `retry_after`（参数或描述中的 `retry after N`）。
    #[must_use]
    pub fn retry_after_seconds(&self) -> Option<i64> {
        let Some(Self::Api {
            description,
            error_code,
            parameters,
            ..
        }) = self.find_api_error()
        else {
            return None;
        };
        if !py::eq_int(Some(error_code), 429) {
            return None;
        }
        if let Some(seconds) = py::get(parameters, "retry_after")
            .and_then(py_float)
            .filter(|f| *f > 0.0)
        {
            #[allow(clippy::cast_possible_truncation)]
            return Some((seconds.trunc() as i64).max(1));
        }
        retry_after_in_description(description).map(|n| n.max(1))
    }

    /// `_is_rate_limit_error`。
    #[must_use]
    pub fn is_rate_limit(&self) -> bool {
        self.retry_after_seconds().is_some()
            || matches!(self.find_api_error(), Some(Self::Api { error_code, .. }) if py::eq_int(Some(error_code), 429))
    }

    /// 是否 `TelegramNetworkError`。
    #[must_use]
    pub fn is_network(&self) -> bool {
        matches!(self, Self::Network { .. })
    }
}

/// Python `float(value)`（只接受数字、布尔与数字字符串）。
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => py::strip(s).parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// `re.search(r"retry\s+after\s+(\d+)", description, re.I)`。
fn retry_after_in_description(description: &str) -> Option<i64> {
    let lower = description.to_lowercase();
    let mut search = 0;
    while let Some(found) = lower[search..].find("retry") {
        let start = search + found + "retry".len();
        let rest = &lower[start..];
        let after_ws = rest.trim_start_matches(py::is_py_space);
        if after_ws.len() < rest.len()
            && let Some(tail) = after_ws.strip_prefix("after")
        {
            let digits_part = tail.trim_start_matches(py::is_py_space);
            if digits_part.len() < tail.len() {
                let digits: String = digits_part
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if let Ok(n) = digits.parse::<i64>() {
                    return Some(n);
                }
            }
        }
        search = start;
    }
    None
}

/// 上传文件参数（Python `_input_file` 的三种输入）。
#[derive(Debug, Clone)]
pub enum InputFile {
    /// `字符串：file_id` 或 URL，作为普通参数
    Id(String),
    /// `(name, content)` 二元组：文件名为空时用字段名
    Named(String, Vec<u8>),
    /// 原始字节：文件名为字段名
    Raw(Vec<u8>),
}

/// 一个 Bot API 客户端。
#[derive(Debug, Clone)]
pub struct BotApi {
    token: String,
    api_base: String,
    file_base: String,
    proxy: Option<String>,
    trust_env: bool,
}

/// `_encode_params`：去掉 `None`，字典/列表转 JSON（`ensure_ascii=False`），布尔转 `true`/`false`。
#[must_use]
pub fn encode_params(params: &[(&str, Value)]) -> Vec<(String, String)> {
    params
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let encoded = match v {
                Value::Object(_) | Value::Array(_) => py::dumps(v, false),
                Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
                other => py::py_str(other),
            };
            ((*k).to_owned(), encoded)
        })
        .collect()
}

impl BotApi {
    /// `TelegramBotApi(token, api_url, proxy)`：自定义 API 地址时不走系统代理。
    #[must_use]
    pub fn new(token: &str, api_url: Option<&str>, proxy: Option<String>, trust_env: bool) -> Self {
        let base = api_url.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_API_URL);
        Self {
            token: token.to_owned(),
            api_base: http::urljoin(base, &format!("/bot{token}/")),
            file_base: http::urljoin(base, &format!("/file/bot{token}/")),
            proxy: if api_url.is_some_and(|s| !s.is_empty()) {
                None
            } else {
                proxy
            },
            trust_env,
        }
    }

    /// 代理设置。
    #[must_use]
    pub fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }

    /// 文件下载地址。
    #[must_use]
    pub fn file_url(&self, file_path: &str) -> String {
        format!("{}{file_path}", self.file_base)
    }

    fn transport(&self) -> Transport {
        Transport {
            proxy: self.proxy.clone(),
            trust_env: self.trust_env,
            verify: Verify::System,
        }
    }

    /// `call(method, params, files)`：POST 表单或 multipart，返回 `result`。
    pub async fn call(
        &self,
        method: &str,
        params: &[(&str, Value)],
        files: Vec<(String, InputFile)>,
        read_timeout: u64,
    ) -> Result<Value, TelegramError> {
        let fields = encode_params(params);
        let payload = if files.is_empty() {
            if fields.is_empty() {
                Payload::None
            } else {
                Payload::Form(fields)
            }
        } else {
            Payload::Multipart(Multipart {
                fields,
                files: files
                    .into_iter()
                    .map(|(field, file)| {
                        let (filename, content) = match file {
                            InputFile::Named(name, content) => {
                                (if name.is_empty() { field.clone() } else { name }, content)
                            }
                            InputFile::Raw(content) => (field.clone(), content),
                            InputFile::Id(id) => (field.clone(), id.into_bytes()),
                        };
                        FilePart {
                            field,
                            filename,
                            content,
                            mime: None,
                        }
                    })
                    .collect(),
            })
        };
        let response = http::send(
            &self.transport(),
            Method::POST,
            &format!("{}{method}", self.api_base),
            vec![("Accept".to_owned(), "application/json".to_owned())],
            payload,
            Duration::from_secs(CONNECT_TIMEOUT_SECONDS + read_timeout),
        )
        .await
        .map_err(|err| TelegramError::Network {
            method: method.to_owned(),
            description: format!("{}: {err}", http::error_type_name(&err))
                .replace(&self.token, "<token>"),
        })?;
        let Ok(body) = http::response_json(&response) else {
            let status = response.status().as_u16();
            return Err(TelegramError::Api {
                method: method.to_owned(),
                description: format!("非 JSON 响应（HTTP {status}）"),
                error_code: Box::new(json!(status)),
                parameters: Box::new(json!({})),
            });
        };
        let ok =
            py::dict_get(&body, "ok").map_err(|e| TelegramError::Other("AttributeError", e))?;
        if !ok.is_some_and(py::truthy) {
            let parameters = py::get(&body, "parameters")
                .filter(|v| py::truthy(v))
                .cloned()
                .unwrap_or_else(|| json!({}));
            return Err(TelegramError::Api {
                method: method.to_owned(),
                description: py::py_str(py::get(&body, "description").unwrap_or(&Value::Null)),
                error_code: Box::new(py::get(&body, "error_code").cloned().unwrap_or(Value::Null)),
                parameters: Box::new(parameters),
            });
        }
        Ok(py::get(&body, "result").cloned().unwrap_or(Value::Null))
    }

    async fn call_simple(
        &self,
        method: &str,
        params: &[(&str, Value)],
    ) -> Result<Value, TelegramError> {
        self.call(method, params, Vec::new(), READ_TIMEOUT_SECONDS)
            .await
    }

    /// `_parse_mode`：`None` 用默认值，空串表示不带解析模式。
    fn parse_mode(parse_mode: Option<&str>) -> Value {
        match parse_mode.unwrap_or(DEFAULT_PARSE_MODE) {
            "" => Value::Null,
            mode => json!(mode),
        }
    }

    fn reply_parameters(reply_to_message_id: Option<&Value>) -> Value {
        match reply_to_message_id.filter(|v| py::truthy(v)) {
            Some(id) => json!({"message_id": crate::incoming::py_int_value(id)}),
            None => Value::Null,
        }
    }

    /// `getMe`。
    pub async fn get_me(&self) -> Result<Value, TelegramError> {
        self.call_simple("getMe", &[]).await
    }

    /// `getFile`。
    pub async fn get_file(&self, file_id: &str) -> Result<Value, TelegramError> {
        self.call_simple("getFile", &[("file_id", json!(file_id))])
            .await
    }

    /// `sendMessage`。
    pub async fn send_message(&self, args: &MessageArgs<'_>) -> Result<Value, TelegramError> {
        self.call_simple(
            "sendMessage",
            &[
                ("chat_id", json!(args.chat_id)),
                ("text", args.text.map_or(Value::Null, |t| json!(t))),
                ("parse_mode", Self::parse_mode(args.parse_mode)),
                (
                    "reply_markup",
                    args.reply_markup.cloned().unwrap_or(Value::Null),
                ),
                (
                    "link_preview_options",
                    args.disable_web_page_preview
                        .map_or(Value::Null, |d| json!({"is_disabled": d})),
                ),
                (
                    "reply_parameters",
                    Self::reply_parameters(args.reply_to_message_id),
                ),
                (
                    "message_thread_id",
                    args.message_thread_id.map_or(Value::Null, |t| json!(t)),
                ),
            ],
        )
        .await
    }

    /// `_send_media`：`sendPhoto`/`sendDocument`/`sendVoice`。
    pub async fn send_media(
        &self,
        method: &str,
        field: &str,
        media: InputFile,
        args: &MessageArgs<'_>,
    ) -> Result<Value, TelegramError> {
        let mut params = vec![
            ("chat_id", json!(args.chat_id)),
            ("caption", args.text.map_or(Value::Null, |t| json!(t))),
            ("parse_mode", Self::parse_mode(args.parse_mode)),
            (
                "reply_markup",
                args.reply_markup.cloned().unwrap_or(Value::Null),
            ),
            (
                "reply_parameters",
                Self::reply_parameters(args.reply_to_message_id),
            ),
            (
                "message_thread_id",
                args.message_thread_id.map_or(Value::Null, |t| json!(t)),
            ),
        ];
        let mut files = Vec::new();
        match media {
            InputFile::Id(id) => params.push((field, json!(id))),
            other => files.push((field.to_owned(), other)),
        }
        self.call(method, &params, files, READ_TIMEOUT_SECONDS)
            .await
    }

    /// `deleteMessage`。
    pub async fn delete_message(
        &self,
        chat_id: &Value,
        message_id: i64,
    ) -> Result<bool, TelegramError> {
        let result = self
            .call_simple(
                "deleteMessage",
                &[
                    ("chat_id", chat_id.clone()),
                    ("message_id", json!(message_id)),
                ],
            )
            .await?;
        Ok(py::truthy(&result))
    }

    /// `answerCallbackQuery`。
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &Value,
        text: Option<&str>,
        show_alert: Option<bool>,
    ) -> Result<bool, TelegramError> {
        let result = self
            .call_simple(
                "answerCallbackQuery",
                &[
                    ("callback_query_id", callback_query_id.clone()),
                    ("text", text.map_or(Value::Null, |t| json!(t))),
                    ("show_alert", show_alert.map_or(Value::Null, Value::Bool)),
                ],
            )
            .await?;
        Ok(py::truthy(&result))
    }

    /// `sendChatAction`。
    pub async fn send_chat_action(
        &self,
        chat_id: &str,
        action: &str,
    ) -> Result<bool, TelegramError> {
        let params = [("chat_id", json!(chat_id)), ("action", json!(action))];
        let result = self.call_simple("sendChatAction", &params).await?;
        Ok(py::truthy(&result))
    }

    /// `setMyCommands`。
    pub async fn set_my_commands(&self, commands: Value) -> Result<bool, TelegramError> {
        let result = self
            .call_simple("setMyCommands", &[("commands", commands)])
            .await?;
        Ok(py::truthy(&result))
    }

    /// `deleteMyCommands`。
    pub async fn delete_my_commands(&self) -> Result<bool, TelegramError> {
        let result = self.call_simple("deleteMyCommands", &[]).await?;
        Ok(py::truthy(&result))
    }

    /// `getUpdates`（长轮询，读超时为 `timeout + 15` 秒）。
    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: u64,
    ) -> Result<Value, TelegramError> {
        let result = self
            .call(
                "getUpdates",
                &[
                    ("offset", offset.map_or(Value::Null, |o| json!(o))),
                    ("timeout", json!(timeout)),
                    ("allowed_updates", json!(ALLOWED_UPDATES)),
                ],
                Vec::new(),
                timeout + CONNECT_TIMEOUT_SECONDS,
            )
            .await?;
        Ok(if py::truthy(&result) {
            result
        } else {
            json!([])
        })
    }
}

/// 发送消息类接口的公共参数。
#[derive(Debug, Clone, Default)]
pub struct MessageArgs<'a> {
    /// 目标会话
    pub chat_id: &'a str,
    /// 文本或说明
    pub text: Option<&'a str>,
    /// 解析模式：`None` 为默认 `MarkdownV2`，`Some("")` 为纯文本
    pub parse_mode: Option<&'a str>,
    /// 键盘
    pub reply_markup: Option<&'a Value>,
    /// 关闭链接预览
    pub disable_web_page_preview: Option<bool>,
    /// 回复的消息
    pub reply_to_message_id: Option<&'a Value>,
    /// 话题
    pub message_thread_id: Option<i64>,
}

/// 字典参数视图。
#[must_use]
pub fn object(value: &Value) -> Option<&JsonMap> {
    value.as_object()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_pattern() {
        assert_eq!(
            retry_after_in_description("Too Many Requests: retry after 120"),
            Some(120)
        );
        assert_eq!(retry_after_in_description("RETRY  AFTER 7 s"), Some(7));
        assert_eq!(retry_after_in_description("retryafter 7"), None);
        assert_eq!(retry_after_in_description("Too Many Requests"), None);
    }
}
