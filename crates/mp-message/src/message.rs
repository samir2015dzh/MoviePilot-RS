//! 通知消息模型（Python `app/schemas/message.py` 的 `Message` 与 `NotificationContent`）。

use mp_notify::cards::{MediaCard, TorrentCard};
use mp_notify::py;
use serde_json::{Map, Value, json};

/// 业务类型 `MessageType` 的全部取值（声明顺序）。
pub const MESSAGE_TYPES: [&str; 8] = [
    "资源下载",
    "整理入库",
    "订阅",
    "站点",
    "媒体服务器",
    "手动处理",
    "插件",
    "其它",
];
/// 业务类型 `MessageType.Organize`。
pub const MTYPE_ORGANIZE: &str = "整理入库";
/// 业务类型 `MessageType.SiteMessage`。
pub const MTYPE_SITE: &str = "站点";
/// 业务类型 `MessageType.Manual`。
pub const MTYPE_MANUAL: &str = "手动处理";
/// 业务类型 `MessageType.Other`。
pub const MTYPE_OTHER: &str = "其它";
/// 模板类型 `ContentType.OrganizeSuccess`。
pub const CTYPE_ORGANIZE_SUCCESS: &str = "organizeSuccess";

/// 后台任务会话使用的内部占位用户 ID（`SYSTEM_INTERNAL_USER_ID`），不能作为真实接收人。
const SYSTEM_INTERNAL_USER_ID: &str = "system";

/// 通知的路由范围（`_notification_route_scope`）：只在运行时使用，不写入消息数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteScope {
    /// 管理员；没有个人绑定时可用渠道配置的默认目标。
    Admin,
    /// 指定用户；只发往其绑定的渠道。
    User,
    /// 全部用户；按各渠道的默认规则投递。
    All,
}

impl RouteScope {
    /// Python 中的取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
            Self::All => "all",
        }
    }
}

/// 专用正文的语法（`NotificationTextFormat`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFormat {
    /// 企业微信智能机器人的 Markdown。
    Markdown,
    /// Telegram Rich Message。
    RichMarkdown,
}

/// 随标题一起发送的候选列表，由各渠道自行排版（`post_medias_message`、`post_torrents_message`）。
#[derive(Debug, Clone, PartialEq)]
pub enum Cards {
    /// 媒体候选。
    Medias(Vec<MediaCard>),
    /// 资源候选。
    Torrents(Vec<TorrentCard>),
}

/// 一条通知消息；字段含义与默认值同 Python 模型。
// 字段一一对应 Python 模型，布尔项合并成枚举反而对不上契约。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// 消息渠道（`NotificationChannel` 取值）；为空时发往全部渠道。
    pub channel: Option<String>,
    /// 来源：渠道实例名称；为空时不限实例。
    pub source: Option<String>,
    /// 业务类型取值。
    pub mtype: Option<String>,
    /// 模板类型取值。
    pub ctype: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 正文。
    pub text: Option<String>,
    /// 图片。
    pub image: Option<String>,
    /// 图片按完整原图发送。
    pub native_image: bool,
    /// 独立海报。
    pub poster: Option<String>,
    /// 语音文件路径。
    pub voice_path: Option<String>,
    /// 本地附件路径。
    pub file_path: Option<String>,
    /// 附件显示名。
    pub file_name: Option<String>,
    /// 语音说明。
    pub voice_caption: Option<String>,
    /// 链接。
    pub link: Option<String>,
    /// 接收用户在渠道内的标识（文本或整数）。
    pub userid: Value,
    /// 关联的本地用户名（文本或整数）。
    pub username: Value,
    /// 时间。
    pub date: Option<String>,
    /// 方向：0 接收，1 发送。
    pub action: Option<i64>,
    /// 各渠道的目标标识。
    pub targets: Option<Map<String, Value>>,
    /// 按钮。
    pub buttons: Option<Value>,
    /// 强制回复。
    pub force_reply: bool,
    /// 原消息 ID（文本或整数）。
    pub original_message_id: Value,
    /// 原消息会话。
    pub original_chat_id: Option<String>,
    /// 只能私聊投递。
    pub private_delivery: bool,
    /// 关闭链接预览。
    pub disable_web_page_preview: Option<bool>,
    /// 文本格式。
    pub parse_mode: Option<String>,
    /// 富文本正文。
    pub rich_message: Option<String>,
    /// 结构化正文（`{title, blocks: [{title, text}]}`）。
    pub rich_content: Option<Value>,
    /// 是否写消息历史。
    pub save_history: bool,
    /// 路由范围。
    pub scope: Option<RouteScope>,
    /// 候选列表；只在运行时使用，不写入消息数据。
    pub cards: Option<Cards>,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            channel: None,
            source: None,
            mtype: None,
            ctype: None,
            title: None,
            text: None,
            image: None,
            native_image: false,
            poster: None,
            voice_path: None,
            file_path: None,
            file_name: None,
            voice_caption: None,
            link: None,
            userid: Value::Null,
            username: Value::Null,
            date: None,
            action: Some(1),
            targets: None,
            buttons: None,
            force_reply: false,
            original_message_id: Value::Null,
            original_chat_id: None,
            private_delivery: false,
            disable_web_page_preview: None,
            parse_mode: None,
            rich_message: None,
            rich_content: None,
            save_history: true,
            scope: None,
            cards: None,
        }
    }
}

/// 值为真时的 Python `str(value)`。
fn truthy_text(value: &Value) -> Option<String> {
    py::truthy(value).then(|| py::py_str(value))
}

/// 字符串去掉首尾空白后非空。
pub(crate) fn filled(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

impl Message {
    /// 接收用户的文本；空值为 `None`。
    #[must_use]
    pub fn userid_text(&self) -> Option<String> {
        truthy_text(&self.userid)
    }

    /// 关联用户名的文本；空值为 `None`。
    #[must_use]
    pub fn username_text(&self) -> Option<String> {
        truthy_text(&self.username)
    }

    /// `_normalize_notification_for_dispatch`：内部占位用户 ID 不作为接收人。
    pub(crate) fn clear_internal_userid(&mut self) {
        if let Value::String(text) = &self.userid
            && py::strip(text).to_lowercase() == SYSTEM_INTERNAL_USER_ID
        {
            self.userid = Value::Null;
        }
    }

    /// `channel_text`：按语法排版结构化正文；没有结构化正文时为 `None`。
    #[must_use]
    pub fn channel_text(&self, format: TextFormat) -> Option<String> {
        let content = self.rich_content.as_ref()?.as_object()?;
        let blocks: &[Value] = content
            .get("blocks")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let title = content.get("title").and_then(Value::as_str);
        Some(render_notification(title, blocks, format))
    }

    /// `model_dump(mode="json")`：全部字段按模型声明顺序输出。
    #[must_use]
    pub fn model_dump(&self) -> Map<String, Value> {
        let fields = [
            ("channel", json!(self.channel)),
            ("source", json!(self.source)),
            ("mtype", json!(self.mtype)),
            ("ctype", json!(self.ctype)),
            ("title", json!(self.title)),
            ("text", json!(self.text)),
            ("image", json!(self.image)),
            ("native_image", json!(self.native_image)),
            ("poster", json!(self.poster)),
            ("voice_path", json!(self.voice_path)),
            ("file_path", json!(self.file_path)),
            ("file_name", json!(self.file_name)),
            ("voice_caption", json!(self.voice_caption)),
            ("link", json!(self.link)),
            ("userid", self.userid.clone()),
            ("username", self.username.clone()),
            ("date", json!(self.date)),
            ("action", json!(self.action)),
            ("targets", json!(self.targets)),
            ("buttons", json!(self.buttons)),
            ("force_reply", json!(self.force_reply)),
            ("original_message_id", self.original_message_id.clone()),
            ("original_chat_id", json!(self.original_chat_id)),
            ("private_delivery", json!(self.private_delivery)),
            (
                "disable_web_page_preview",
                json!(self.disable_web_page_preview),
            ),
            ("parse_mode", json!(self.parse_mode)),
            ("rich_message", json!(self.rich_message)),
            ("rich_content", json!(self.rich_content)),
            ("save_history", json!(self.save_history)),
        ];
        fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    /// 从字段字典构造（`Message.model_validate`）：缺少的字段取默认值，类型不符时指出字段名，未知字段忽略。
    ///
    /// # Errors
    ///
    /// 字段类型与模型不符。
    pub fn from_map(map: &Map<String, Value>) -> Result<Self, String> {
        let mut message = Self::default();
        for (name, value) in map {
            message.assign(name, value)?;
        }
        Ok(message)
    }

    fn assign(&mut self, name: &str, value: &Value) -> Result<(), String> {
        let invalid = || format!("{name} 的类型无效");
        let text = || match value {
            Value::Null => Ok(None),
            Value::String(text) => Ok(Some(text.clone())),
            _ => Err(invalid()),
        };
        let flag = || value.as_bool().ok_or_else(invalid);
        let identity = || match value {
            Value::Null | Value::String(_) => Ok(value.clone()),
            Value::Number(number) if number.is_i64() || number.is_u64() => Ok(value.clone()),
            _ => Err(invalid()),
        };
        match name {
            "channel" => self.channel = text()?,
            "source" => self.source = text()?,
            "mtype" => {
                let mtype = text()?;
                if mtype
                    .as_deref()
                    .is_some_and(|mtype| !MESSAGE_TYPES.contains(&mtype))
                {
                    return Err(invalid());
                }
                self.mtype = mtype;
            }
            "ctype" => self.ctype = text()?,
            "title" => self.title = text()?,
            "text" => self.text = text()?,
            "image" => self.image = text()?,
            "native_image" => self.native_image = flag()?,
            "poster" => self.poster = text()?,
            "voice_path" => self.voice_path = text()?,
            "file_path" => self.file_path = text()?,
            "file_name" => self.file_name = text()?,
            "voice_caption" => self.voice_caption = text()?,
            "link" => self.link = text()?,
            "userid" => self.userid = identity()?,
            "username" => self.username = identity()?,
            "date" => self.date = text()?,
            "action" => {
                self.action = match value {
                    Value::Null => None,
                    _ => Some(value.as_i64().ok_or_else(invalid)?),
                }
            }
            "targets" => {
                self.targets = match value {
                    Value::Null => None,
                    Value::Object(targets) => Some(targets.clone()),
                    _ => return Err(invalid()),
                }
            }
            "buttons" => {
                self.buttons = match value {
                    Value::Null => None,
                    Value::Array(_) if valid_buttons(value) => Some(value.clone()),
                    _ => return Err(invalid()),
                }
            }
            "force_reply" => self.force_reply = flag()?,
            "original_message_id" => self.original_message_id = identity()?,
            "original_chat_id" => self.original_chat_id = text()?,
            "private_delivery" => self.private_delivery = flag()?,
            "disable_web_page_preview" => {
                self.disable_web_page_preview = match value {
                    Value::Null => None,
                    _ => Some(flag()?),
                }
            }
            "parse_mode" => self.parse_mode = text()?,
            "rich_message" => self.rich_message = text()?,
            "rich_content" => {
                self.rich_content = match value {
                    Value::Null => None,
                    Value::Object(_) => Some(value.clone()),
                    _ => return Err(invalid()),
                }
            }
            "save_history" => self.save_history = flag()?,
            _ => {}
        }
        Ok(())
    }
}

/// 按钮的结构：`[[{...}]]`。
pub(crate) fn valid_buttons(value: &Value) -> bool {
    value.as_array().is_some_and(|rows| {
        rows.iter().all(|row| {
            row.as_array()
                .is_some_and(|buttons| buttons.iter().all(Value::is_object))
        })
    })
}

/// `_escape_notification_text`：外部文本按数据转义，不能注入格式、链接或群体提醒。
fn escape_text(value: &str, format: TextFormat) -> String {
    const MARKS: &str = "\\`*_{}[]()#+.!|~-";
    let mut out = String::with_capacity(value.len() + 16);
    for c in value.chars() {
        match (c, format) {
            ('@', _) => out.push_str("@\u{200b}"),
            ('<', TextFormat::Markdown) => out.push('＜'),
            ('>', TextFormat::Markdown) => out.push('＞'),
            ('&', TextFormat::RichMarkdown) => out.push_str("&amp;"),
            ('<', TextFormat::RichMarkdown) => out.push_str("&lt;"),
            ('>', TextFormat::RichMarkdown) => out.push_str("&gt;"),
            (c, TextFormat::Markdown) if MARKS.contains(c) => {
                out.push('\\');
                out.push(c);
            }
            (c, TextFormat::RichMarkdown) if MARKS.contains(c) => {
                out.push_str("&#");
                out.push_str(&u32::from(c).to_string());
                out.push(';');
            }
            (c, _) => out.push(c),
        }
    }
    out
}

/// `render_notification`：标题与段落排版为指定语法。
#[must_use]
pub fn render_notification(title: Option<&str>, blocks: &[Value], format: TextFormat) -> String {
    let rich = format == TextFormat::RichMarkdown;
    let mut paragraphs = Vec::new();
    if rich && let Some(title) = filled(title) {
        paragraphs.push(format!("## {}", escape_text(title, format)));
    }
    let mut in_section = false;
    for block in blocks {
        let title = filled(block["title"].as_str()).map(|text| escape_text(text, format));
        let text = filled(block["text"].as_str()).map(|text| escape_text(text, format));
        let paragraph = match (title, text) {
            (Some(title), None) if rich => {
                in_section = true;
                format!("### {title}")
            }
            // 分节之后的标题与正文是列表项，硬换行让续行仍缩进在当前条目内。
            (Some(title), Some(text)) if rich && in_section => {
                format!("- **{title}**  \n  {}", text.replace('\n', "  \n  "))
            }
            (Some(title), Some(text)) => format!("**{title}**\n{text}"),
            (Some(title), None) => format!("**{title}**"),
            (None, Some(text)) => text,
            (None, None) => continue,
        };
        paragraphs.push(paragraph);
    }
    paragraphs.join("\n\n")
}
