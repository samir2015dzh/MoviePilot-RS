//! 渠道收到的用户消息（Python `app.schemas.message.IncomingMessage`）。

use serde::Serialize;
use serde_json::Value;

use crate::py;

/// 通知渠道（`NotificationChannel` 中本 crate 涉及的取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Channel {
    /// 企业微信（含智能机器人模式）
    #[serde(rename = "微信")]
    Wechat,
    /// Telegram
    #[serde(rename = "Telegram")]
    Telegram,
    /// 微信 `ClawBot`
    #[serde(rename = "微信ClawBot")]
    WechatClawBot,
}

/// 图片或文件附件（`MessageImage`/`MessageAttachment`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attachment {
    /// 访问地址或渠道文件引用
    #[serde(rename = "ref")]
    pub reference: String,
    /// 文件名
    pub name: Option<String>,
    /// MIME 类型
    pub mime_type: Option<String>,
    /// 字节数
    pub size: Option<i64>,
}

impl Attachment {
    /// 仅有引用的附件。
    #[must_use]
    pub fn from_ref(reference: impl Into<String>) -> Self {
        Self {
            reference: reference.into(),
            name: None,
            mime_type: None,
            size: None,
        }
    }

    /// `MessageImage.from_value`：字符串即引用；字典取 `ref/url/image_url/file_url`、
    /// `name/filename`、`mime_type/content_type` 与可转整数的 `size`。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) => Some(Self::from_ref(s.clone())),
            Value::Object(_) => {
                let reference = py::first_truthy(value, &["ref", "url", "image_url", "file_url"])?
                    .as_str()?
                    .to_owned();
                let text = |keys: &[&str]| {
                    py::first_truthy(value, keys)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                Some(Self {
                    reference,
                    name: text(&["name", "filename"]),
                    mime_type: text(&["mime_type", "content_type"]),
                    size: py::get(value, "size").and_then(py_int_value),
                })
            }
            _ => None,
        }
    }

    /// `MessageImage.normalize_list`：空值为 `None`，单值视为列表，全部无效时为 `None`。
    #[must_use]
    pub fn normalize_list(values: Option<&Value>) -> Option<Vec<Self>> {
        let values = values.filter(|v| py::truthy(v))?;
        let items: Vec<Self> = match values {
            Value::Array(items) => items.iter().filter_map(Self::from_value).collect(),
            other => Self::from_value(other).into_iter().collect(),
        };
        (!items.is_empty()).then_some(items)
    }
}

/// Python `int(value)`：整数原样，浮点截断，布尔为 0/1，字符串按 `int(str)` 解析。
#[must_use]
pub fn py_int_value(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            n.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
        }),
        Value::String(s) => py::py_int(s),
        _ => None,
    }
}

/// 渠道入站消息。字段顺序与 Python `model_dump()` 一致。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IncomingMessage {
    /// 用户 ID（字符串或整数）
    pub userid: Option<Value>,
    /// 用户名（字符串或整数）
    pub username: Option<Value>,
    /// 渠道依据管理员名单得出的授权事实
    pub is_channel_admin: Option<bool>,
    /// 渠道
    pub channel: Option<Channel>,
    /// 来源（渠道配置名）
    pub source: Option<String>,
    /// 文本
    pub text: Option<String>,
    /// 时间
    pub date: Option<String>,
    /// 消息方向
    pub action: Option<i64>,
    /// 是否按钮回调
    pub is_callback: Option<bool>,
    /// 消息 ID（字符串或整数）
    pub message_id: Option<Value>,
    /// 聊天 ID
    pub chat_id: Option<String>,
    /// 回复目标消息 ID
    pub reply_to_message_id: Option<Value>,
    /// 原始回调查询
    pub callback_query: Option<Value>,
    /// 图片
    pub images: Option<Vec<Attachment>>,
    /// 语音引用
    pub audio_refs: Option<Vec<String>>,
    /// 文件
    pub files: Option<Vec<Attachment>>,
    /// 结构化回调数据
    pub callback_data: Option<String>,
    /// 平台给出的投递标识，重试时不变；只用于去重，不属于消息数据。
    #[serde(skip)]
    pub delivery_id: Option<String>,
}

impl IncomingMessage {
    /// 指定渠道与来源的空消息（其余字段取 Python 默认值）。
    #[must_use]
    pub fn new(channel: Channel, source: &str) -> Self {
        Self {
            userid: None,
            username: None,
            is_channel_admin: None,
            channel: Some(channel),
            source: Some(source.to_owned()),
            text: None,
            date: None,
            action: Some(0),
            is_callback: Some(false),
            message_id: None,
            chat_id: None,
            reply_to_message_id: None,
            callback_query: None,
            images: None,
            audio_refs: None,
            files: None,
            callback_data: None,
            delivery_id: None,
        }
    }

    /// `to_dict()`。
    #[must_use]
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}
