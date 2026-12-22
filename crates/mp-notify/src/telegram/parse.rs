//! Telegram 回调解析（Python `TelegramModule.message_parser`）。

use serde_json::{Value, json};

use crate::admin;
use crate::incoming::{Attachment, Channel, IncomingMessage, py_int_value};
use crate::py::{self, JsonMap};
use crate::runtime::BoxFuture;
use crate::telegram::client::{SendMsg, Telegram};

/// 非管理员执行命令时的提示。
pub const ADMIN_ONLY_REPLY: &str = "只有管理员才有权限执行此命令";
/// 不在白名单时的提示。
pub const NOT_WHITELISTED_REPLY: &str = "你不在用户白名单中，无法使用此机器人";

/// 解析时需要的客户端能力。
pub trait TelegramReplier: Send + Sync {
    /// 机器人用户名（用于去掉 `@bot` 提及）。
    fn bot_username(&self) -> Option<String>;
    /// `client.send_msg(title=..., userid=...)`。
    fn send_msg<'a>(&'a self, title: &'a str, userid: &'a Value) -> BoxFuture<'a, ()>;
    /// `client.answer_callback_query(callback_query_id=..., text=..., show_alert=...)`。
    fn answer_callback_query<'a>(
        &'a self,
        callback_query_id: &'a Value,
        text: &'a str,
        show_alert: bool,
    ) -> BoxFuture<'a, ()>;
}

impl TelegramReplier for Telegram {
    fn bot_username(&self) -> Option<String> {
        Telegram::bot_username(self).map(str::to_owned)
    }

    fn send_msg<'a>(&'a self, title: &'a str, userid: &'a Value) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let msg = SendMsg {
                title: Some(title.to_owned()),
                userid: (!userid.is_null()).then(|| py::py_str(userid)),
                ..SendMsg::default()
            };
            Telegram::send_msg(self, &msg).await;
        })
    }

    fn answer_callback_query<'a>(
        &'a self,
        callback_query_id: &'a Value,
        text: &'a str,
        show_alert: bool,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            Telegram::answer_callback_query(self, callback_query_id, Some(text), show_alert).await;
        })
    }
}

/// `obj.get(key, {})`：缺失时为空字典；存在但不是字典时 `.get` 抛 `AttributeError`。
fn get_dict<'a>(value: Option<&'a JsonMap>, key: &str) -> Result<Option<&'a JsonMap>, String> {
    match value.and_then(|m| m.get(key)) {
        None => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(other) => Err(format!(
            "'{}' object has no attribute 'get'",
            py::type_name(other)
        )),
    }
}

fn field<'a>(map: Option<&'a JsonMap>, key: &str) -> Option<&'a Value> {
    map.and_then(|m| m.get(key))
}

fn reject(config: &JsonMap, user: &Value) -> bool {
    admin::should_reject(
        config,
        "TELEGRAM_ADMINS",
        &admin::telegram_admins(config),
        &[Some(user)],
    )
}

fn is_admin(config: &JsonMap, user: &Value) -> bool {
    admin::matches(&admin::telegram_admins(config), &[Some(user)])
}

/// `message_parser`：解析 Webhook/轮询转交的更新（可多重 JSON 编码，可包在 `message` 里）。
pub async fn parse_message(
    source: &str,
    config: &JsonMap,
    body: &str,
    client: &dyn TelegramReplier,
) -> Result<Option<IncomingMessage>, String> {
    let Some(value) = crate::wechat::parse::load_json_repeatedly(body) else {
        tracing::debug!(target: "mp_notify", "解析Telegram消息失败");
        return Ok(None);
    };
    let Value::Object(mut message) = value else {
        tracing::debug!(target: "mp_notify", "Telegram消息格式无效");
        return Ok(None);
    };
    if let Some(Value::Object(nested)) = message.get("message") {
        message = nested.clone();
    }
    if message.is_empty() {
        return Ok(None);
    }
    if message.contains_key("callback_query") {
        return handle_callback(source, config, &message, client).await;
    }
    handle_text(source, config, &message, client).await
}

async fn handle_callback(
    source: &str,
    config: &JsonMap,
    message: &JsonMap,
    client: &dyn TelegramReplier,
) -> Result<Option<IncomingMessage>, String> {
    let query = get_dict(Some(message), "callback_query")?;
    let user = get_dict(query, "from")?;
    let data = field(query, "data").cloned().unwrap_or_else(|| json!(""));
    let user_id = field(user, "id").cloned().unwrap_or(Value::Null);
    let user_name = field(user, "username").cloned();
    if !(py::truthy(&data) && py::truthy(&user_id)) {
        return Ok(None);
    }
    let data_text = py::py_str(&data);
    if py::strip(&data_text).starts_with('/') && reject(config, &user_id) {
        let id = field(query, "id").cloned().unwrap_or(Value::Null);
        client
            .answer_callback_query(&id, ADMIN_ONLY_REPLY, true)
            .await;
        return Ok(None);
    }
    let query_message = get_dict(query, "message")?;
    let chat = get_dict(query_message, "chat")?;
    let chat_id = field(chat, "id").map_or_else(String::new, py::py_str);
    let mut msg = IncomingMessage::new(Channel::Telegram, source);
    msg.is_channel_admin = Some(is_admin(config, &user_id));
    msg.userid = Some(user_id);
    msg.username = user_name.filter(|v| !v.is_null());
    msg.text = Some(format!("CALLBACK:{data_text}"));
    msg.is_callback = Some(true);
    msg.callback_data = Some(data_text);
    msg.message_id = field(query_message, "message_id")
        .cloned()
        .filter(|v| !v.is_null());
    msg.chat_id = Some(chat_id);
    msg.callback_query = query.map(|q| Value::Object(q.clone()));
    msg.delivery_id = field(query, "id")
        .filter(|id| py::truthy(id))
        .map(|id| format!("callback:{}", py::py_str(id)));
    Ok(Some(msg))
}

async fn handle_text(
    source: &str,
    config: &JsonMap,
    msg: &JsonMap,
    client: &dyn TelegramReplier,
) -> Result<Option<IncomingMessage>, String> {
    let text_value = py::or_chain(&[msg.get("text"), msg.get("caption")]);
    let mut text = text_value
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let message_id = msg.get("message_id").cloned().filter(|v| !v.is_null());
    let from = get_dict(Some(msg), "from")?;
    let user_id = field(from, "id").cloned().unwrap_or(Value::Null);
    let user_name = field(from, "username").cloned().filter(|v| !v.is_null());
    let chat_id = field(get_dict(Some(msg), "chat")?, "id")
        .cloned()
        .unwrap_or(Value::Null);
    let reply_to = py::or_dict_get(msg.get("reply_to_message"), "message_id")?
        .cloned()
        .filter(|v| !v.is_null());
    if let Some(t) = &text {
        let entities = py::or_chain(&[msg.get("entities"), msg.get("caption_entities")]);
        text = Some(embed_entity_links(t, &entities));
    }
    text = append_reply_markup_links(text, msg.get("reply_markup"))?;
    let images = extract_images(msg)?;
    let audio_refs = extract_audio_refs(msg)?;
    let files = extract_files(msg);
    if !py::truthy(&user_id) {
        return Ok(None);
    }
    if text.is_none() && images.is_none() && audio_refs.is_none() && files.is_none() {
        return Ok(None);
    }
    let cleaned = text.map(|t| clean_bot_mention(&t, client.bot_username().as_deref()));
    let user_list = config.get("TELEGRAM_USERS").filter(|v| py::truthy(v));
    if let Some(cleaned) = cleaned.as_deref().filter(|c| c.starts_with('/')) {
        let _ = cleaned;
        if reject(config, &user_id) {
            client.send_msg(ADMIN_ONLY_REPLY, &user_id).await;
            return Ok(None);
        }
    } else if let Some(list) = user_list {
        let list = list
            .as_str()
            .ok_or_else(|| format!("'{}' object has no attribute 'split'", py::type_name(list)))?;
        if !list.split(',').any(|item| item == py::py_str(&user_id)) {
            client.send_msg(NOT_WHITELISTED_REPLY, &user_id).await;
            return Ok(None);
        }
    }
    let mut out = IncomingMessage::new(Channel::Telegram, source);
    out.is_channel_admin = Some(is_admin(config, &user_id));
    out.userid = Some(user_id);
    out.username = user_name;
    out.text = cleaned;
    out.delivery_id = message_id
        .as_ref()
        .map(|id| format!("{}:{}", py::py_str(&chat_id), py::py_str(id)));
    out.message_id = message_id;
    out.chat_id = py::truthy(&chat_id).then(|| py::py_str(&chat_id));
    out.reply_to_message_id = reply_to;
    out.images = images;
    out.audio_refs = audio_refs;
    out.files = files;
    Ok(Some(out))
}

/// `_embed_entity_links`：把 `text_link` 实体的地址以 `显示文本(url)` 形式嵌入（按 UTF-16 偏移，倒序处理）。
#[must_use]
pub fn embed_entity_links(text: &str, entities: &Value) -> String {
    let Some(entities) = entities.as_array().filter(|e| !e.is_empty()) else {
        return text.to_owned();
    };
    let mut links: Vec<&Value> = entities
        .iter()
        .filter(|e| {
            e.get("type").and_then(Value::as_str) == Some("text_link")
                && e.get("url").is_some_and(py::truthy)
        })
        .collect();
    let offset_of = |e: &Value| e.get("offset").and_then(Value::as_i64).unwrap_or(0);
    links.sort_by_key(|e| std::cmp::Reverse(offset_of(e)));
    let mut text = text.to_owned();
    for entity in links {
        let offset = usize::try_from(offset_of(entity)).unwrap_or(0);
        let length =
            usize::try_from(entity.get("length").and_then(Value::as_i64).unwrap_or(0)).unwrap_or(0);
        let url = py::py_str(entity.get("url").unwrap_or(&Value::Null));
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let start16 = offset.min(utf16.len());
        let end16 = (offset + length).min(utf16.len());
        let char_offset = String::from_utf16_lossy(&utf16[..start16]).chars().count();
        let char_length = String::from_utf16_lossy(&utf16[start16..end16])
            .chars()
            .count();
        let chars: Vec<char> = text.chars().collect();
        let a = char_offset.min(chars.len());
        let b = (char_offset + char_length).min(chars.len());
        let display: String = chars[a..b].iter().collect();
        let before: String = chars[..a].iter().collect();
        let after: String = chars[b..].iter().collect();
        text = format!("{before}{display}({url}){after}");
    }
    text
}

/// `_append_reply_markup_links`：把内联键盘中的 URL 按钮附在文本后。
pub fn append_reply_markup_links(
    text: Option<String>,
    reply_markup: Option<&Value>,
) -> Result<Option<String>, String> {
    let Some(markup) = reply_markup.filter(|v| py::truthy(v)) else {
        return Ok(text);
    };
    let keyboard = py::dict_get(markup, "inline_keyboard")?;
    let Some(rows) = keyboard.filter(|v| py::truthy(v)).and_then(Value::as_array) else {
        return Ok(text);
    };
    let mut lines = Vec::new();
    for row in rows {
        for button in row.as_array().map_or(&[][..], Vec::as_slice) {
            let label = py::dict_get(button, "text")?.map_or_else(String::new, py::py_str);
            if let Some(url) = py::get(button, "url").filter(|v| py::truthy(v)) {
                lines.push(format!("{label}({})", py::py_str(url)));
            }
        }
    }
    if lines.is_empty() {
        return Ok(text);
    }
    let buttons = lines.join("\n");
    Ok(Some(match text.filter(|t| !t.is_empty()) {
        Some(text) => format!("{text}\n{buttons}"),
        None => buttons,
    }))
}

fn size_of(value: Option<&Value>) -> Option<i64> {
    value.and_then(py_int_value)
}

fn opt_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

/// `_extract_images`：照片取最大尺寸；`image/*` 文档也视为图片。
pub fn extract_images(msg: &JsonMap) -> Result<Option<Vec<Attachment>>, String> {
    let mut images = Vec::new();
    if let Some(Value::Array(photos)) = msg.get("photo").filter(|v| py::truthy(v))
        && let Some(largest) = photos.last()
        && let Some(file_id) = py::dict_get(largest, "file_id")?.filter(|v| py::truthy(v))
    {
        images.push(Attachment {
            reference: format!("tg://file_id/{}", py::py_str(file_id)),
            name: None,
            mime_type: Some("image/jpeg".to_owned()),
            size: size_of(py::get(largest, "file_size")),
        });
    }
    if let Some(document) = msg.get("document").filter(|v| py::truthy(v)) {
        let file_id = py::dict_get(document, "file_id")?;
        let mime = match py::get(document, "mime_type") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                return Err(format!(
                    "'{}' object has no attribute 'startswith'",
                    py::type_name(other)
                ));
            }
        };
        if let Some(file_id) = file_id.filter(|v| py::truthy(v))
            && mime.starts_with("image/")
        {
            images.push(Attachment {
                reference: format!("tg://file_id/{}", py::py_str(file_id)),
                name: opt_string(py::get(document, "file_name")),
                mime_type: opt_string(py::get(document, "mime_type")),
                size: size_of(py::get(document, "file_size")),
            });
        }
    }
    Ok((!images.is_empty()).then_some(images))
}

/// `_extract_audio_refs`：语音与音频文件引用。
pub fn extract_audio_refs(msg: &JsonMap) -> Result<Option<Vec<String>>, String> {
    let mut refs = Vec::new();
    for (key, prefix) in [
        ("voice", "tg://voice_file_id/"),
        ("audio", "tg://audio_file_id/"),
    ] {
        if let Some(item) = msg.get(key).filter(|v| py::truthy(v))
            && let Some(file_id) = py::dict_get(item, "file_id")?.filter(|v| py::truthy(v))
        {
            refs.push(format!("{prefix}{}", py::py_str(file_id)));
        }
    }
    Ok((!refs.is_empty()).then_some(refs))
}

/// `_extract_files`：非图片文档。
#[must_use]
pub fn extract_files(msg: &JsonMap) -> Option<Vec<Attachment>> {
    let document = msg.get("document")?.as_object()?;
    let file_id = document.get("file_id").filter(|v| py::truthy(v))?;
    let mime = document
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if mime.starts_with("image/") {
        return None;
    }
    Some(vec![Attachment {
        reference: format!("tg://document_file_id/{}", py::py_str(file_id)),
        name: opt_string(document.get("file_name")),
        mime_type: opt_string(document.get("mime_type")),
        size: size_of(document.get("file_size")),
    }])
}

/// `_clean_bot_mention`：去掉 `@bot` 提及并折叠空白。
#[must_use]
pub fn clean_bot_mention(text: &str, bot_username: Option<&str>) -> String {
    let Some(username) = bot_username.filter(|u| !u.is_empty()) else {
        return text.to_owned();
    };
    if text.is_empty() {
        return String::new();
    }
    let mention = format!("@{username}");
    let mut cleaned = text.to_owned();
    if let Some(rest) = cleaned.strip_prefix(&mention) {
        cleaned = py::lstrip(rest).to_owned();
    }
    let cleaned = py::strip(&cleaned.replace(&mention, "")).to_owned();
    py::strip(&py::collapse_whitespace(&cleaned)).to_owned()
}
