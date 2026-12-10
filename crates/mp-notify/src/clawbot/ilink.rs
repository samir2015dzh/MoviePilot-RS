//! iLink 机器人协议客户端（Python `wechatclawbot.py` 的 `ILinkClient` 与 `ILinkIncomingMessage`）。
//!
//! 与 Python 一致：请求失败不抛异常（`RequestUtils` 返回 `None`），发送接口依次尝试
//! “用户候选 × 地址候选 × 报文候选”，任一成功即返回；媒体先经 `getuploadurl` 申请上传参数，
//! 再用随机 AES-128-ECB 密钥加密上传到 CDN。

use std::time::Duration;

use aes::Aes128;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use md5::{Digest, Md5};
use mp_http::{Method, Response, Verify};
use serde_json::{Value, json};

use crate::http::{self, Payload, Transport};
use crate::py::{self, JsonMap};
use crate::runtime::NotifyEnv;

/// 默认 iLink 地址。
pub const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
/// 默认 CDN 地址。
pub const DEFAULT_CDN_BASE_URL: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
/// 协议版本（`base_info.channel_version`）。
pub const CHANNEL_VERSION: &str = "1.0.2";
/// 固定 User-Agent。
pub const USER_AGENT: &str = "MoviePilot-WechatClawBot/1.0";

const SUCCESS_WORDS: [&str; 4] = ["0", "ok", "success", "succeed"];

/// 轮询解析出的入站消息（`ILinkIncomingMessage`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IncomingItem {
    /// 发送者
    pub user_id: String,
    /// 文本
    pub text: Option<String>,
    /// 昵称
    pub username: Option<String>,
    /// 消息 ID
    pub message_id: Option<String>,
    /// 会话 ID
    pub chat_id: Option<String>,
    /// 回复上下文令牌
    pub context_token: Option<String>,
    /// 图片（`{ref, name, mime_type, size}`）
    pub images: Vec<Value>,
    /// 语音引用
    pub audio_refs: Vec<String>,
    /// 文件（`{ref, name, mime_type, size}`）
    pub files: Vec<Value>,
    /// 原始条目
    pub raw: Value,
}

impl IncomingItem {
    /// `to_message_payload`：转交消息链的报文（去掉值为 `None` 的键）。
    #[must_use]
    pub fn to_message_payload(&self) -> Value {
        let mut out = JsonMap::new();
        out.insert("__channel__".to_owned(), json!("wechatclawbot"));
        out.insert("userid".to_owned(), json!(self.user_id));
        let username = self
            .username
            .clone()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.user_id.clone());
        out.insert("username".to_owned(), json!(username));
        out.insert(
            "text".to_owned(),
            json!(self.text.clone().unwrap_or_default()),
        );
        for (key, value) in [
            ("message_id", &self.message_id),
            ("chat_id", &self.chat_id),
            ("context_token", &self.context_token),
        ] {
            if let Some(v) = value {
                out.insert(key.to_owned(), json!(v));
            }
        }
        if !self.images.is_empty() {
            out.insert("images".to_owned(), Value::Array(self.images.clone()));
        }
        if !self.audio_refs.is_empty() {
            out.insert("audio_refs".to_owned(), json!(self.audio_refs));
        }
        if !self.files.is_empty() {
            out.insert("files".to_owned(), Value::Array(self.files.clone()));
        }
        Value::Object(out)
    }
}

/// 轮询结果：消息、同步游标与结果摘要。
pub type PollOutcome = (Vec<IncomingItem>, Option<String>, Value);

// ------------------------------------------------------------------ 字典取值

/// `_pick_value`：第一个存在且不为 `None`/`""` 的键值。
#[must_use]
pub fn pick_value<'a>(obj: &'a JsonMap, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|k| obj.get(*k))
        .find(|v| !py::is_none_or_empty(Some(v)))
}

/// `_pick_present_value`：第一个存在且不为 `None` 的键值。
#[must_use]
pub fn pick_present_value<'a>(obj: &'a JsonMap, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|k| obj.get(*k))
        .find(|v| !v.is_null())
}

/// `_find_first_value`：深度优先（最多 5 层）查找第一个非空键值。
#[must_use]
pub fn find_first_value<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    find_first_value_depth(data, keys, 5)
}

fn find_first_value_depth<'a>(data: &'a Value, keys: &[&str], depth: i32) -> Option<&'a Value> {
    if depth < 0 {
        return None;
    }
    match data {
        Value::Object(map) => pick_value(map, keys).or_else(|| {
            map.values()
                .find_map(|v| find_first_value_depth(v, keys, depth - 1))
        }),
        Value::Array(items) => items
            .iter()
            .find_map(|v| find_first_value_depth(v, keys, depth - 1)),
        _ => None,
    }
}

fn find_in(payload: &JsonMap, keys: &[&str]) -> Option<Value> {
    if payload.is_empty() {
        return None;
    }
    find_first_value(&Value::Object(payload.clone()), keys).cloned()
}

/// Python `a or b`：`a` 为真取 `a`，否则取 `b`（可能为 `None`）。
fn py_or(a: Option<&Value>, b: Option<&Value>) -> Value {
    match a {
        Some(v) if py::truthy(v) => v.clone(),
        _ => b.cloned().unwrap_or(Value::Null),
    }
}

fn lower_strip(value: &Value) -> String {
    py::strip(&py::py_str(value)).to_lowercase()
}

/// `_short_text`：字典/列表转 JSON，换行替换为空格，超过 `max_len` 字符截断加 `...`。
#[must_use]
pub fn short_text(value: &Value, max_len: usize) -> String {
    let text = match value {
        Value::Null => return String::new(),
        Value::Object(_) | Value::Array(_) => py::dumps(value, false),
        other => py::py_str(other),
    };
    let text = text.replace(['\n', '\r'], " ");
    let text = py::strip(&text);
    if py::char_len(text) > max_len {
        return format!("{}...", py::char_prefix(text, max_len));
    }
    text.to_owned()
}

fn short(value: &Value) -> String {
    short_text(value, 240)
}

/// `_normalize_qrcode_url`：补全协议相对地址，长 Base64 视为 PNG 数据地址。
#[must_use]
pub fn normalize_qrcode_url(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let raw = py::strip(&py::py_str(value)).to_owned();
    if raw.is_empty() {
        return None;
    }
    let lowered = raw.to_lowercase();
    if lowered.starts_with("data:image/") {
        return Some(raw);
    }
    if lowered.starts_with("//") {
        return Some(format!("https:{raw}"));
    }
    if raw.chars().count() >= 128
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))
    {
        return Some(format!("data:image/png;base64,{raw}"));
    }
    Some(raw)
}

/// `_ok`：`errcode`/`code`/`ret` 为 0，或没有状态码时无错误信息且状态不是失败。
#[must_use]
pub fn ok(payload: &JsonMap) -> bool {
    if payload.is_empty() {
        return false;
    }
    let code = ["errcode", "code", "ret"]
        .iter()
        .find_map(|k| payload.get(*k).filter(|v| !v.is_null()));
    let Some(code) = code else {
        let err = py::or_chain(&[
            payload.get("errmsg"),
            payload.get("error"),
            payload.get("error_msg"),
        ]);
        if py::truthy(&err) && !["ok", "success", "succeed"].contains(&lower_strip(&err).as_str()) {
            return false;
        }
        let state = py::or_chain(&[payload.get("status"), payload.get("state")]);
        if let Value::String(s) = &state
            && ["error", "failed", "fail"].contains(&py::strip(s).to_lowercase().as_str())
        {
            return false;
        }
        return true;
    };
    py::code_is_zero(code)
}

const CODE_KEYS: [&str; 5] = ["errcode", "code", "ret", "result_code", "status_code"];
const ERROR_KEYS: [&str; 4] = ["errmsg", "error", "error_msg", "detail"];

/// `_is_send_success`。
#[must_use]
pub fn is_send_success(payload: &JsonMap) -> bool {
    if payload.is_empty() {
        return false;
    }
    if let Some(code) = find_in(payload, &CODE_KEYS) {
        return py::code_is_zero(&code);
    }
    if let Some(flag) = find_in(payload, &["success", "ok", "is_success", "sent"]) {
        if let Value::Bool(b) = flag {
            return b;
        }
        if ["1", "true", "ok", "success", "succeed", "sent"].contains(&lower_strip(&flag).as_str())
        {
            return true;
        }
    }
    if let Some(state) = find_in(payload, &["status", "state", "send_status"]) {
        let state = lower_strip(&state);
        if ["ok", "success", "succeed", "sent", "done"].contains(&state.as_str()) {
            return true;
        }
    }
    false
}

/// `_is_send_explicit_failure`。
#[must_use]
pub fn is_send_explicit_failure(payload: &JsonMap) -> bool {
    if payload.is_empty() {
        return false;
    }
    if let Some(code) = find_in(payload, &CODE_KEYS) {
        return match py::py_int(&py::py_str(&code)) {
            Some(n) => n != 0,
            None => !SUCCESS_WORDS.contains(&lower_strip(&code).as_str()),
        };
    }
    if let Some(flag) = find_in(payload, &["success", "ok", "is_success", "sent"]) {
        if let Value::Bool(b) = flag {
            return !b;
        }
        if ["0", "false", "fail", "failed", "error", "denied"]
            .contains(&lower_strip(&flag).as_str())
        {
            return true;
        }
    }
    if let Some(state) = find_in(payload, &["status", "state", "send_status"])
        && ["failed", "error", "denied", "forbidden", "blocked"]
            .contains(&lower_strip(&state).as_str())
    {
        return true;
    }
    if let Some(err) = find_in(payload, &ERROR_KEYS) {
        let err = lower_strip(&err);
        if !err.is_empty() && !["ok", "success", "succeed", "sent"].contains(&err.as_str()) {
            return true;
        }
    }
    false
}

/// `_resolve_poll_success`：`None` 表示响应未声明成败。
#[must_use]
pub fn resolve_poll_success(payload: &JsonMap) -> Option<bool> {
    if payload.is_empty() {
        return Some(false);
    }
    if let Some(code) = find_in(payload, &CODE_KEYS) {
        return Some(py::code_is_zero(&code));
    }
    if let Some(flag) = find_in(payload, &["success", "ok", "is_success"]) {
        if let Value::Bool(b) = flag {
            return Some(b);
        }
        return Some(
            ["1", "true", "ok", "success", "succeed"].contains(&lower_strip(&flag).as_str()),
        );
    }
    if let Some(state) = find_in(payload, &["status", "state"]) {
        let state = lower_strip(&state);
        if ["ok", "success", "succeed", "done"].contains(&state.as_str()) {
            return Some(true);
        }
        if ["failed", "fail", "error", "denied", "blocked"].contains(&state.as_str()) {
            return Some(false);
        }
    }
    None
}

/// `_build_user_candidates`：原值、`@` 前缀、补/去 `@im.wechat` 后缀（去重保序）。
#[must_use]
pub fn build_user_candidates(to_user: &str) -> Vec<String> {
    let raw = py::strip(to_user);
    if raw.is_empty() {
        return Vec::new();
    }
    let mut candidates = vec![raw.to_owned()];
    if let Some((head, _)) = raw.split_once('@') {
        candidates.push(head.to_owned());
    }
    match raw.strip_suffix("@im.wechat") {
        Some(stripped) => candidates.push(stripped.to_owned()),
        None => candidates.push(format!("{raw}@im.wechat")),
    }
    let mut unique: Vec<String> = Vec::new();
    for item in candidates {
        let value = py::strip(&item).to_owned();
        if !value.is_empty() && !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

/// `_build_text_payloads`：兼容的简单文本报文候选。
#[must_use]
pub fn build_text_payloads(user_id: &str, text: &str) -> Vec<Value> {
    vec![
        json!({"to_user": user_id, "msg_type": "text", "text": {"content": text}}),
        json!({"to_user": user_id, "msg_type": "text", "text": text}),
        json!({"touser": user_id, "msgtype": "text", "text": {"content": text}}),
        json!({"touser": user_id, "msgtype": "text", "text": text}),
        json!({"to": user_id, "type": "text", "content": text}),
        json!({"to_user_id": user_id, "msg_type": "text", "content": text}),
    ]
}

/// `_aes_ecb_padded_size`。
#[must_use]
pub fn aes_ecb_padded_size(size: usize) -> usize {
    (size + 1).div_ceil(16) * 16
}

/// `_encrypt_aes_ecb`：AES-128-ECB + PKCS#7。
#[must_use]
pub fn encrypt_aes_ecb(plaintext: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let cipher = Aes128::new(&(*key).into());
    let pad = 16 - plaintext.len() % 16;
    let mut data = plaintext.to_vec();
    data.extend(std::iter::repeat_n(u8::try_from(pad).unwrap_or(16), pad));
    for chunk in data.chunks_exact_mut(16) {
        let mut block = aes::Block::default();
        block.copy_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }
    data
}

/// AES-128-ECB 解密（不去填充）；长度不是 16 的倍数时返回 `None`。
#[must_use]
pub fn decrypt_aes_ecb(ciphertext: &[u8], key: &[u8; 16]) -> Option<Vec<u8>> {
    if !ciphertext.len().is_multiple_of(16) {
        return None;
    }
    let cipher = Aes128::new(&(*key).into());
    let mut data = ciphertext.to_vec();
    for chunk in data.chunks_exact_mut(16) {
        let mut block = aes::Block::default();
        block.copy_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }
    Some(data)
}

fn hex(bytes: &[u8]) -> String {
    crate::py::hex_lower(bytes)
}

/// `_encode_media_aes_key`：十六进制密钥再做 Base64。
#[must_use]
pub fn encode_media_aes_key(key: &[u8]) -> String {
    py::b64encode(hex(key).as_bytes())
}

/// `_encode_ref_payload`：`wxclaw://{kind}/{urlsafe_b64(json)}`（去掉 `=`）。
#[must_use]
pub fn encode_ref_payload(kind: &str, payload: &Value) -> String {
    let encoded = py::urlsafe_b64encode_nopad(py::dumps(payload, false).as_bytes());
    format!("wxclaw://{kind}/{encoded}")
}

/// `_build_attachment_ref`：从附件字典（或其 `media`）提取下载地址与密钥，编码成引用。
#[must_use]
pub fn build_attachment_ref(
    kind: &str,
    attachment: &Value,
    default_name: Option<&str>,
) -> Option<(String, JsonMap)> {
    let attachment = attachment.as_object()?;
    let empty = JsonMap::new();
    let media = attachment
        .get("media")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let both = |keys: &[&str]| py_or(pick_value(attachment, keys), pick_value(media, keys));
    let url = both(&[
        "full_url",
        "download_url",
        "url",
        "cdnurl",
        "cdn_url",
        "file_url",
    ]);
    if !py::truthy(&url) {
        return None;
    }
    let name = match pick_value(attachment, &["name", "filename", "file_name"]) {
        Some(v) if py::truthy(v) => v.clone(),
        _ => default_name.map_or(Value::Null, |n| json!(n)),
    };
    let mut payload = JsonMap::new();
    payload.insert("url".to_owned(), url);
    payload.insert(
        "aeskey".to_owned(),
        both(&["aeskey", "aes_key", "encoding_aes_key", "encrypt_key"]),
    );
    payload.insert("encrypt_type".to_owned(), both(&["encrypt_type"]));
    payload.insert("mime_type".to_owned(), both(&["mime_type", "content_type"]));
    payload.insert("name".to_owned(), name);
    payload.insert("size".to_owned(), both(&["size", "file_size"]));
    let reference = encode_ref_payload(kind, &Value::Object(payload.clone()));
    Some((reference, payload))
}

fn attachment_entry(reference: &str, payload: &JsonMap) -> Value {
    let get = |k: &str| payload.get(k).cloned().unwrap_or(Value::Null);
    json!({"ref": reference, "name": get("name"), "mime_type": get("mime_type"), "size": get("size")})
}

/// `_as_scalar`：空值与容器视为无。
fn as_scalar(value: Value) -> Option<Value> {
    if py::is_none_or_empty(Some(&value)) || value.is_object() || value.is_array() {
        return None;
    }
    Some(value)
}

#[derive(Default)]
struct Collected {
    text_parts: Vec<String>,
    images: Vec<Value>,
    audio_refs: Vec<String>,
    files: Vec<Value>,
}

impl Collected {
    fn append_text(&mut self, value: Option<&Value>) {
        let Some(mut value) = value.filter(|v| !py::is_none_or_empty(Some(v))) else {
            return;
        };
        if let Value::Object(map) = value {
            match pick_value(map, &["content", "text", "value", "message"]) {
                Some(v) => value = v,
                None => return,
            }
        }
        let text = py::strip(&py::py_str(value)).to_owned();
        if !text.is_empty() && !self.text_parts.contains(&text) {
            self.text_parts.push(text);
        }
    }

    fn push_ref(&mut self, kind: &str, data: &Value, default_name: Option<&str>) {
        if let Some((reference, payload)) = build_attachment_ref(kind, data, default_name) {
            match kind {
                "voice" => self.audio_refs.push(reference),
                "image" => self.images.push(attachment_entry(&reference, &payload)),
                _ => self.files.push(attachment_entry(&reference, &payload)),
            }
        }
    }

    /// `_append_item_list_entry`。
    fn append_item(&mut self, one: &JsonMap) {
        let candidates = [
            ("text_item", "text", None),
            ("image_item", "image", None),
            ("voice_item", "voice", Some("voice.amr")),
            ("file_item", "file", None),
            ("video_item", "file", Some("video.mp4")),
        ];
        for (key, kind, default_name) in candidates {
            let Some(child) = one.get(key).filter(|c| c.is_object()) else {
                continue;
            };
            if kind == "text" {
                self.append_text(child.get("text"));
                return;
            }
            if kind == "voice" {
                self.append_text(child.get("content"));
            }
            self.push_ref(kind, child, default_name);
            return;
        }
    }
}

fn or_empty(value: Option<&Value>) -> Value {
    value
        .filter(|v| py::truthy(v))
        .cloned()
        .unwrap_or_else(|| json!({}))
}

const USER_KEYS: [&str; 9] = [
    "from_user",
    "from_user_id",
    "user_id",
    "uid",
    "wxid",
    "from_uid",
    "fromUser",
    "fromUserId",
    "openid",
];

/// `_parse_incoming`：兼容多种报文外壳与消息类型，提取发送者、文本和附件。
#[must_use]
#[allow(clippy::too_many_lines)] // 按 Python 的字段探测顺序逐段展开，拆分反而难以对照
pub fn parse_incoming(item: &Value) -> Option<IncomingItem> {
    let item_map = item.as_object()?;
    let message = ["message", "msg", "event", "payload", "data", "body"]
        .iter()
        .find_map(|k| item_map.get(*k).and_then(Value::as_object))
        .unwrap_or(item_map);
    let empty = JsonMap::new();
    let sender = ["from", "sender", "user", "from_user"]
        .iter()
        .find_map(|k| message.get(*k).and_then(Value::as_object))
        .unwrap_or(&empty);
    let message_value = Value::Object(message.clone());
    let deep_user = find_first_value(
        &message_value,
        &[
            "from_user",
            "from_user_id",
            "user_id",
            "sender_id",
            "uid",
            "wxid",
            "from_uid",
            "fromUserId",
            "openid",
        ],
    );
    let user_id = py::or_chain(&[
        pick_value(sender, &["user_id", "id", "wxid", "uid"]),
        pick_value(message, &USER_KEYS),
        pick_value(item_map, &USER_KEYS),
        deep_user,
    ]);
    let user_id = as_scalar(user_id).filter(py::truthy)?;
    let user_text = py::py_str(&user_id);
    let username = py::or_chain(&[
        pick_value(sender, &["name", "nickname", "username", "remark"]),
        pick_value(
            message,
            &[
                "username",
                "nickname",
                "from_name",
                "fromNick",
                "sender_name",
            ],
        ),
    ]);
    let username = if py::truthy(&username) {
        py::py_str(&username)
    } else {
        user_text.clone()
    };
    let both =
        |keys: &[&str]| py::or_chain(&[pick_value(message, keys), pick_value(item_map, keys)]);
    let message_id = both(&[
        "message_id",
        "msg_id",
        "id",
        "client_msg_id",
        "msgId",
        "seq",
    ]);
    let chat_id = both(&[
        "chat_id",
        "conversation_id",
        "room_id",
        "chatId",
        "conversationId",
        "roomId",
    ]);
    let context_token = both(&["context_token", "contextToken"]);

    let mut c = Collected::default();
    let msgtype = py::or_chain(&[
        message.get("msgtype"),
        message.get("msg_type"),
        message.get("type"),
    ]);
    let msgtype = if py::truthy(&msgtype) {
        py::py_str(&msgtype).to_lowercase()
    } else {
        String::new()
    };
    match msgtype.as_str() {
        "text" => {
            let content = message
                .get("text")
                .and_then(Value::as_object)
                .and_then(|t| t.get("content"));
            c.append_text(content);
            c.append_text(message.get("content"));
        }
        "image" => c.push_ref("image", &or_empty(message.get("image")), None),
        "file" => c.push_ref("file", &or_empty(message.get("file")), None),
        "voice" => {
            let voice = or_empty(message.get("voice"));
            c.append_text(voice.get("content"));
            c.push_ref("voice", &voice, Some("voice.amr"));
        }
        "mixed" => {
            let mixed = or_empty(message.get("mixed"));
            let items = mixed
                .get("msg_item")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for msg_item in items.iter().filter_map(Value::as_object) {
                let item_type = py::or_chain(&[msg_item.get("msgtype"), msg_item.get("type")]);
                let item_type = if py::truthy(&item_type) {
                    py::py_str(&item_type).to_lowercase()
                } else {
                    String::new()
                };
                match item_type.as_str() {
                    "text" => c.append_text(or_empty(msg_item.get("text")).get("content")),
                    "image" => c.push_ref("image", &or_empty(msg_item.get("image")), None),
                    "file" => c.push_ref("file", &or_empty(msg_item.get("file")), None),
                    "voice" => {
                        let voice = or_empty(msg_item.get("voice"));
                        let content = voice
                            .get("content")
                            .filter(|v| py::truthy(v))
                            .map_or_else(String::new, py::py_str);
                        c.append_text(Some(&json!(py::strip(&content))));
                        c.push_ref("voice", &voice, Some("voice.amr"));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if let Some(Value::Array(list)) = message.get("item_list") {
        for one in list.iter().filter_map(Value::as_object) {
            c.append_item(one);
        }
    }
    if c.text_parts.is_empty() {
        let keys = [
            "content",
            "message",
            "msg",
            "text",
            "body",
            "msg_content",
            "msgContent",
        ];
        c.append_text(pick_value(message, &keys));
        c.append_text(pick_value(item_map, &keys));
        c.append_text(find_first_value(
            &message_value,
            &["content", "text", "message", "msg", "body", "cmd"],
        ));
    }
    let text = py::strip(&c.text_parts.join("\n")).to_owned();
    let as_text = |v: &Value| py::truthy(v).then(|| py::py_str(v));
    Some(IncomingItem {
        user_id: user_text,
        text: (!text.is_empty()).then_some(text),
        username: Some(username).filter(|u| !u.is_empty()),
        message_id: as_text(&message_id),
        chat_id: as_text(&chat_id),
        context_token: as_text(&context_token),
        images: c.images,
        audio_refs: c.audio_refs,
        files: c.files,
        raw: item.clone(),
    })
}

/// `_build_poll_result`。
fn poll_result(
    success: bool,
    payload: &JsonMap,
    message: Option<Value>,
    item_count: usize,
    parsed_count: usize,
) -> Value {
    let resolved = match message {
        Some(m) if py::truthy(&m) => Some(m),
        _ => find_in(
            payload,
            &["errmsg", "message", "error", "error_msg", "detail"],
        ),
    };
    let message = resolved
        .filter(py::truthy)
        .map_or(Value::Null, |m| json!(short(&m)));
    json!({
        "success": success,
        "raw": payload,
        "message": message,
        "item_count": item_count,
        "parsed_count": parsed_count,
    })
}

// ------------------------------------------------------------------ 客户端

/// `ILinkClient`。
#[derive(Debug, Clone)]
pub struct ILinkClient {
    env: NotifyEnv,
    /// 接口地址（去掉末尾 `/`）
    pub base_url: String,
    /// CDN 地址
    pub cdn_base_url: String,
    /// 机器人令牌
    pub bot_token: Option<String>,
    /// 机器人账号
    pub account_id: Option<String>,
    /// 同步游标
    pub sync_buf: Option<String>,
    /// 请求超时（秒）
    pub timeout: u64,
}

/// 上传参数：`(upload_param, upload_full_url, aeskey, filesize, filekey)`。
type UploadParam = (Option<String>, Option<String>, [u8; 16], String);

impl ILinkClient {
    /// 创建客户端；`base_url` 为空时用默认地址。
    #[must_use]
    pub fn new(env: NotifyEnv, base_url: Option<&str>, timeout: u64) -> Self {
        let base = base_url
            .filter(|b| !b.is_empty())
            .unwrap_or(DEFAULT_BASE_URL);
        Self {
            env,
            base_url: base.trim_end_matches('/').to_owned(),
            cdn_base_url: DEFAULT_CDN_BASE_URL.to_owned(),
            bot_token: None,
            account_id: None,
            sync_buf: None,
            timeout,
        }
    }

    /// `set_credentials`。
    pub fn set_credentials(
        &mut self,
        bot_token: Option<String>,
        account_id: Option<String>,
        sync_buf: Option<String>,
    ) {
        self.bot_token = bot_token;
        self.account_id = account_id;
        if sync_buf.is_some() {
            self.sync_buf = sync_buf;
        }
    }

    fn token(&self) -> Option<&str> {
        self.bot_token.as_deref().filter(|t| !t.is_empty())
    }

    /// `_headers`：带令牌时附加 `AuthorizationType`、`Authorization` 与随机 `X-WECHAT-UIN`。
    fn headers(&self, auth_required: bool) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            (
                "Accept".to_owned(),
                "application/json, text/plain, */*".to_owned(),
            ),
            ("User-Agent".to_owned(), USER_AGENT.to_owned()),
        ];
        if auth_required && let Some(token) = self.token() {
            headers.push(("AuthorizationType".to_owned(), "ilink_bot_token".to_owned()));
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
            let uin = self.env.hooks.getrandbits32().to_string();
            headers.push(("X-WECHAT-UIN".to_owned(), py::b64encode(uin.as_bytes())));
        }
        headers
    }

    fn transport(&self) -> Transport {
        Transport {
            proxy: None,
            trust_env: self.env.trust_env,
            verify: Verify::Disabled,
        }
    }

    /// `RequestUtils(headers=..., timeout=...).post(url, json=body)`：异常时为 `None`。
    async fn post_json(&self, url: &str, body: &Value, timeout: u64) -> Option<Response> {
        let payload = Payload::Raw(py::dumps(body, true).into_bytes());
        http::send(
            &self.transport(),
            Method::POST,
            url,
            self.headers(true),
            payload,
            Duration::from_secs(timeout),
        )
        .await
        .ok()
    }

    async fn get(&self, url: &str) -> Option<Response> {
        http::send(
            &self.transport(),
            Method::GET,
            url,
            self.headers(false),
            Payload::None,
            Duration::from_secs(self.timeout),
        )
        .await
        .ok()
    }

    /// `_with_base_info`：补 `base_info.channel_version`。
    fn with_base_info(body: &Value) -> Value {
        let mut payload = body.as_object().cloned().unwrap_or_default();
        let mut base_info = payload
            .get("base_info")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        base_info
            .entry("channel_version")
            .or_insert_with(|| json!(CHANNEL_VERSION));
        payload.insert("base_info".to_owned(), Value::Object(base_info));
        Value::Object(payload)
    }

    /// `_json`：失败或非字典时为空字典。
    fn json_of(resp: Option<&Response>) -> JsonMap {
        let Some(resp) = resp.filter(|r| http::ok(r)) else {
            return JsonMap::new();
        };
        let value = http::response_json(resp).ok().or_else(|| {
            let text = http::response_text(resp);
            let text = py::strip(&text);
            if text.is_empty() {
                None
            } else {
                http::json_loads(text).ok()
            }
        });
        match value {
            Some(Value::Object(map)) => map,
            _ => JsonMap::new(),
        }
    }

    fn protocol_msg(&self, user_id: &str, context_token: Option<&str>, item: Value) -> Value {
        let mut msg = JsonMap::new();
        msg.insert(
            "from_user_id".to_owned(),
            json!(self.account_id.clone().unwrap_or_default()),
        );
        msg.insert("to_user_id".to_owned(), json!(user_id));
        msg.insert(
            "client_id".to_owned(),
            json!(format!("mp-{}", self.env.hooks.uuid4())),
        );
        msg.insert("message_type".to_owned(), json!(2));
        msg.insert("message_state".to_owned(), json!(2));
        msg.insert("item_list".to_owned(), Value::Array(vec![item]));
        if let Some(token) = context_token.filter(|t| !t.is_empty()) {
            msg.insert("context_token".to_owned(), json!(token));
        }
        json!({"msg": msg})
    }

    fn image_item(download_param: &str, aeskey_b64: &str, cipher_size: usize) -> Value {
        json!({"type": 2, "image_item": {
            "media": {"encrypt_query_param": download_param, "aes_key": aeskey_b64, "encrypt_type": 1},
            "mid_size": cipher_size,
        }})
    }

    /// `_build_protocol_file_payloads`：协议报文（条目类型 6、5、3）与三种简单报文。
    #[allow(clippy::too_many_arguments)]
    fn file_payloads(
        &self,
        user_id: &str,
        context_token: Option<&str>,
        download_param: &str,
        aeskey_b64: &str,
        cipher_size: usize,
        raw_size: usize,
        file_name: &str,
        mime_type: &str,
        md5: &str,
    ) -> Vec<Value> {
        let file_item = json!({
            "name": file_name, "file_name": file_name, "filename": file_name, "title": file_name,
            "size": raw_size, "file_size": raw_size, "raw_size": raw_size, "mid_size": cipher_size,
            "mime_type": mime_type, "content_type": mime_type, "md5": md5,
            "media": {"encrypt_query_param": download_param, "aes_key": aeskey_b64, "encrypt_type": 1},
        });
        let base = self.protocol_msg(user_id, context_token, Value::Null);
        let mut out = Vec::new();
        for item_type in [6, 5, 3] {
            let mut msg = base["msg"].as_object().cloned().unwrap_or_default();
            msg.shift_remove("item_list");
            if let Some(token) = msg.shift_remove("context_token") {
                msg.insert("context_token".to_owned(), token);
            }
            msg.insert(
                "item_list".to_owned(),
                json!([{"type": item_type, "file_item": file_item}]),
            );
            out.push(json!({"msg": msg}));
        }
        out.push(json!({"to_user": user_id, "msg_type": "file", "file": file_item}));
        out.push(json!({"touser": user_id, "msgtype": "file", "file": file_item}));
        out.push(json!({"to": user_id, "type": "file", "file": file_item}));
        out
    }

    /// `_request_upload_param`：按媒体类型候选申请上传参数。
    async fn request_upload_param(
        &self,
        to_user: &str,
        plaintext: &[u8],
        media_types: &[i64],
    ) -> Option<UploadParam> {
        let rawsize = plaintext.len();
        let rawfilemd5 = hex(&Md5::digest(plaintext));
        let filesize = aes_ecb_padded_size(rawsize);
        let filekey = hex(&self.env.hooks.urandom(16));
        let mut aeskey = [0u8; 16];
        let random = self.env.hooks.urandom(16);
        let n = random.len().min(16);
        aeskey[..n].copy_from_slice(&random[..n]);
        let mut last_payload = Value::Null;
        for media_type in media_types {
            let body = Self::with_base_info(&json!({
                "filekey": filekey, "media_type": media_type, "to_user_id": to_user, "rawsize": rawsize,
                "rawfilemd5": rawfilemd5, "filesize": filesize, "no_need_thumb": true, "aeskey": hex(&aeskey),
            }));
            let resp = self
                .post_json(
                    &format!("{}/ilink/bot/getuploadurl", self.base_url),
                    &body,
                    self.timeout,
                )
                .await;
            let payload = Self::json_of(resp.as_ref());
            last_payload = if payload.is_empty() {
                resp.as_ref()
                    .map_or(Value::Null, |r| json!(http::response_text(r)))
            } else {
                Value::Object(payload.clone())
            };
            let upload_param =
                find_in(&payload, &["upload_param", "uploadParam"]).filter(py::truthy);
            let full_url = find_in(&payload, &["upload_full_url", "uploadFullUrl", "full_url"])
                .filter(py::truthy);
            if upload_param.is_some() || full_url.is_some() {
                return Some((
                    upload_param.map(|v| py::py_str(&v)),
                    full_url.map(|v| py::py_str(&v)),
                    aeskey,
                    filekey,
                ));
            }
        }
        tracing::warn!(target: "mp_notify", "getuploadurl 失败: resp={}", short(&last_payload));
        None
    }

    /// `_upload_encrypted_to_cdn`：返回 `(下载参数, 密文长度)`。
    async fn upload_to_cdn(
        &self,
        param: &UploadParam,
        plaintext: &[u8],
    ) -> Option<(String, usize)> {
        let (upload_param, full_url, aeskey, filekey) = param;
        let ciphertext = encrypt_aes_ecb(plaintext, aeskey);
        let upload_url = if let Some(full) = full_url {
            py::strip(full).to_owned()
        } else if let Some(param) = upload_param {
            format!(
                "{}/upload?encrypted_query_param={}&filekey={}",
                self.cdn_base_url,
                py::quote(param, ""),
                py::quote(filekey, "")
            )
        } else {
            tracing::warn!(target: "mp_notify", "CDN 上传失败: 缺少 upload_url 参数");
            return None;
        };
        let headers = vec![
            (
                "Content-Type".to_owned(),
                "application/octet-stream".to_owned(),
            ),
            ("Accept".to_owned(), "*/*".to_owned()),
        ];
        let length = ciphertext.len();
        let resp = http::send(
            &self.transport(),
            Method::POST,
            &upload_url,
            headers,
            Payload::Raw(ciphertext),
            Duration::from_secs(self.timeout),
        )
        .await
        .ok();
        let status = resp.as_ref().map(|r| r.status().as_u16());
        if status != Some(200) {
            let http_code = status.map_or_else(|| "None".to_owned(), |s| s.to_string());
            let text = resp
                .as_ref()
                .map_or(Value::Null, |r| json!(http::response_text(r)));
            tracing::warn!(target: "mp_notify", "CDN 上传失败: http={http_code}, err={}", short(&text));
            return None;
        }
        let download = resp
            .as_ref()
            .and_then(|r| http::header(r, "x-encrypted-param"))
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let Some(download) = download else {
            tracing::warn!(target: "mp_notify", "CDN 上传成功但缺少 x-encrypted-param");
            return None;
        };
        Some((download, length))
    }

    /// `_send_payload_candidates`：用户候选 × 地址候选 × 报文候选依次尝试。
    async fn send_payload_candidates(&self, to_user: &str, candidates: &[Value]) -> bool {
        let urls = [
            format!("{}/ilink/bot/sendmessage", self.base_url),
            format!("{}/ilink/bot/sendmessage?bot_type=3", self.base_url),
        ];
        let mut last_error = String::new();
        for user_id in build_user_candidates(to_user) {
            for url in &urls {
                for (index, body) in candidates.iter().enumerate() {
                    let request_body = Self::with_base_info(body);
                    let resp = self.post_json(url, &request_body, self.timeout).await;
                    let payload = Self::json_of(resp.as_ref());
                    if is_send_success(&payload) || http_success(resp.as_ref(), &payload) {
                        tracing::info!(target: "mp_notify", "发送消息成功: to_user={user_id}, variant={}", index + 1);
                        return true;
                    }
                    let http_code = resp
                        .as_ref()
                        .map_or_else(|| "None".to_owned(), |r| r.status().as_u16().to_string());
                    let mut err_msg = find_in(&payload, &["errmsg", "message", "error", "detail"])
                        .unwrap_or(Value::Null);
                    if !py::truthy(&err_msg)
                        && let Some(r) = resp.as_ref()
                    {
                        err_msg = json!(short(&json!(http::response_text(r))));
                    }
                    last_error = format!("http={http_code}, err={}", short(&err_msg));
                    let req_text = short(&request_body);
                    let resp_text = short(&Value::Object(payload.clone()));
                    let variant = index + 1;
                    tracing::debug!(
                        target: "mp_notify",
                        "发送候选失败: to_user={user_id}, variant={variant}, {last_error}, req={req_text}, resp={resp_text}"
                    );
                }
            }
        }
        tracing::warn!(target: "mp_notify", "发送消息失败: to_user={to_user}, {last_error}");
        false
    }

    /// `get_qrcode`：获取登录二维码。
    pub async fn get_qrcode(&self) -> Value {
        let resp = self
            .get(&format!(
                "{}/ilink/bot/get_bot_qrcode?bot_type=3",
                self.base_url
            ))
            .await;
        let payload = Self::json_of(resp.as_ref());
        if payload.is_empty() {
            return json!({"success": false, "message": "获取二维码失败"});
        }
        let data = data_of(&payload);
        let qrcode = py::or_chain(&[
            data.get("qrcode"),
            data.get("qr_code"),
            data.get("qrcode_id"),
            data.get("ticket"),
        ]);
        let mut qrcode_url = normalize_qrcode_url(&qrcode_url_of(&data));
        if qrcode_url.is_none() && py::truthy(&qrcode) {
            qrcode_url = Some(format!(
                "https://liteapp.weixin.qq.com/q/7GiQu1?qrcode={}&bot_type=3",
                py::py_str(&qrcode)
            ));
        }
        let success = ok(&payload) && (py::truthy(&qrcode) || qrcode_url.is_some());
        json!({
            "success": success,
            "qrcode": qrcode,
            "qrcode_url": qrcode_url,
            "raw": payload,
            "message": py::or_chain(&[payload.get("errmsg"), payload.get("message")]),
        })
    }

    /// `get_qrcode_status`：查询扫码状态；拿到令牌时更新本客户端凭据。
    pub async fn get_qrcode_status(&mut self, qrcode: &str) -> Value {
        let url = format!("{}/ilink/bot/get_qrcode_status", self.base_url);
        let query = py::urlencode(&[("qrcode".to_owned(), qrcode.to_owned())]);
        let resp = self.get(&format!("{url}?{query}")).await;
        let mut payload = Self::json_of(resp.as_ref());
        if payload.is_empty() {
            let retry = self.get(&format!("{url}?qrcode={qrcode}")).await;
            payload = Self::json_of(retry.as_ref());
        }
        if payload.is_empty() {
            return json!({"success": false, "status": "waiting", "token": null, "account_id": null, "raw": {}, "message": "二维码状态接口返回空响应"});
        }
        let data = data_of(&payload);
        let data_value = Value::Object(data.clone());
        let token = py::or_chain(&[
            data.get("bot_token"),
            data.get("token"),
            data.get("access_token"),
            find_first_value(
                &data_value,
                &["bot_token", "access_token", "token", "jwt", "auth_token"],
            ),
        ]);
        let account_id = py::or_chain(&[
            data.get("account_id"),
            data.get("ilink_bot_id"),
            data.get("wxid"),
            data.get("uid"),
            data.get("user_id"),
            find_first_value(
                &data_value,
                &[
                    "account_id",
                    "ilink_bot_id",
                    "wxid",
                    "uid",
                    "user_id",
                    "from_user",
                    "from_uid",
                ],
            ),
        ]);
        let base_url = py::or_chain(&[
            data.get("baseurl"),
            data.get("base_url"),
            payload.get("baseurl"),
            payload.get("base_url"),
        ]);
        if py::truthy(&token) {
            self.bot_token = Some(py::py_str(&token));
        }
        if py::truthy(&account_id) {
            self.account_id = Some(py::py_str(&account_id));
        }
        let waiting = json!("waiting");
        let state = py::or_chain(&[
            data.get("status"),
            data.get("state"),
            payload.get("status"),
            payload.get("state"),
            find_first_value(&data_value, &["status", "state", "scan_status"]),
            Some(&waiting),
        ]);
        json!({
            "success": ok(&payload),
            "status": py::py_str(&state).to_lowercase(),
            "token": token,
            "account_id": account_id,
            "base_url": base_url,
            "qrcode_url": normalize_qrcode_url(&qrcode_url_of(&data)),
            "raw": payload,
            "message": py::or_chain(&[payload.get("errmsg"), payload.get("message")]),
        })
    }

    /// `send_text`：协议报文优先，再试简单报文。
    pub async fn send_text(&self, to_user: &str, text: &str, context_token: Option<&str>) -> bool {
        if self.token().is_none() {
            tracing::warn!(target: "mp_notify", "发送消息失败：bot token 未配置");
            return false;
        }
        if to_user.is_empty() || text.is_empty() {
            tracing::warn!(target: "mp_notify", "发送消息失败：to_user 或 text 为空");
            return false;
        }
        let mut candidates = vec![self.protocol_msg(
            to_user,
            context_token,
            json!({"type": 1, "text_item": {"text": text}}),
        )];
        candidates.extend(build_text_payloads(to_user, text));
        self.send_payload_candidates(to_user, &candidates).await
    }

    async fn upload_media(
        &self,
        user_id: &str,
        bytes: &[u8],
        media_types: &[i64],
    ) -> Option<(String, String, usize)> {
        let param = self
            .request_upload_param(user_id, bytes, media_types)
            .await?;
        let (download, cipher_size) = self.upload_to_cdn(&param, bytes).await?;
        if cipher_size == 0 {
            return None;
        }
        Some((download, encode_media_aes_key(&param.2), cipher_size))
    }

    /// `send_image_text_png`：先上传图片，再分别发送文本条目与图片条目。
    pub async fn send_image_text_png(
        &self,
        to_user: &str,
        image: &[u8],
        text: &str,
        context_token: Option<&str>,
    ) -> bool {
        if self.token().is_none() {
            tracing::warn!(target: "mp_notify", "发送图文失败：bot token 未配置");
            return false;
        }
        if to_user.is_empty() || image.is_empty() || text.is_empty() {
            tracing::warn!(target: "mp_notify", "发送图文失败：to_user 或 image_bytes 或 text 为空");
            return false;
        }
        for user_id in build_user_candidates(to_user) {
            let Some((download, aeskey_b64, cipher_size)) =
                self.upload_media(&user_id, image, &[1]).await
            else {
                continue;
            };
            let items = [
                json!({"type": 1, "text_item": {"text": text}}),
                Self::image_item(&download, &aeskey_b64, cipher_size),
            ];
            let mut sent_all = true;
            for item in items {
                let body = self.protocol_msg(&user_id, context_token, item);
                if !self.send_payload_candidates(&user_id, &[body]).await {
                    sent_all = false;
                    break;
                }
            }
            if sent_all {
                return true;
            }
        }
        false
    }

    /// `send_image_png`。
    pub async fn send_image_png(
        &self,
        to_user: &str,
        image: &[u8],
        context_token: Option<&str>,
    ) -> bool {
        if self.token().is_none() {
            tracing::warn!(target: "mp_notify", "发送图片失败：bot token 未配置");
            return false;
        }
        if to_user.is_empty() || image.is_empty() {
            tracing::warn!(target: "mp_notify", "发送图片失败：to_user 或 image_bytes 为空");
            return false;
        }
        for user_id in build_user_candidates(to_user) {
            let Some((download, aeskey_b64, cipher_size)) =
                self.upload_media(&user_id, image, &[1]).await
            else {
                continue;
            };
            let body = self.protocol_msg(
                &user_id,
                context_token,
                Self::image_item(&download, &aeskey_b64, cipher_size),
            );
            if self.send_payload_candidates(&user_id, &[body]).await {
                return true;
            }
        }
        false
    }

    /// `send_file_bytes`：媒体类型候选 2、6、1。
    pub async fn send_file_bytes(
        &self,
        to_user: &str,
        bytes: &[u8],
        file_name: &str,
        mime_type: &str,
        context_token: Option<&str>,
    ) -> bool {
        if self.token().is_none() {
            tracing::warn!(target: "mp_notify", "发送文件失败：bot token 未配置");
            return false;
        }
        if to_user.is_empty() || bytes.is_empty() {
            tracing::warn!(target: "mp_notify", "发送文件失败：to_user 或 file_bytes 为空");
            return false;
        }
        let file_name = if file_name.is_empty() {
            "attachment"
        } else {
            file_name
        };
        let mime_type = if mime_type.is_empty() {
            "application/octet-stream"
        } else {
            mime_type
        };
        let md5 = hex(&Md5::digest(bytes));
        for user_id in build_user_candidates(to_user) {
            let Some((download, aeskey_b64, cipher_size)) =
                self.upload_media(&user_id, bytes, &[2, 6, 1]).await
            else {
                continue;
            };
            let candidates = self.file_payloads(
                &user_id,
                context_token,
                &download,
                &aeskey_b64,
                cipher_size,
                bytes.len(),
                file_name,
                mime_type,
                &md5,
            );
            if self.send_payload_candidates(&user_id, &candidates).await {
                return true;
            }
        }
        false
    }

    /// `poll_updates`：长轮询一次；只接受顶层带 `msgs` 列表且明确（或未声明）成功的响应。
    pub async fn poll_updates(&mut self, timeout_seconds: u64) -> PollOutcome {
        if self.token().is_none() {
            return (
                Vec::new(),
                self.sync_buf.clone(),
                json!({"success": false, "message": "bot token 未配置"}),
            );
        }
        let url = format!("{}/ilink/bot/getupdates", self.base_url);
        let body = Self::with_base_info(
            &json!({"get_updates_buf": self.sync_buf.clone().unwrap_or_default()}),
        );
        let resp = self.post_json(&url, &body, timeout_seconds + 10).await;
        let payload = Self::json_of(resp.as_ref());
        let explicit = resolve_poll_success(&payload);
        let canonical = matches!(payload.get("msgs"), Some(Value::Array(_)));
        let success =
            !payload.is_empty() && (explicit == Some(true) || (explicit.is_none() && canonical));
        let mut last_message = None;
        if !payload.is_empty() && explicit == Some(false) {
            last_message = Some(
                find_in(
                    &payload,
                    &["errmsg", "message", "error", "error_msg", "detail"],
                )
                .filter(py::truthy)
                .unwrap_or_else(|| json!(short(&Value::Object(payload.clone())))),
            );
        }
        if payload.is_empty() {
            return (
                Vec::new(),
                self.sync_buf.clone(),
                poll_result(false, &JsonMap::new(), Some(json!("轮询返回空响应")), 0, 0),
            );
        }
        if !success {
            let message = last_message
                .filter(py::truthy)
                .unwrap_or_else(|| json!("轮询响应未明确成功"));
            return (
                Vec::new(),
                self.sync_buf.clone(),
                poll_result(false, &payload, Some(message), 0, 0),
            );
        }
        if !canonical {
            let resp_text = short(&Value::Object(payload.clone()));
            tracing::warn!(target: "mp_notify", "getupdates 返回非官方结构，已拒绝消费: {resp_text}");
            return (
                Vec::new(),
                self.sync_buf.clone(),
                poll_result(
                    false,
                    &payload,
                    Some(json!("轮询响应结构非官方，缺少顶层 msgs 字段")),
                    0,
                    0,
                ),
            );
        }
        let sync_buf =
            pick_present_value(&payload, &["get_updates_buf", "sync_buf", "syncBuf"]).cloned();
        let items = payload
            .get("msgs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parsed: Vec<IncomingItem> = items.iter().filter_map(parse_incoming).collect();
        if let Some(buf) = sync_buf {
            self.sync_buf = Some(py::py_str(&buf));
        }
        let result = poll_result(true, &payload, None, items.len(), parsed.len());
        (parsed, self.sync_buf.clone(), result)
    }

    /// `test_connection`：调用 `getconfig`；`ilink_user_id required` 也视为连通。
    pub async fn test_connection(&self) -> (bool, Value) {
        if self.token().is_none() {
            return (false, json!("未登录，缺少 bot token"));
        }
        let resp = self
            .post_json(
                &format!("{}/ilink/bot/getconfig", self.base_url),
                &json!({}),
                self.timeout,
            )
            .await;
        let payload = Self::json_of(resp.as_ref());
        if ok(&payload) {
            return (true, json!("连接正常"));
        }
        let fallback = json!("连接失败");
        let err = py::or_chain(&[
            payload.get("errmsg"),
            payload.get("message"),
            Some(&fallback),
        ]);
        if lower_strip(&err).contains("ilink_user_id required") {
            return (true, json!("连接正常"));
        }
        (false, err)
    }
}

/// `payload.get('data') or payload.get('result') or payload`（非字典按空字典）。
fn data_of(payload: &JsonMap) -> JsonMap {
    let data = py::or_chain(&[payload.get("data"), payload.get("result")]);
    match data {
        Value::Object(map) if !map.is_empty() => map,
        v if py::truthy(&v) => JsonMap::new(),
        _ => payload.clone(),
    }
}

fn qrcode_url_of(data: &JsonMap) -> Value {
    py::or_chain(&[
        data.get("qrcode_url"),
        data.get("url"),
        data.get("qrcodeUrl"),
        data.get("qr_url"),
        data.get("qrcode_img_content"),
        data.get("qrcode_img_url"),
        data.get("qr_img"),
    ])
}

/// `_is_send_http_success`：2xx 且（无正文或正文未声明失败）。
fn http_success(resp: Option<&Response>, payload: &JsonMap) -> bool {
    let Some(resp) = resp else {
        return false;
    };
    if !(200..300).contains(&resp.status().as_u16()) {
        return false;
    }
    payload.is_empty() || !is_send_explicit_failure(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_candidates() {
        assert_eq!(
            build_user_candidates("x@im.wechat"),
            vec!["x@im.wechat", "x"]
        );
        assert_eq!(
            build_user_candidates("plain"),
            vec!["plain", "plain@im.wechat"]
        );
        assert_eq!(
            build_user_candidates("a@b"),
            vec!["a@b", "a", "a@b@im.wechat"]
        );
        assert!(build_user_candidates("  ").is_empty());
    }

    #[test]
    fn aes_roundtrip() {
        let key = [7u8; 16];
        let cipher = encrypt_aes_ecb(b"hello", &key);
        assert_eq!(cipher.len(), aes_ecb_padded_size(5));
        let plain = decrypt_aes_ecb(&cipher, &key).unwrap();
        assert_eq!(&plain[..5], b"hello");
        assert_eq!(plain[15], 11);
    }

    #[test]
    fn short_text_truncates() {
        let long = "字".repeat(300);
        assert_eq!(short_text(&json!(long), 240).chars().count(), 243);
        assert_eq!(short_text(&json!({"a": "\n"}), 240), "{\"a\": \"\\n\"}");
        assert_eq!(short_text(&json!(" a\nb "), 240), "a b");
        assert_eq!(short_text(&Value::Null, 240), "");
    }
}
