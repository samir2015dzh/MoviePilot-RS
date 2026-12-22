//! 下载链发送的通知消息（Python `app/schemas/message.py` 的 `Message`）。
//!
//! [`NotificationMessage::model_dump`] 对齐 `Message.model_dump(mode="json")`：全部字段按模型声明顺序输出，
//! 下载通知的 Outbox 快照（`download.added.notification`）就是 `{"message": model_dump}`。

use serde_json::{Map, Value};

/// 消息类型 `MessageType.Download`。
pub const MTYPE_DOWNLOAD: &str = "资源下载";
/// 消息类型 `MessageType.Manual`。
pub const MTYPE_MANUAL: &str = "手动处理";
/// 消息类型 `MessageType.Subscribe`。
pub const MTYPE_SUBSCRIBE: &str = "订阅";
/// 内容类型 `ContentType.DownloadAdded`。
pub const CTYPE_DOWNLOAD_ADDED: &str = "downloadAdded";
/// 内容类型 `ContentType.SubscribeAdded`。
pub const CTYPE_SUBSCRIBE_ADDED: &str = "subscribeAdded";
/// 内容类型 `ContentType.SubscribeComplete`。
pub const CTYPE_SUBSCRIBE_COMPLETE: &str = "subscribeComplete";

/// 通知消息（`Message`）。只列出下载链会赋值的字段，其余在输出时取模型默认值。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NotificationMessage {
    /// 消息渠道（`NotificationChannel` 取值）。
    pub channel: Option<String>,
    /// 消息来源。
    pub source: Option<String>,
    /// 消息类型取值。
    pub mtype: Option<String>,
    /// 内容类型取值。
    pub ctype: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 正文。
    pub text: Option<String>,
    /// 图片。
    pub image: Option<String>,
    /// 独立海报。
    pub poster: Option<String>,
    /// 链接。
    pub link: Option<String>,
    /// 用户 ID（字符串或整数）。
    pub userid: Value,
    /// 用户名。
    pub username: Option<String>,
}

fn text(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |s| Value::String(s.clone()))
}

impl NotificationMessage {
    /// `model_dump(mode="json")`。
    #[must_use]
    pub fn model_dump(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("channel".into(), text(self.channel.as_ref()));
        out.insert("source".into(), text(self.source.as_ref()));
        out.insert("mtype".into(), text(self.mtype.as_ref()));
        out.insert("ctype".into(), text(self.ctype.as_ref()));
        out.insert("title".into(), text(self.title.as_ref()));
        out.insert("text".into(), text(self.text.as_ref()));
        out.insert("image".into(), text(self.image.as_ref()));
        out.insert("native_image".into(), Value::Bool(false));
        out.insert("poster".into(), text(self.poster.as_ref()));
        for key in ["voice_path", "file_path", "file_name", "voice_caption"] {
            out.insert(key.into(), Value::Null);
        }
        out.insert("link".into(), text(self.link.as_ref()));
        out.insert("userid".into(), self.userid.clone());
        out.insert("username".into(), text(self.username.as_ref()));
        out.insert("date".into(), Value::Null);
        out.insert("action".into(), Value::from(1));
        out.insert("targets".into(), Value::Null);
        out.insert("buttons".into(), Value::Null);
        out.insert("force_reply".into(), Value::Bool(false));
        out.insert("original_message_id".into(), Value::Null);
        out.insert("original_chat_id".into(), Value::Null);
        out.insert("private_delivery".into(), Value::Bool(false));
        out.insert("disable_web_page_preview".into(), Value::Null);
        out.insert("parse_mode".into(), Value::Null);
        out.insert("rich_message".into(), Value::Null);
        out.insert("rich_content".into(), Value::Null);
        out.insert("save_history".into(), Value::Bool(true));
        out
    }

    /// 从 `model_dump` 快照恢复（`Message.model_validate(snapshot)` 中下载链用到的字段）。
    #[must_use]
    pub fn from_snapshot(snapshot: &Map<String, Value>) -> Self {
        let get = |key: &str| match snapshot.get(key) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        Self {
            channel: get("channel"),
            source: get("source"),
            mtype: get("mtype"),
            ctype: get("ctype"),
            title: get("title"),
            text: get("text"),
            image: get("image"),
            poster: get("poster"),
            link: get("link"),
            userid: snapshot.get("userid").cloned().unwrap_or(Value::Null),
            username: get("username"),
        }
    }
}

/// `message.image`/`poster` 的取值：空串在 Python `Message(image="")` 中保持空串，`or None` 写法时为 `None`。
#[must_use]
pub fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}
