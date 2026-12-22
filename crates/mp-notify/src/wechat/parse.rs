//! 企业微信回调解析（Python `WechatModule.message_parser` 与 `_parse_bot_message`）。

use serde_json::{Value, json};

use crate::admin;
use crate::incoming::{Attachment, Channel, IncomingMessage, py_int_value};
use crate::py::{self, JsonMap};
use crate::runtime::BoxFuture;
use crate::wechat::app::WeChat;
use crate::wechat::crypto::WxBizMsgCrypt;

/// 非管理员执行命令时的回复。
pub const ADMIN_ONLY_REPLY: &str = "只有管理员才有权限执行此命令";

/// 解析过程中需要回复用户时使用的发送端（Python `client.send_msg(title=..., userid=...)`）。
pub trait WechatReplier: Send + Sync {
    /// 以标题形式回复指定用户。
    fn reply<'a>(&'a self, title: &'a str, userid: &'a str) -> BoxFuture<'a, ()>;
}

impl WechatReplier for WeChat {
    fn reply<'a>(&'a self, title: &'a str, userid: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.send_msg(Some(title), None, None, Some(userid), None, false)
                .await;
        })
    }
}

/// `config.get('WECHAT_MODE', 'app') == 'bot'`。
#[must_use]
pub fn is_bot_mode(config: &JsonMap) -> bool {
    config.get("WECHAT_MODE").and_then(Value::as_str) == Some("bot")
}

/// minidom 节点首个子节点的取值结果。
enum FirstChild {
    /// 文本、注释或处理指令的 `.data`
    Data(String),
    /// 首个子节点是元素：Python 访问 `.data` 抛 `AttributeError`
    Element,
    /// 无子节点（或空数据，节点为假值）
    Missing,
}

/// `DomUtils.tag_value(root, tag)`：取根元素下（不含根本身）第一个同名后代元素的首个子节点。
fn tag_value(root: roxmltree::Node<'_, '_>, tag: &str) -> FirstChild {
    let Some(element) = root
        .descendants()
        .skip(1)
        .find(|n| n.is_element() && qualified_name(*n) == tag)
    else {
        return FirstChild::Missing;
    };
    let Some(first) = element.first_child() else {
        return FirstChild::Missing;
    };
    let data = if first.is_element() {
        return FirstChild::Element;
    } else if first.is_pi() {
        first.pi().and_then(|pi| pi.value).unwrap_or("").to_owned()
    } else {
        first.text().unwrap_or("").to_owned()
    };
    if data.is_empty() {
        FirstChild::Missing
    } else {
        FirstChild::Data(data)
    }
}

fn qualified_name(node: roxmltree::Node<'_, '_>) -> String {
    let name = node.tag_name().name();
    match node
        .tag_name()
        .namespace()
        .and_then(|ns| node.lookup_prefix(ns))
        .filter(|p| !p.is_empty())
    {
        Some(prefix) => format!("{prefix}:{name}"),
        None => name.to_owned(),
    }
}

const ELEMENT_DATA_ERROR: &str = "'Element' object has no attribute 'data'";

fn tag_text(root: roxmltree::Node<'_, '_>, tag: &str) -> Result<Option<String>, String> {
    match tag_value(root, tag) {
        FirstChild::Data(data) => Ok(Some(data)),
        FirstChild::Element => Err(ELEMENT_DATA_ERROR.to_owned()),
        FirstChild::Missing => Ok(None),
    }
}

fn reject(config: &JsonMap, user: &str) -> bool {
    admin::should_reject(
        config,
        "WECHAT_ADMINS",
        &admin::wechat_admins(config),
        &[Some(&Value::String(user.to_owned()))],
    )
}

fn message(source: &str, config: &JsonMap, user: &str, text: String) -> IncomingMessage {
    let mut msg = IncomingMessage::new(Channel::Wechat, source);
    msg.userid = Some(json!(user));
    msg.username = Some(json!(user));
    msg.is_channel_admin = Some(admin::matches(
        &admin::wechat_admins(config),
        &[Some(&Value::String(user.to_owned()))],
    ));
    msg.text = Some(text);
    msg
}

/// `message_parser`：按配置选择自建应用（加密 XML）或智能机器人（JSON）解析。
/// `args` 为回调查询参数（`msg_signature`、`timestamp`、`nonce`）。
pub async fn parse_message(
    source: &str,
    config: &JsonMap,
    body: &str,
    args: &JsonMap,
    replier: Option<&dyn WechatReplier>,
) -> Option<IncomingMessage> {
    let result = if is_bot_mode(config) {
        parse_bot(source, config, body, replier).await
    } else {
        parse_app(source, config, body, args, replier).await
    };
    match result {
        Ok(message) => message,
        Err(error) => {
            tracing::error!(target: "mp_notify", "微信消息处理发生错误：{error}");
            None
        }
    }
}

#[allow(clippy::too_many_lines)] // 按 Python 的消息类型分支顺序展开，便于逐段对照
async fn parse_app(
    source: &str,
    config: &JsonMap,
    body: &str,
    args: &JsonMap,
    replier: Option<&dyn WechatReplier>,
) -> Result<Option<IncomingMessage>, String> {
    let arg = |key: &str| py::config_str(args, key);
    let (Some(signature), Some(timestamp), Some(nonce)) =
        (arg("msg_signature"), arg("timestamp"), arg("nonce"))
    else {
        tracing::debug!(target: "mp_notify", "微信请求参数错误");
        return Ok(None);
    };
    let text_of = |key: &str| config.get(key).and_then(Value::as_str);
    let crypt = WxBizMsgCrypt::new(
        text_of("WECHAT_TOKEN"),
        text_of("WECHAT_ENCODING_AESKEY"),
        text_of("WECHAT_CORPID"),
    )
    .map_err(|e| e.to_string())?;
    if body.is_empty() {
        tracing::debug!(target: "mp_notify", "微信请求数据为空");
        return Ok(None);
    }
    let (code, plain) = crypt
        .decrypt_msg(body, &signature, &timestamp, &nonce)
        .map_err(|e| e.to_string())?;
    if code != 0 {
        tracing::error!(target: "mp_notify", "解密微信消息失败 DecryptMsg ret = {code}");
        return Ok(None);
    }
    let plain = plain.unwrap_or_default();
    let xml = std::str::from_utf8(&plain).map_err(|e| e.to_string())?;
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let root = doc.root_element();
    let msg_type = tag_text(root, "MsgType")?;
    let event = tag_text(root, "Event")?;
    let user = tag_text(root, "FromUserName")?;
    let (Some(msg_type), Some(user)) = (msg_type, user) else {
        tracing::warn!(target: "mp_notify", "解析不到消息类型和用户ID");
        return Ok(None);
    };
    let mut content: Option<String> = None;
    let mut images = None;
    let mut audio_refs = None;
    let mut files = None;
    if msg_type == "event" && event.as_deref() == Some("click") {
        if reject(config, &user) {
            if let Some(replier) = replier {
                replier.reply(ADMIN_ONLY_REPLY, &user).await;
            }
            return Ok(None);
        }
        content = tag_text(root, "EventKey")?;
    } else if msg_type == "text" {
        content = Some(tag_text(root, "Content")?.unwrap_or_default());
    } else if msg_type == "image" {
        let media_id = tag_text(root, "MediaId")?;
        let pic_url = tag_text(root, "PicUrl")?;
        if let Some(media_id) = media_id {
            images = Some(vec![Attachment::from_ref(format!(
                "wxwork://media_id/{media_id}"
            ))]);
        } else if let Some(pic_url) = pic_url {
            images = Some(vec![Attachment::from_ref(pic_url)]);
        }
    } else if msg_type == "voice" {
        let media_id = tag_text(root, "MediaId")?;
        let recognition = tag_text(root, "Recognition")?.unwrap_or_default();
        content = Some(py::strip(&recognition).to_owned());
        if let Some(media_id) = media_id {
            audio_refs = Some(vec![format!("wxwork://voice_media_id/{media_id}")]);
        }
    } else if msg_type == "file" {
        let media_id = tag_text(root, "MediaId")?;
        let file_name = tag_text(root, "FileName")?;
        if let Some(media_id) = media_id {
            files = Some(vec![Attachment {
                reference: format!("wxwork://file_media_id/{media_id}"),
                name: file_name,
                mime_type: None,
                size: None,
            }]);
        }
    } else {
        return Ok(None);
    }
    let content = content.unwrap_or_default();
    if content.starts_with('/') && reject(config, &user) {
        if let Some(replier) = replier {
            replier.reply(ADMIN_ONLY_REPLY, &user).await;
        }
        return Ok(None);
    }
    if content.is_empty() && images.is_none() && audio_refs.is_none() && files.is_none() {
        return Ok(None);
    }
    let mut msg = message(source, config, &user, content);
    msg.images = images;
    msg.audio_refs = audio_refs;
    msg.files = files;
    // 企业微信重试时不变的标识：消息用 MsgId，事件用发送人、时间与菜单键。
    msg.delivery_id = match tag_text(root, "MsgId").unwrap_or_default() {
        Some(id) => Some(id),
        None => tag_text(root, "CreateTime")
            .unwrap_or_default()
            .map(|time| format!("{user}:{time}:{}", msg.text.as_deref().unwrap_or_default())),
    };
    Ok(Some(msg))
}

/// `json.loads` 直到结果不是字符串。
pub(crate) fn load_json_repeatedly(body: &str) -> Option<Value> {
    let mut value = crate::http::json_loads(body).ok()?;
    while let Value::String(inner) = &value {
        value = crate::http::json_loads(inner).ok()?;
    }
    Some(value)
}

/// `re.sub(r"@\S+", "", text)`。
fn strip_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '@' && chars.peek().is_some_and(|n| !py::is_py_space(*n)) {
            while chars.peek().is_some_and(|n| !py::is_py_space(*n)) {
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `WeChatBot._extract_text_from_body`。
pub fn extract_bot_text(body: Option<&JsonMap>) -> Result<Option<String>, String> {
    let get = |key: &str| body.and_then(|b| b.get(key));
    let msgtype = get("msgtype");
    let mut parts: Vec<String> = Vec::new();
    match msgtype.and_then(Value::as_str) {
        Some("text") => {
            let text = py::or_str_strip(py::or_dict_get(get("text"), "content")?)?;
            if !text.is_empty() {
                parts.push(text);
            }
        }
        Some("voice") => {
            let text = py::or_str_strip(py::or_dict_get(get("voice"), "content")?)?;
            if !text.is_empty() {
                parts.push(text);
            }
        }
        Some("mixed") => {
            for item in mixed_items(get("mixed"))? {
                if py::dict_get(item, "msgtype")?.and_then(Value::as_str) == Some("text") {
                    let content =
                        py::or_str_strip(py::or_dict_get(py::get(item, "text"), "content")?)?;
                    if !content.is_empty() {
                        parts.push(content);
                    }
                }
            }
        }
        _ => {}
    }
    let quote = py::or_dict(get("quote"))?;
    if parts.is_empty()
        && quote.and_then(|q| q.get("msgtype")).and_then(Value::as_str) == Some("text")
    {
        let text = py::or_str_strip(py::or_dict_get(
            quote.and_then(|q| q.get("text")),
            "content",
        )?)?;
        if !text.is_empty() {
            parts.push(text);
        }
    }
    let text = py::strip(&parts.join("\n")).to_owned();
    Ok((!text.is_empty()).then_some(text))
}

fn mixed_items(mixed: Option<&Value>) -> Result<Vec<&Value>, String> {
    let items = py::or_dict_get(mixed, "msg_item")?;
    Ok(match items.filter(|v| py::truthy(v)) {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(Value::Object(_) | Value::String(_)) => {
            return Err("'str' object has no attribute 'get'".to_owned());
        }
        Some(other) => {
            return Err(format!("'{}' object is not iterable", py::type_name(other)));
        }
        None => Vec::new(),
    })
}

/// `WeChatBot._build_image_ref`：把下载地址、密钥与类型编码进 `wxbot://image/` 引用。
#[must_use]
pub fn build_bot_image_ref(payload: Option<&Value>) -> Option<String> {
    let map = payload.filter(|v| py::truthy(v))?.as_object()?;
    let url = py::or_chain(&[map.get("download_url"), map.get("url"), map.get("cdnurl")]);
    if !py::truthy(&url) {
        return None;
    }
    let ref_payload = json!({
        "url": url,
        "aeskey": py::or_chain(&[map.get("aeskey"), map.get("encoding_aes_key"), map.get("encrypt_key")]),
        "mime_type": py::or_chain(&[map.get("mime_type"), map.get("content_type")]),
    });
    let encoded = py::urlsafe_b64encode_nopad(py::dumps(&ref_payload, false).as_bytes());
    Some(format!("wxbot://image/{encoded}"))
}

fn bot_image(payload: Option<&Value>) -> Option<Attachment> {
    let reference = build_bot_image_ref(payload)?;
    let map = payload.and_then(Value::as_object);
    let mime = py::or_chain(&[
        map.and_then(|m| m.get("mime_type")),
        map.and_then(|m| m.get("content_type")),
    ]);
    Some(Attachment {
        reference,
        name: None,
        mime_type: py::as_opt_string(&mime),
        size: None,
    })
}

/// `WeChatBot._extract_images_from_body`。
pub fn extract_bot_images(body: Option<&JsonMap>) -> Result<Option<Vec<Attachment>>, String> {
    let get = |key: &str| body.and_then(|b| b.get(key));
    let mut images = Vec::new();
    match get("msgtype").and_then(Value::as_str) {
        Some("image") => {
            images.extend(bot_image(get("image")));
        }
        Some("mixed") => {
            for item in mixed_items(get("mixed"))? {
                if py::dict_get(item, "msgtype")?.and_then(Value::as_str) != Some("image") {
                    continue;
                }
                images.extend(bot_image(py::get(item, "image")));
            }
        }
        _ => {}
    }
    let quote = py::or_dict(get("quote"))?;
    if images.is_empty()
        && quote.and_then(|q| q.get("msgtype")).and_then(Value::as_str) == Some("image")
    {
        images.extend(bot_image(quote.and_then(|q| q.get("image"))));
    }
    Ok((!images.is_empty()).then_some(images))
}

async fn parse_bot(
    source: &str,
    config: &JsonMap,
    body: &str,
    replier: Option<&dyn WechatReplier>,
) -> Result<Option<IncomingMessage>, String> {
    let Some(value) = load_json_repeatedly(body) else {
        tracing::debug!(target: "mp_notify", "解析企业微信智能机器人消息失败");
        return Ok(None);
    };
    let Value::Object(envelope) = &value else {
        return Ok(None);
    };
    let payload = py::or_dict(envelope.get("body"))?;
    let get = |key: &str| payload.and_then(|b| b.get(key));
    let sender = py::or_str_strip(py::or_dict_get(get("from"), "userid")?)?;
    if sender.is_empty() {
        return Ok(None);
    }
    if get("chattype").and_then(Value::as_str) == Some("group") {
        return Ok(None);
    }
    let text = extract_bot_text(payload)?;
    let images = extract_bot_images(payload)?;
    let msgtype = get("msgtype").and_then(Value::as_str);
    let audio_refs = (msgtype == Some("voice")).then(|| vec!["wxbot://voice".to_owned()]);
    let mut files = None;
    if msgtype == Some("file") {
        let file = py::or_dict(get("file"))?;
        let field = |key: &str| file.and_then(|f| f.get(key));
        if let Some(url) = field("download_url").filter(|v| py::truthy(v)) {
            let url = url
                .as_str()
                .ok_or_else(|| "quote_from_bytes() expected bytes".to_owned())?;
            files = Some(vec![Attachment {
                reference: format!("wxbot://file/{}", py::quote(url, "")),
                name: py::as_opt_string(&py::or_chain(&[field("name"), field("filename")])),
                mime_type: py::as_opt_string(&py::or_chain(&[
                    field("content_type"),
                    field("mime_type"),
                ])),
                size: field("size").and_then(py_int_value),
            }]);
        }
    }
    let text = text.map(|t| py::strip(&strip_mentions(&t)).to_owned());
    if let Some(t) = &text
        && t.starts_with('/')
        && reject(config, &sender)
    {
        if let Some(replier) = replier {
            replier.reply(ADMIN_ONLY_REPLY, &sender).await;
        }
        return Ok(None);
    }
    let text = text.unwrap_or_default();
    if text.is_empty() && images.is_none() && audio_refs.is_none() && files.is_none() {
        return Ok(None);
    }
    let mut msg = message(source, config, &sender, text);
    msg.images = images;
    msg.audio_refs = audio_refs;
    msg.files = files;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_are_removed() {
        assert_eq!(strip_mentions("@bot /help @x"), " /help ");
        assert_eq!(strip_mentions("a@ b"), "a@ b");
    }
}
