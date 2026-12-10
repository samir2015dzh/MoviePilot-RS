//! 微信 `ClawBot` 入站解析（Python `WechatClawBotModule.message_parser`）。
//!
//! 入站报文来自本渠道轮询转交（`to_message_payload`）；解析时按 `source:message_id`
//! 去重（7 天、最多 8192 条），命令（含 `CALLBACK:/...`）在配置了管理员时只允许管理员执行。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

use serde_json::Value;

use crate::admin;
use crate::clawbot::bot::WechatClawBot;
use crate::incoming::{Attachment, Channel, IncomingMessage, py_int_value};
use crate::py::{self, JsonMap};
use crate::runtime::{BoxFuture, Hooks};

/// 非管理员执行命令时的提示。
pub const ADMIN_ONLY_REPLY: &str = "只有管理员才有权限执行此命令";
/// 去重有效期（秒）。
pub const DEDUP_TTL_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
/// 去重容量。
pub const DEDUP_MAX_SIZE: usize = 8192;

/// 解析时回复提示的能力。
pub trait ClawBotReplier: Send + Sync {
    /// `client.send_msg(title=..., userid=...)`。
    fn send_msg<'a>(&'a self, title: &'a str, userid: &'a str) -> BoxFuture<'a, ()>;
}

impl ClawBotReplier for WechatClawBot {
    fn send_msg<'a>(&'a self, title: &'a str, userid: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            WechatClawBot::send_msg(self, Some(title), None, None, Some(userid), None, false).await;
        })
    }
}

/// 入站消息去重表（Python `TTLCache(maxsize=8192, ttl=7 天)`）。
#[derive(Debug, Default)]
pub struct MessageDedup {
    inner: Mutex<(HashMap<String, f64>, VecDeque<String>)>,
}

impl MessageDedup {
    /// `_is_duplicate_message`：命中返回 `true`，否则记录并返回 `false`。
    pub fn check_and_insert(&self, hooks: &dyn Hooks, source: &str, message_id: &Value) -> bool {
        if py::is_none_or_empty(Some(message_id)) {
            return false;
        }
        let key = format!("{source}:{}", py::py_str(message_id));
        let now = hooks.now();
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (map, order) = &mut *guard;
        if map.get(&key).is_some_and(|expires| *expires > now) {
            return true;
        }
        if map.len() >= DEDUP_MAX_SIZE {
            map.retain(|_, expires| *expires > now);
            order.retain(|k| map.contains_key(k));
            while map.len() >= DEDUP_MAX_SIZE {
                let Some(oldest) = order.pop_front() else {
                    break;
                };
                map.remove(&oldest);
            }
        }
        if map.insert(key.clone(), now + DEDUP_TTL_SECONDS).is_none() {
            order.push_back(key);
        }
        false
    }
}

/// `_normalize_audio_refs`：单值视为列表，`str(item).strip()` 非空者保留。
#[must_use]
pub fn normalize_audio_refs(value: Option<&Value>) -> Option<Vec<String>> {
    let value = value.filter(|v| py::truthy(v))?;
    let items = match value {
        Value::Array(items) => items.clone(),
        other => vec![other.clone()],
    };
    let refs: Vec<String> = items
        .iter()
        .map(|item| py::strip(&py::py_str(item)).to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    (!refs.is_empty()).then_some(refs)
}

/// `_normalize_files`：字典项取 `ref/url/file_url`、`name/filename`、`mime_type/content_type` 与整数 `size`。
#[must_use]
pub fn normalize_files(value: Option<&Value>) -> Option<Vec<Attachment>> {
    let value = value.filter(|v| py::truthy(v))?;
    let items = match value {
        Value::Array(items) => items.clone(),
        other => vec![other.clone()],
    };
    let files: Vec<Attachment> = items
        .iter()
        .filter(|item| item.is_object())
        .filter_map(|item| {
            let reference = py::or_chain(&[item.get("ref"), item.get("url"), item.get("file_url")]);
            let reference = reference.as_str().filter(|r| !r.is_empty())?.to_owned();
            let text = |a: &str, b: &str| {
                py::or_chain(&[item.get(a), item.get(b)])
                    .as_str()
                    .map(str::to_owned)
            };
            Some(Attachment {
                reference,
                name: text("name", "filename"),
                mime_type: text("mime_type", "content_type"),
                size: item
                    .get("size")
                    .filter(|v| !v.is_null())
                    .and_then(py_int_value),
            })
        })
        .collect();
    (!files.is_empty()).then_some(files)
}

/// `message_parser`。
pub async fn parse_message(
    source: &str,
    config: &JsonMap,
    body: &str,
    dedup: &MessageDedup,
    hooks: &dyn Hooks,
    replier: Option<&dyn ClawBotReplier>,
) -> Result<Option<IncomingMessage>, String> {
    let Some(Value::Object(message)) = crate::wechat::parse::load_json_repeatedly(body) else {
        return Ok(None);
    };
    if message.is_empty() {
        return Ok(None);
    }
    let channel = py::or_str_strip(message.get("__channel__"))?.to_lowercase();
    if !channel.is_empty() && channel != "wechatclawbot" {
        return Ok(None);
    }
    let user_id = message
        .get("userid")
        .filter(|v| py::truthy(v))
        .map_or_else(String::new, py::py_str);
    let user_id = py::strip(&user_id).to_owned();
    if user_id.is_empty() {
        return Ok(None);
    }
    let message_id = message.get("message_id").cloned().unwrap_or(Value::Null);
    let text = message
        .get("text")
        .filter(|v| py::truthy(v))
        .map_or_else(String::new, py::py_str);
    let text = py::strip(&text).to_owned();
    let username = message
        .get("username")
        .filter(|v| py::truthy(v))
        .map_or_else(|| user_id.clone(), py::py_str);
    let username = Some(py::strip(&username).to_owned())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| user_id.clone());
    let images = Attachment::normalize_list(message.get("images"));
    let audio_refs = normalize_audio_refs(message.get("audio_refs"));
    let files = normalize_files(message.get("files"));
    if text.is_empty() && images.is_none() && audio_refs.is_none() && files.is_none() {
        return Ok(None);
    }
    if dedup.check_and_insert(hooks, source, &message_id) {
        return Ok(None);
    }
    let admins_raw = config
        .get("WECHATCLAWBOT_ADMINS")
        .filter(|v| py::truthy(v))
        .map_or_else(String::new, py::py_str);
    let has_admins = admins_raw.split(',').any(|a| !py::strip(a).is_empty());
    let callback_data = text.strip_prefix("CALLBACK:").map_or("", py::strip);
    let is_admin_command = text.starts_with('/') || callback_data.starts_with('/');
    let user_value = Value::String(user_id.clone());
    let is_channel_admin = admin::matches(&admin::clawbot_admins(config), &[Some(&user_value)]);
    if is_admin_command && has_admins && !is_channel_admin {
        if let Some(replier) = replier {
            replier.send_msg(ADMIN_ONLY_REPLY, &user_id).await;
        }
        return Ok(None);
    }
    let mut out = IncomingMessage::new(Channel::WechatClawBot, source);
    out.userid = Some(user_value);
    out.username = Some(Value::String(username));
    out.is_channel_admin = Some(is_channel_admin);
    out.text = Some(text);
    out.message_id = Some(message_id).filter(|v| !v.is_null());
    out.chat_id = message
        .get("chat_id")
        .filter(|v| py::truthy(v))
        .map(py::py_str)
        .filter(|c| !c.is_empty());
    out.images = images;
    out.audio_refs = audio_refs;
    out.files = files;
    Ok(Some(out))
}
