//! Telegram 客户端（Python `app/modules/telegram/telegram.py` 的 `Telegram`）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use mp_http::{Method, Verify};
use serde_json::{Value, json};

use crate::cards::{MediaCard, TorrentCard};
use crate::http::{self, Payload, Transport};
use crate::image::{self, ImageFetcher};
use crate::py::{self, JsonMap};
use crate::runtime::{NotifyEnv, Retry, SleepKind};
use crate::telegram::api::{
    BotApi, FORWARDED_CONTENT_TYPES, InputFile, MessageArgs, TelegramError,
};
use crate::telegram::format::{
    self, MarkdownRenderer, PARSE_MODE_HTML, PARSE_MODE_PLAIN, format_detail_link, format_italic,
    format_link, format_title, prepare_text,
};

/// 429 未给出 `retry_after` 时的冷却秒数。
pub const RATE_LIMIT_DEFAULT_SECONDS: f64 = 60.0;
/// 单次投递最多等待冷却的秒数。
pub const RATE_LIMIT_MAX_WAIT_SECONDS: f64 = 60.0;
/// 单次投递最多因冷却重试的次数。
pub const RATE_LIMIT_MAX_RETRIES: u32 = 2;
/// 冷却期内跳过请求的告警间隔。
pub const RATE_LIMIT_LOG_INTERVAL_SECONDS: f64 = 60.0;
/// 两次编辑同一消息的最小间隔。
pub const EDIT_MIN_INTERVAL_SECONDS: f64 = 2.0;

/// 首次发送输入状态前的等待。
const TYPING_INITIAL_DELAY: Duration = Duration::from_secs(1);
/// 输入状态的续发间隔，客户端约 5 至 6 秒后隐藏。
const TYPING_INTERVAL: Duration = Duration::from_secs(5);
/// 输入状态的最长持续时间。
const TYPING_MAX_DURATION: Duration = Duration::from_mins(10);

/// 把收到的更新转交消息链（Python `forward_message_to_host`）。
pub trait MessageForwarder: Send + Sync {
    /// 转发；成功返回 `true`。
    fn forward(&self, payload: Value) -> bool;
}

/// Telegram 客户端的可替换依赖。
#[derive(Clone)]
pub struct TelegramDeps {
    /// 海报下载
    pub images: Arc<dyn ImageFetcher>,
    /// Markdown 转换
    pub markdown: Arc<dyn MarkdownRenderer>,
    /// 更新转发
    pub forwarder: Option<Arc<dyn MessageForwarder>>,
}

impl std::fmt::Debug for TelegramDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramDeps").finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct RateState {
    until: HashMap<String, f64>,
    skipped: HashMap<String, u64>,
    last_log: HashMap<String, f64>,
    edit_next_allowed: HashMap<(String, i64), f64>,
}

/// 待发送图片：远程地址或已加载的字节。
#[derive(Debug, Clone)]
pub enum ImageSource<'a> {
    /// 地址（经 [`ImageFetcher`] 下载）
    Url(&'a str),
    /// 字节
    Bytes(Vec<u8>),
}

/// `send_msg` 的参数（Python 关键字参数）。
#[derive(Debug, Clone)]
pub struct SendMsg {
    /// 标题
    pub title: Option<String>,
    /// 正文
    pub text: Option<String>,
    /// 图片地址
    pub image: Option<String>,
    /// 目标用户
    pub userid: Option<String>,
    /// 详情链接
    pub link: Option<String>,
    /// 按钮（`[[{text, url|callback_data}]]`）
    pub buttons: Option<Value>,
    /// 强制回复
    pub force_reply: bool,
    /// 原消息 ID
    pub original_message_id: Option<i64>,
    /// 原消息会话
    pub original_chat_id: Option<String>,
    /// 关闭链接预览
    pub disable_web_page_preview: Option<bool>,
    /// 解析模式
    pub parse_mode: Option<String>,
    /// 富文本（Rich Message 尚未迁移：按纯文本发送，见 crate 文档）
    pub rich_message: Option<String>,
    /// 私聊投递
    pub private_delivery: bool,
    /// 遇到 429 冷却时等待后补发
    pub wait_for_rate_limit: bool,
}

impl Default for SendMsg {
    fn default() -> Self {
        Self {
            title: None,
            text: None,
            image: None,
            userid: None,
            link: None,
            buttons: None,
            force_reply: false,
            original_message_id: None,
            original_chat_id: None,
            disable_web_page_preview: None,
            parse_mode: None,
            rich_message: None,
            private_delivery: false,
            wait_for_rate_limit: true,
        }
    }
}

/// 发送请求的公共参数（Python `__send_request` 的 `kwargs`）。
#[derive(Debug, Clone)]
struct SendKw {
    chat_id: String,
    parse_mode: String,
    reply_markup: Option<Value>,
    message_thread_id: Option<i64>,
    reply_to_message_id: Option<Value>,
}

impl SendKw {
    fn args<'a>(
        &'a self,
        text: Option<&'a str>,
        reply_markup: Option<&'a Value>,
        dwp: Option<bool>,
    ) -> MessageArgs<'a> {
        MessageArgs {
            chat_id: &self.chat_id,
            text,
            parse_mode: Some(&self.parse_mode),
            reply_markup,
            disable_web_page_preview: dwp,
            reply_to_message_id: self.reply_to_message_id.as_ref(),
            message_thread_id: self.message_thread_id,
        }
    }
}

/// Telegram 客户端。
pub struct Telegram {
    env: NotifyEnv,
    deps: TelegramDeps,
    token: Option<String>,
    chat_id: Option<String>,
    topic_id: Option<i64>,
    api: Option<BotApi>,
    /// 启动时没取到就在收到消息前补取。
    bot_username: OnceLock<String>,
    user_chat_mapping: Mutex<HashMap<String, String>>,
    rate: Mutex<RateState>,
}

impl std::fmt::Debug for Telegram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Telegram")
            .field("chat_id", &self.chat_id)
            .field("bot_username", &self.bot_username)
            .finish_non_exhaustive()
    }
}

fn value_str(value: &Value) -> String {
    py::py_str(value)
}

/// `str(chat_id)` 的 JSON 值视图。
fn chat_value(chat: &str) -> Value {
    json!(chat)
}

impl Telegram {
    /// `Telegram(**conf.config)`：校验配置、创建 Bot API 并 `getMe` 获取机器人用户名。
    /// 轮询线程不在此启动（见 crate 文档“延后事项”）。
    pub async fn new(config: &JsonMap, env: NotifyEnv, deps: TelegramDeps) -> Self {
        let token = py::config_str(config, "TELEGRAM_TOKEN");
        let chat_id = py::config_str(config, "TELEGRAM_CHAT_ID");
        let mut topic_id = None;
        if let Some(raw) = py::config_str(config, "TELEGRAM_TOPIC_ID") {
            let topic = py::strip(&raw);
            if !topic.is_empty() {
                match py::py_int(topic)
                    .filter(|n| *n > 0 && topic.chars().all(|c| c.is_ascii_digit()))
                {
                    Some(n) => topic_id = Some(n),
                    None => {
                        tracing::warn!(target: "mp_notify", "Telegram话题ID无效，通知将发送到默认话题");
                    }
                }
            }
        }
        let mut client = Self {
            env,
            deps,
            token,
            chat_id,
            topic_id,
            api: None,
            bot_username: OnceLock::new(),
            user_chat_mapping: Mutex::new(HashMap::new()),
            rate: Mutex::new(RateState::default()),
        };
        // 同官方版：只要有令牌就能用。没有默认会话时照常收消息，也能发给绑定的账号
        let Some(token) = client.token.clone() else {
            tracing::error!(target: "mp_notify", "Telegram配置不完整！");
            return client;
        };
        let api_url = py::config_str(config, "API_URL");
        let api = BotApi::new(
            &token,
            api_url.as_deref(),
            client.env.proxy.clone(),
            client.env.trust_env,
        );
        client.api = Some(api);
        client.ensure_identity().await;
        client
    }

    /// 还不知道自己的用户名时向平台查询。不知道就分不清群里哪些消息是发给自己的，会每条都回。
    pub async fn ensure_identity(&self) {
        let Some(api) = self
            .api
            .as_ref()
            .filter(|_| self.bot_username.get().is_none())
        else {
            return;
        };
        match api.get_me().await {
            Ok(me) => {
                if let Some(name) = py::get(&me, "username").and_then(Value::as_str) {
                    let _ = self.bot_username.set(name.to_owned());
                }
            }
            Err(e) => tracing::error!(target: "mp_notify", "获取bot信息失败: {e}"),
        }
    }

    /// Bot API（配置不完整时为 `None`）。
    #[must_use]
    pub fn bot(&self) -> Option<&BotApi> {
        self.api.as_ref()
    }

    /// 机器人用户名。
    #[must_use]
    pub fn bot_username(&self) -> Option<&str> {
        self.bot_username.get().map(String::as_str)
    }

    /// `get_state`。
    #[must_use]
    pub fn get_state(&self) -> bool {
        self.api.is_some()
    }

    /// 是否配置了默认会话。
    #[must_use]
    pub fn has_default_chat(&self) -> bool {
        self.chat_id.as_deref().is_some_and(|chat| !chat.is_empty())
    }

    fn md(&self) -> &dyn MarkdownRenderer {
        self.deps.markdown.as_ref()
    }

    fn api(&self) -> Result<&BotApi, TelegramError> {
        self.api.as_ref().ok_or_else(|| {
            TelegramError::Other("RuntimeError", "Telegram客户端未初始化".to_owned())
        })
    }

    fn configured(&self) -> bool {
        self.token.is_some()
    }

    fn rate(&self) -> std::sync::MutexGuard<'_, RateState> {
        self.rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn update_user_chat_mapping(&self, userid: Option<&Value>, chat_id: Option<&Value>) {
        if let (Some(user), Some(chat)) = (
            userid.filter(|v| py::truthy(v)),
            chat_id.filter(|v| py::truthy(v)),
        ) {
            self.user_chat_mapping
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(value_str(user), value_str(chat));
        }
    }

    fn user_chat_id(&self, userid: &str) -> Option<String> {
        if userid.is_empty() {
            return None;
        }
        self.user_chat_mapping
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(userid)
            .cloned()
    }

    /// `_determine_target_chat_id`。
    fn target_chat_id(
        &self,
        userid: Option<&str>,
        original_chat_id: Option<&str>,
        private: bool,
    ) -> String {
        let userid = userid.filter(|u| !u.is_empty());
        if private && let Some(user) = userid {
            return user.to_owned();
        }
        if let Some(original) = original_chat_id.filter(|c| !c.is_empty()) {
            return original.to_owned();
        }
        if let Some(user) = userid {
            return self.user_chat_id(user).unwrap_or_else(|| user.to_owned());
        }
        self.chat_id.clone().unwrap_or_default()
    }

    /// `_topic_kwargs`：只有发往默认会话时才带话题 ID。
    fn topic_for(&self, chat_id: &str) -> Option<i64> {
        self.topic_id
            .filter(|_| self.chat_id.as_deref() == Some(chat_id))
    }

    // ---------------------------------------------------------------- 限流

    /// `_mark_rate_limit`。
    fn mark_rate_limit(&self, chat_id: &str, err: &TelegramError, operation: &str) {
        let explicit = err.retry_after_seconds();
        #[allow(clippy::cast_possible_truncation)]
        let retry_after = explicit.unwrap_or(RATE_LIMIT_DEFAULT_SECONDS as i64);
        let now = self.env.hooks.monotonic();
        let (previous, cooldown) = {
            let mut state = self.rate();
            let previous = state.until.get(chat_id).copied().unwrap_or(0.0);
            #[allow(clippy::cast_precision_loss)]
            let cooldown = previous.max(now + retry_after.max(1) as f64);
            state.until.insert(chat_id.to_owned(), cooldown);
            if previous <= now {
                state.skipped.insert(chat_id.to_owned(), 0);
                state.last_log.insert(chat_id.to_owned(), now);
            }
            (previous, cooldown)
        };
        if cooldown > previous {
            let suffix = if explicit.is_some() {
                "（按 retry_after）"
            } else {
                "（未提供 retry_after，使用默认值）"
            };
            tracing::warn!(
                target: "mp_notify",
                "Telegram{operation}触发429，chat_id={chat_id}，冷却{retry_after}秒{suffix}"
            );
        }
    }

    /// `_is_chat_rate_limited`：冷却中时累计跳过次数并按间隔告警。
    fn is_chat_rate_limited(&self, chat_id: &str, operation: &str) -> bool {
        let now = self.env.hooks.monotonic();
        let mut state = self.rate();
        let cooldown = state.until.get(chat_id).copied().unwrap_or(0.0);
        if cooldown <= now {
            if state.until.contains_key(chat_id) {
                state.skipped.remove(chat_id);
                state.until.remove(chat_id);
                state.last_log.remove(chat_id);
            }
            return false;
        }
        let skipped = state.skipped.get(chat_id).copied().unwrap_or(0) + 1;
        state.skipped.insert(chat_id.to_owned(), skipped);
        let last = state.last_log.get(chat_id).copied().unwrap_or(0.0);
        if skipped == 1 || now - last >= RATE_LIMIT_LOG_INTERVAL_SECONDS {
            state.last_log.insert(chat_id.to_owned(), now);
            #[allow(clippy::cast_possible_truncation)]
            let remaining = ((cooldown - now) as i64).max(0);
            drop(state);
            tracing::warn!(
                target: "mp_notify",
                "Telegram{operation}处于429冷却，跳过后续请求：chat_id={chat_id}，剩余约{remaining}秒，累计跳过{skipped}次"
            );
        }
        true
    }

    /// `_has_active_rate_limit`。
    fn has_active_rate_limit(&self, chat_id: &str) -> bool {
        let now = self.env.hooks.monotonic();
        self.rate().until.get(chat_id).copied().unwrap_or(0.0) > now
    }

    /// `_wait_for_rate_limit`：预算内等待冷却结束，返回（是否可发送, 剩余预算）。
    async fn wait_for_rate_limit(
        &self,
        chat_id: &str,
        operation: &str,
        remaining_budget: f64,
    ) -> (bool, f64) {
        let mut budget = remaining_budget.max(0.0);
        if budget <= 0.0 {
            return (!self.is_chat_rate_limited(chat_id, operation), 0.0);
        }
        let mut waits = 0;
        loop {
            let now = self.env.hooks.monotonic();
            let remaining = {
                let mut state = self.rate();
                let cooldown = state.until.get(chat_id).copied().unwrap_or(0.0);
                if cooldown <= now {
                    if state.until.contains_key(chat_id) {
                        state.skipped.remove(chat_id);
                        state.until.remove(chat_id);
                        state.last_log.remove(chat_id);
                    }
                    return (true, budget);
                }
                cooldown - now
            };
            #[allow(clippy::cast_possible_truncation)]
            let rounded = (remaining as i64).max(1);
            if remaining > budget {
                tracing::warn!(
                    target: "mp_notify",
                    "Telegram{operation}处于429冷却，剩余约{rounded}秒超出等待上限（剩余预算{budget:.1}秒），放弃补发：chat_id={chat_id}"
                );
                self.is_chat_rate_limited(chat_id, operation);
                return (false, budget);
            }
            if waits >= RATE_LIMIT_MAX_RETRIES {
                tracing::warn!(
                    target: "mp_notify",
                    "Telegram{operation}持续处于429冷却，已达单次等待重试上限（剩余约{rounded}秒），放弃补发：chat_id={chat_id}"
                );
                self.is_chat_rate_limited(chat_id, operation);
                return (false, budget);
            }
            self.env.hooks.sleep(SleepKind::Cooldown, remaining).await;
            budget = (budget - remaining).max(0.0);
            waits += 1;
        }
    }

    /// `_remember_sent_message`：记录可编辑时间。
    fn remember_sent_message(&self, sent: Option<&Value>, chat_id: &str) {
        let Some(sent) = sent.and_then(Value::as_object) else {
            return;
        };
        let Some(message_id) = sent
            .get("message_id")
            .filter(|v| py::truthy(v))
            .and_then(crate::incoming::py_int_value)
        else {
            return;
        };
        let target = sent
            .get("chat")
            .and_then(|c| c.get("id"))
            .map_or_else(|| chat_id.to_owned(), value_str);
        let now = self.env.hooks.monotonic();
        self.rate()
            .edit_next_allowed
            .insert((target, message_id), now + EDIT_MIN_INTERVAL_SECONDS);
    }

    /// `_sent_result`。
    #[must_use]
    pub fn sent_result(sent: Option<&Value>, chat_id: &str) -> Value {
        if let Some(map) = sent.and_then(Value::as_object)
            && let Some(message_id) = map.get("message_id")
        {
            let chat = map
                .get("chat")
                .and_then(|c| c.get("id"))
                .cloned()
                .unwrap_or_else(|| chat_value(chat_id));
            return json!({"success": true, "message_id": message_id, "chat_id": chat});
        }
        json!({"success": sent.is_some_and(py::truthy)})
    }

    // ---------------------------------------------------------------- 发送

    /// `send_msg`：返回 `{"success": ..., "message_id": ..., "chat_id": ...}`；未配置时为 `None`。
    pub async fn send_msg(&self, msg: &SendMsg) -> Option<Value> {
        if !self.configured() {
            return None;
        }
        let parse_mode = format::normalize_parse_mode(msg.parse_mode.as_deref());
        let chat_id = self.target_chat_id(
            msg.userid.as_deref(),
            msg.original_chat_id.as_deref(),
            msg.private_delivery,
        );
        let budget = if msg.wait_for_rate_limit {
            RATE_LIMIT_MAX_WAIT_SECONDS
        } else {
            0.0
        };
        let (allowed, budget) = self.wait_for_rate_limit(&chat_id, "发送", budget).await;
        if !allowed {
            return Some(json!({"success": false}));
        }
        let empty = |v: &Option<String>| v.as_deref().is_none_or(str::is_empty);
        if empty(&msg.title) && empty(&msg.text) && empty(&msg.rich_message) {
            tracing::warn!(target: "mp_notify", "标题、内容和富文本内容不能同时为空");
            return Some(json!({"success": false}));
        }
        match self.send_msg_inner(msg, parse_mode, &chat_id, budget).await {
            Ok(value) => Some(value),
            Err(e) => {
                tracing::error!(target: "mp_notify", "发送消息失败：{e}");
                Some(json!({"success": false}))
            }
        }
    }

    async fn send_msg_inner(
        &self,
        msg: &SendMsg,
        parse_mode: &str,
        chat_id: &str,
        budget: f64,
    ) -> Result<Value, TelegramError> {
        let bold_title = format_title(msg.title.as_deref(), parse_mode, self.md());
        let text = msg.text.as_deref().filter(|t| !t.is_empty());
        let mut caption = match (bold_title, text) {
            (Some(title), Some(text)) => format!("{title}\n{text}"),
            (Some(title), None) => title,
            (None, Some(text)) => text.to_owned(),
            (None, None) => String::new(),
        };
        if let Some(link) = msg.link.as_deref().filter(|l| !l.is_empty()) {
            caption = format!("{caption}\n{}", format_detail_link(link, parse_mode));
        }
        let buttons = msg.buttons.as_ref().filter(|b| py::truthy(b));
        let reply_markup = match buttons {
            Some(buttons) => Some(
                format::inline_keyboard(buttons)
                    .map_err(|e| TelegramError::Other("KeyError", e))?,
            ),
            None if msg.force_reply => Some(format::force_reply_markup()),
            None => None,
        };
        if let Some(rich) = msg.rich_message.as_deref().filter(|r| !r.is_empty()) {
            let sent = self
                .send_plain_fallback(
                    chat_id,
                    rich,
                    reply_markup.as_ref(),
                    if msg.wait_for_rate_limit { budget } else { 0.0 },
                    if msg.wait_for_rate_limit {
                        RATE_LIMIT_MAX_RETRIES
                    } else {
                        0
                    },
                )
                .await;
            self.remember_sent_message(sent.as_ref(), chat_id);
            return Ok(Self::sent_result(sent.as_ref(), chat_id));
        }
        let image = msg
            .image
            .as_deref()
            .filter(|i| !i.is_empty())
            .map(ImageSource::Url);
        if let (Some(message_id), Some(original_chat)) = (
            msg.original_message_id.filter(|id| *id != 0),
            msg.original_chat_id.as_deref().filter(|c| !c.is_empty()),
        ) {
            if msg.force_reply && reply_markup.is_some() && buttons.is_none() {
                let sent = self
                    .send_request(
                        Some(original_chat),
                        image,
                        &caption,
                        reply_markup,
                        msg.disable_web_page_preview,
                        parse_mode,
                        Some(json!(message_id)),
                        msg.wait_for_rate_limit,
                        budget,
                    )
                    .await;
                self.remember_sent_message(sent.as_ref(), original_chat);
                return Ok(Self::sent_result(sent.as_ref(), chat_id));
            }
            let result = self
                .edit_with_rate_limit(
                    original_chat,
                    message_id,
                    &caption,
                    buttons,
                    msg.image.as_deref(),
                    msg.disable_web_page_preview,
                    parse_mode,
                    msg.wait_for_rate_limit,
                    budget,
                )
                .await;
            return Ok(
                json!({"success": result == Some(true), "message_id": message_id, "chat_id": original_chat}),
            );
        }
        let sent = self
            .send_request(
                Some(chat_id),
                image,
                &caption,
                reply_markup,
                msg.disable_web_page_preview,
                parse_mode,
                None,
                msg.wait_for_rate_limit,
                budget,
            )
            .await;
        self.remember_sent_message(sent.as_ref(), chat_id);
        Ok(Self::sent_result(sent.as_ref(), chat_id))
    }

    /// `__send_plain_fallback`：以纯文本发送 Rich Message 原文。
    async fn send_plain_fallback(
        &self,
        chat_id: &str,
        text: &str,
        reply_markup: Option<&Value>,
        budget: f64,
        retries: u32,
    ) -> Option<Value> {
        let thread = self.topic_for(chat_id);
        let mut budget = budget.max(0.0);
        let mut attempts = retries;
        let api = self.api.as_ref()?;
        loop {
            let args = MessageArgs {
                chat_id,
                text: Some(text),
                parse_mode: Some(PARSE_MODE_PLAIN),
                reply_markup,
                message_thread_id: thread,
                ..MessageArgs::default()
            };
            match api.send_message(&args).await {
                Ok(sent) => return Some(sent),
                Err(err) => {
                    if err.is_rate_limit() {
                        self.mark_rate_limit(chat_id, &err, "发送");
                        if attempts > 0 {
                            let (allowed, rest) =
                                self.wait_for_rate_limit(chat_id, "发送", budget).await;
                            budget = rest;
                            if allowed {
                                attempts -= 1;
                                continue;
                            }
                        }
                    }
                    tracing::error!(target: "mp_notify", "Telegram Rich Message 降级为纯文本发送仍失败：{err}");
                    return None;
                }
            }
        }
    }

    /// `__process_image`。
    async fn process_image(&self, image: Option<ImageSource<'_>>) -> Option<Vec<u8>> {
        match image? {
            ImageSource::Bytes(bytes) => Some(bytes),
            ImageSource::Url(url) => {
                let fetched = self
                    .deps
                    .images
                    .fetch_image(url)
                    .await
                    .filter(|b| !b.is_empty());
                if fetched.is_none() {
                    tracing::warn!(target: "mp_notify", "图片获取失败: {url}，仅发送文本消息");
                }
                fetched
            }
        }
    }

    /// `__send_request`：按长度选择短消息、长纯文本/HTML 或长 Markdown 发送；429 时按预算等待重试。
    #[allow(clippy::too_many_arguments)]
    async fn send_request(
        &self,
        userid: Option<&str>,
        image: Option<ImageSource<'_>>,
        caption: &str,
        reply_markup: Option<Value>,
        dwp: Option<bool>,
        parse_mode: &str,
        reply_to_message_id: Option<Value>,
        wait_for_rate_limit: bool,
        rate_limit_budget: f64,
    ) -> Option<Value> {
        let target = userid
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .or_else(|| self.chat_id.clone())
            .unwrap_or_default();
        let kw = SendKw {
            chat_id: target.clone(),
            parse_mode: parse_mode.to_owned(),
            reply_markup,
            message_thread_id: self.topic_for(&target),
            reply_to_message_id: reply_to_message_id.filter(py::truthy),
        };
        let image = self.process_image(image).await;
        let limit = if image.is_some() { 1024 } else { 4096 };
        let mut sent_idx: HashSet<usize> = HashSet::new();
        let mut retries = if wait_for_rate_limit {
            RATE_LIMIT_MAX_RETRIES
        } else {
            0
        };
        let mut budget = if wait_for_rate_limit {
            rate_limit_budget
        } else {
            0.0
        };
        loop {
            let result = if py::char_len(caption) < limit {
                self.send_short_message(image.as_deref(), caption, dwp, &kw)
                    .await
            } else if parse_mode == PARSE_MODE_PLAIN || parse_mode == PARSE_MODE_HTML {
                self.send_long_plain_message(
                    image.as_deref(),
                    caption,
                    limit,
                    &mut sent_idx,
                    dwp,
                    &kw,
                )
                .await
            } else {
                self.send_long_message(image.as_deref(), caption, &mut sent_idx, dwp, &kw)
                    .await
            };
            match result {
                Ok(sent) => return sent,
                Err(e @ TelegramError::RateLimited(..)) => {
                    if retries > 0 {
                        let (allowed, rest) =
                            self.wait_for_rate_limit(&target, "发送", budget).await;
                        budget = rest;
                        if allowed {
                            retries -= 1;
                            continue;
                        }
                    }
                    tracing::error!(target: "mp_notify", "发送Telegram消息失败: {e}");
                    return None;
                }
                Err(e) => {
                    tracing::error!(target: "mp_notify", "发送Telegram消息失败: {e}");
                    return None;
                }
            }
        }
    }

    /// `@retry(RetryException)` 包装：`RateLimited` 属立即异常，不重试。
    async fn with_retry<'a, F, Fut>(
        &'a self,
        mut attempt: F,
    ) -> Result<Option<Value>, TelegramError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, TelegramError>> + 'a,
    {
        let mut retry = Retry::default();
        loop {
            match attempt().await {
                Err(TelegramError::Retry(message, cause)) => {
                    if !retry.again(self.env.hooks.as_ref(), &message).await {
                        return Err(TelegramError::Retry(message, cause));
                    }
                }
                other => return other,
            }
        }
    }

    /// `__send_short_message`（`@retry(RetryException)`）。
    async fn send_short_message(
        &self,
        image: Option<&[u8]>,
        caption: &str,
        dwp: Option<bool>,
        kw: &SendKw,
    ) -> Result<Option<Value>, TelegramError> {
        self.with_retry(|| async move {
            let text = prepare_text(Some(caption), &kw.parse_mode, self.md());
            let result = match image {
                Some(photo) => {
                    self.send_photo_or_text(
                        photo.to_vec(),
                        text.as_deref(),
                        dwp,
                        kw,
                        kw.reply_markup.as_ref(),
                    )
                    .await
                }
                None => {
                    self.api()?
                        .send_message(&kw.args(text.as_deref(), kw.reply_markup.as_ref(), dwp))
                        .await
                }
            };
            let kind = if image.is_some() { "图片" } else { "文本" };
            match result {
                Ok(sent) => Ok(Some(sent)),
                Err(err) if err.is_rate_limit() => {
                    self.mark_rate_limit(&kw.chat_id, &err, "发送");
                    Err(TelegramError::RateLimited(
                        format!("发送 Telegram {kind}消息被限流：{err}"),
                        Box::new(err),
                    ))
                }
                Err(err) => Err(TelegramError::Retry(
                    format!("发送{kind}消息失败：{err}"),
                    Some(Box::new(err)),
                )),
            }
        })
        .await
    }

    /// `__send_photo`（`@retry(TelegramNetworkError)`）。
    async fn send_photo(
        &self,
        photo: InputFile,
        caption: Option<&str>,
        kw: &SendKw,
        reply_markup: Option<&Value>,
    ) -> Result<Value, TelegramError> {
        let mut retry = Retry::default();
        loop {
            let api = self.api()?;
            match api
                .send_media(
                    "sendPhoto",
                    "photo",
                    photo.clone(),
                    &kw.args(caption, reply_markup, None),
                )
                .await
            {
                Err(err) if err.is_network() => {
                    if !retry.again(self.env.hooks.as_ref(), &err.to_string()).await {
                        return Err(err);
                    }
                }
                other => return other,
            }
        }
    }

    /// `__send_photo_or_text`：海报失败（非限流且有说明）时改发文本。
    async fn send_photo_or_text(
        &self,
        photo: Vec<u8>,
        caption: Option<&str>,
        dwp: Option<bool>,
        kw: &SendKw,
        reply_markup: Option<&Value>,
    ) -> Result<Value, TelegramError> {
        match self
            .send_photo(InputFile::Raw(photo), caption, kw, reply_markup)
            .await
        {
            Ok(sent) => Ok(sent),
            Err(error) => {
                if error.is_rate_limit() || caption.is_none_or(str::is_empty) {
                    return Err(error);
                }
                tracing::warn!(target: "mp_notify", "Telegram 海报发送失败，改为发送文本：{error}");
                self.api()?
                    .send_message(&kw.args(caption, reply_markup, dwp))
                    .await
            }
        }
    }

    /// `__send_long_plain_message`（`@retry(RetryException)`）：HTML 按标签安全切分，纯文本按换行切分。
    async fn send_long_plain_message(
        &self,
        image: Option<&[u8]>,
        caption: &str,
        limit: usize,
        sent_idx: &mut HashSet<usize>,
        dwp: Option<bool>,
        kw: &SendKw,
    ) -> Result<Option<Value>, TelegramError> {
        let chunks = if kw.parse_mode == PARSE_MODE_HTML {
            format::HtmlSplitter::new(limit).split(caption)
        } else {
            format::split_plain_text(caption, limit)
        };
        let delivered = Mutex::new(std::mem::take(sent_idx));
        let result = self
            .with_retry(|| {
                let chunks = &chunks;
                let delivered = &delivered;
                async move {
                    let mut ret = None;
                    for (index, chunk) in chunks.iter().enumerate() {
                        if delivered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .contains(&index)
                        {
                            continue;
                        }
                        let markup = if index == 0 {
                            kw.reply_markup.as_ref()
                        } else {
                            None
                        };
                        let sent = match image {
                            Some(photo) if index == 0 => {
                                self.send_photo_or_text(
                                    photo.to_vec(),
                                    Some(chunk),
                                    dwp,
                                    kw,
                                    markup,
                                )
                                .await
                            }
                            _ => match self.api() {
                                Ok(api) => {
                                    api.send_message(&kw.args(Some(chunk), markup, dwp)).await
                                }
                                Err(e) => Err(e),
                            },
                        };
                        match sent {
                            Ok(sent) => {
                                ret = Some(sent);
                                delivered
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .insert(index);
                            }
                            Err(err) if err.is_rate_limit() => {
                                self.mark_rate_limit(&kw.chat_id, &err, "发送");
                                return Err(TelegramError::RateLimited(
                                    format!("发送 Telegram 长消息被限流：{err}"),
                                    Box::new(err),
                                ));
                            }
                            Err(err) => {
                                return Err(TelegramError::Retry(
                                    "长消息发送失败".to_owned(),
                                    Some(Box::new(err)),
                                ));
                            }
                        }
                    }
                    Ok(ret)
                }
            })
            .await;
        *sent_idx = delivered
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        result
    }

    /// `__send_long_message`（`@retry(RetryException)`）：Markdown 长消息经 [`MarkdownRenderer::telegramify`] 拆分。
    async fn send_long_message(
        &self,
        image: Option<&[u8]>,
        caption: &str,
        sent_idx: &mut HashSet<usize>,
        dwp: Option<bool>,
        kw: &SendKw,
    ) -> Result<Option<Value>, TelegramError> {
        let boxes = self.md().telegramify(caption);
        let delivered = Mutex::new(std::mem::take(sent_idx));
        let result = self
            .with_retry(|| {
                let boxes = &boxes;
                let delivered = &delivered;
                async move {
                    let mut ret = None;
                    for (i, item) in boxes.iter().enumerate() {
                        if delivered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .contains(&i)
                        {
                            continue;
                        }
                        let markup = if i == 0 {
                            kw.reply_markup.as_ref()
                        } else {
                            None
                        };
                        let sent = match image {
                            Some(photo) if i == 0 => {
                                self.send_photo_or_text(photo.to_vec(), Some(item), dwp, kw, markup)
                                    .await
                            }
                            _ => match self.api() {
                                Ok(api) => {
                                    api.send_message(&kw.args(Some(item), markup, dwp)).await
                                }
                                Err(e) => Err(e),
                            },
                        };
                        match sent {
                            Ok(sent) => {
                                ret = Some(sent);
                                delivered
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .insert(i);
                            }
                            Err(err) if err.is_rate_limit() => {
                                self.mark_rate_limit(&kw.chat_id, &err, "发送");
                                return Err(TelegramError::RateLimited(
                                    format!("发送 Telegram 消息被限流：{err}"),
                                    Box::new(err),
                                ));
                            }
                            Err(err) => {
                                return Err(TelegramError::Retry(
                                    format!("消息 [{}/{}] 发送失败", i + 1, boxes.len()),
                                    Some(Box::new(err)),
                                ));
                            }
                        }
                    }
                    Ok(ret)
                }
            })
            .await;
        *sent_idx = delivered
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        result
    }

    // ---------------------------------------------------------------- 编辑

    /// `_edit_with_rate_limit`。
    #[allow(clippy::too_many_arguments)]
    async fn edit_with_rate_limit(
        &self,
        chat_id: &str,
        message_id: i64,
        text: &str,
        buttons: Option<&Value>,
        image: Option<&str>,
        dwp: Option<bool>,
        parse_mode: &str,
        wait: bool,
        budget: f64,
    ) -> Option<bool> {
        let mut retries = if wait { RATE_LIMIT_MAX_RETRIES } else { 0 };
        let mut budget = if wait { budget } else { 0.0 };
        loop {
            let result = self
                .edit_message(chat_id, message_id, text, buttons, image, dwp, parse_mode)
                .await;
            if result == Some(true) || retries == 0 || !self.has_active_rate_limit(chat_id) {
                return result;
            }
            let (allowed, rest) = self.wait_for_rate_limit(chat_id, "编辑", budget).await;
            budget = rest;
            if !allowed {
                return Some(false);
            }
            retries -= 1;
        }
    }

    /// `edit_msg`：更新交互消息的标题、正文与按钮；处于冷却或两次编辑间隔不足时不等待，直接返回 `false`。
    pub async fn edit_msg(
        &self,
        chat_id: &str,
        message_id: i64,
        title: Option<&str>,
        text: &str,
        buttons: Option<&Value>,
        parse_mode: Option<&str>,
    ) -> Option<bool> {
        self.api.as_ref()?;
        let parse_mode = format::normalize_parse_mode(parse_mode);
        let title = title.filter(|title| !title.is_empty());
        let caption = match (format_title(title, parse_mode, self.md()), text) {
            (Some(title), "") => title,
            (Some(title), text) => format!("{title}\n{text}"),
            (None, "") => return Some(false),
            (None, text) => text.to_owned(),
        };
        let (allowed, _) = self.wait_for_rate_limit(chat_id, "编辑", 0.0).await;
        if !allowed || !self.reserve_edit(chat_id, message_id) {
            return Some(false);
        }
        let edited = self
            .edit_message(
                chat_id, message_id, &caption, buttons, None, None, parse_mode,
            )
            .await;
        if edited == Some(true) {
            let next = self.env.hooks.monotonic() + EDIT_MIN_INTERVAL_SECONDS;
            self.rate()
                .edit_next_allowed
                .insert((chat_id.to_owned(), message_id), next);
        }
        edited
    }

    /// `_reserve_edit`：预留一次编辑，距上次不足最小间隔时为 `false`。
    fn reserve_edit(&self, chat_id: &str, message_id: i64) -> bool {
        let now = self.env.hooks.monotonic();
        let mut state = self.rate();
        // 间隔已过的记录没有用处，不让它们随消息数增长。
        state.edit_next_allowed.retain(|_, next| *next > now);
        let key = (chat_id.to_owned(), message_id);
        if state.edit_next_allowed.contains_key(&key) {
            return false;
        }
        let next = now + EDIT_MIN_INTERVAL_SECONDS;
        state.edit_next_allowed.insert(key, next);
        true
    }

    /// 输入状态的目标会话：原会话，其次用户最近的会话，最后是用户本身。
    #[must_use]
    pub fn typing_target(&self, chat_id: Option<&str>, userid: Option<&str>) -> Option<String> {
        let userid = userid.filter(|userid| !userid.is_empty());
        chat_id
            .filter(|chat| !chat.is_empty())
            .map(str::to_owned)
            .or_else(|| self.user_chat_id(userid?))
            .or_else(|| userid.map(str::to_owned))
    }

    /// 持续显示“正在输入”，最长十分钟；丢弃 future 即停止。短响应在首次发送前就会结束。
    pub async fn keep_typing(&self, chat_id: &str) {
        let Some(api) = self.api.as_ref() else {
            return;
        };
        let typing = async {
            tokio::time::sleep(TYPING_INITIAL_DELAY).await;
            loop {
                if let Err(error) = api.send_chat_action(chat_id, "typing").await {
                    tracing::debug!(target: "mp_notify", "发送typing状态失败: {error}");
                }
                tokio::time::sleep(TYPING_INTERVAL).await;
            }
        };
        let _: Result<(), _> = tokio::time::timeout(TYPING_MAX_DURATION, typing).await;
    }

    /// `__edit_message_text_or_caption`。
    async fn edit_text_or_caption(
        &self,
        chat_id: &str,
        message_id: i64,
        text: &str,
        reply_markup: Option<&Value>,
        dwp: Option<bool>,
        parse_mode: &str,
    ) -> Result<bool, TelegramError> {
        let api = self.api()?;
        let prepared = prepare_text(Some(text), parse_mode, self.md());
        let prepared_value = prepared.clone().map_or(Value::Null, Value::String);
        let parse_value = if parse_mode.is_empty() {
            Value::Null
        } else {
            json!(parse_mode)
        };
        let markup = reply_markup.cloned().unwrap_or(Value::Null);
        let result = api
            .call(
                "editMessageText",
                &[
                    ("chat_id", json!(chat_id)),
                    ("message_id", json!(message_id)),
                    ("text", prepared_value.clone()),
                    ("parse_mode", parse_value.clone()),
                    ("reply_markup", markup.clone()),
                    (
                        "link_preview_options",
                        dwp.map_or(Value::Null, |d| json!({"is_disabled": d})),
                    ),
                ],
                Vec::new(),
                crate::telegram::api::READ_TIMEOUT_SECONDS,
            )
            .await;
        let Err(err) = result else {
            return Ok(true);
        };
        let lower = err.to_string().to_lowercase();
        if lower.contains("message is not modified") {
            return Ok(true);
        }
        if !lower.contains("there is no text in the message to edit") {
            return Err(err);
        }
        let caption = api
            .call(
                "editMessageCaption",
                &[
                    ("chat_id", json!(chat_id)),
                    ("message_id", json!(message_id)),
                    ("caption", prepared_value),
                    ("parse_mode", parse_value),
                    ("reply_markup", markup),
                ],
                Vec::new(),
                crate::telegram::api::READ_TIMEOUT_SECONDS,
            )
            .await;
        match caption {
            Ok(_) => Ok(true),
            Err(err)
                if err
                    .to_string()
                    .to_lowercase()
                    .contains("message is not modified") =>
            {
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    /// `__edit_message`：有图片时编辑媒体，否则编辑文本/说明；失败按限流、未修改、图片地址错误分别处理。
    #[allow(clippy::too_many_arguments)]
    async fn edit_message(
        &self,
        chat_id: &str,
        message_id: i64,
        text: &str,
        buttons: Option<&Value>,
        image: Option<&str>,
        dwp: Option<bool>,
        parse_mode: &str,
    ) -> Option<bool> {
        let api = self.api.as_ref()?;
        let reply_markup = match buttons
            .filter(|b| py::truthy(b))
            .map(format::inline_keyboard)
        {
            Some(Ok(markup)) => Some(markup),
            Some(Err(e)) => {
                tracing::error!(target: "mp_notify", "编辑消息失败：{e}");
                return Some(false);
            }
            None => None,
        };
        let image = image.filter(|i| !i.is_empty());
        let result = match image {
            Some(image) => {
                let mut media = json!({"type": "photo", "media": image, "caption": prepare_text(Some(text), parse_mode, self.md())});
                if !parse_mode.is_empty() {
                    media["parse_mode"] = json!(parse_mode);
                }
                api.call(
                    "editMessageMedia",
                    &[
                        ("chat_id", json!(chat_id)),
                        ("message_id", json!(message_id)),
                        ("media", media),
                        ("reply_markup", reply_markup.clone().unwrap_or(Value::Null)),
                    ],
                    Vec::new(),
                    crate::telegram::api::READ_TIMEOUT_SECONDS,
                )
                .await
                .map(|_| true)
            }
            None => {
                self.edit_text_or_caption(
                    chat_id,
                    message_id,
                    text,
                    reply_markup.as_ref(),
                    dwp,
                    parse_mode,
                )
                .await
            }
        };
        let mut error = match result {
            Ok(ok) => return Some(ok),
            Err(e) => e,
        };
        if error.is_rate_limit() {
            self.mark_rate_limit(chat_id, &error, "编辑");
            return Some(false);
        }
        let lower = error.to_string().to_lowercase();
        if lower.contains("message is not modified") {
            return Some(true);
        }
        if image.is_some() && lower.contains("failed to get http url content") {
            tracing::warn!(target: "mp_notify", "Telegram图片编辑失败，降级为文本编辑：{error}");
            match self
                .edit_text_or_caption(
                    chat_id,
                    message_id,
                    text,
                    reply_markup.as_ref(),
                    dwp,
                    parse_mode,
                )
                .await
            {
                Ok(ok) => return Some(ok),
                Err(e) => error = e,
            }
        }
        tracing::error!(target: "mp_notify", "编辑消息失败：{error}");
        Some(false)
    }

    // ---------------------------------------------------------------- 其他发送

    /// `send_image`：按原图发送（data URL、HTTP(S) 或本地路径）。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_image(
        &self,
        image: &str,
        title: Option<&str>,
        text: Option<&str>,
        userid: Option<&str>,
        original_chat_id: Option<&str>,
        parse_mode: Option<&str>,
        buttons: Option<&Value>,
        private_delivery: bool,
        wait_for_rate_limit: bool,
    ) -> Option<Value> {
        if !self.configured() {
            return None;
        }
        let chat_id = self.target_chat_id(userid, original_chat_id, private_delivery);
        let budget = if wait_for_rate_limit {
            RATE_LIMIT_MAX_WAIT_SECONDS
        } else {
            0.0
        };
        let (allowed, budget) = self.wait_for_rate_limit(&chat_id, "发送", budget).await;
        if !allowed {
            return Some(json!({"success": false}));
        }
        let Some((content, _suffix)) = image::load_image(image, &self.env).await else {
            return Some(json!({"success": false}));
        };
        let mode = format::normalize_parse_mode(parse_mode);
        let caption: Vec<String> = [
            format_title(title, mode, self.md()),
            text.filter(|t| !t.is_empty()).map(str::to_owned),
        ]
        .into_iter()
        .flatten()
        .collect();
        let reply_markup = match buttons
            .filter(|b| py::truthy(b))
            .map(format::inline_keyboard)
        {
            Some(Ok(markup)) => Some(markup),
            Some(Err(_)) => {
                tracing::error!(target: "mp_notify", "Telegram 原图发送失败：KeyError");
                return Some(json!({"success": false}));
            }
            None => None,
        };
        let sent = self
            .send_request(
                Some(&chat_id),
                Some(ImageSource::Bytes(content)),
                &caption.join("\n"),
                reply_markup,
                None,
                mode,
                None,
                wait_for_rate_limit,
                budget,
            )
            .await;
        self.remember_sent_message(sent.as_ref(), &chat_id);
        Some(Self::sent_result(sent.as_ref(), &chat_id))
    }

    /// `send_file`：图片扩展名走 `sendPhoto`，其余走 `sendDocument`。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_file(
        &self,
        file_path: &str,
        userid: Option<&str>,
        title: Option<&str>,
        text: Option<&str>,
        file_name: Option<&str>,
        original_chat_id: Option<&str>,
        parse_mode: Option<&str>,
        buttons: Option<&Value>,
        private_delivery: bool,
    ) -> Option<Value> {
        if self.api.is_none() || file_path.is_empty() {
            return None;
        }
        let chat_id = self.target_chat_id(userid, original_chat_id, private_delivery);
        let parse_mode = format::normalize_parse_mode(parse_mode);
        let path = std::path::Path::new(file_path);
        if !path.is_file() {
            tracing::error!(target: "mp_notify", "附件文件不存在: {file_path}");
            return Some(json!({"success": false}));
        }
        let local_name = crate::fsio::basename(file_path);
        let send_name = file_name.filter(|n| !n.is_empty()).unwrap_or(local_name);
        let suffix = path_suffix(local_name).to_lowercase();
        let is_image =
            [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"].contains(&suffix.as_str());
        let result: Result<Value, TelegramError> = async {
            let bold_title = format_title(title, parse_mode, self.md());
            let text = text.filter(|t| !t.is_empty());
            let caption = match (bold_title, text) {
                (Some(t), Some(x)) => format!("{t}\n{x}"),
                (Some(t), None) => t,
                (None, x) => x.unwrap_or_default().to_owned(),
            };
            let content = std::fs::read(path).map_err(|e| {
                TelegramError::Other("OSError", crate::fsio::os_error_message(&e, file_path))
            })?;
            let reply_markup = match buttons.filter(|b| py::truthy(b)) {
                Some(b) => Some(
                    format::inline_keyboard(b).map_err(|e| TelegramError::Other("KeyError", e))?,
                ),
                None => None,
            };
            let prepared = prepare_text(Some(&caption), parse_mode, self.md());
            let args = MessageArgs {
                chat_id: &chat_id,
                text: prepared.as_deref(),
                parse_mode: if caption.is_empty() {
                    None
                } else {
                    Some(parse_mode)
                },
                reply_markup: reply_markup.as_ref(),
                message_thread_id: self.topic_for(&chat_id),
                ..MessageArgs::default()
            };
            let api = self.api()?;
            if is_image {
                api.send_media(
                    "sendPhoto",
                    "photo",
                    InputFile::Named(local_name.to_owned(), content),
                    &args,
                )
                .await
            } else {
                api.send_media(
                    "sendDocument",
                    "document",
                    InputFile::Named(send_name.to_owned(), content),
                    &args,
                )
                .await
            }
        }
        .await;
        match result {
            Ok(sent) => Some(Self::sent_result(Some(&sent), &chat_id)),
            Err(err) => {
                tracing::error!(target: "mp_notify", "发送本地附件失败: {err}");
                Some(json!({"success": false}))
            }
        }
    }

    /// `send_medias_msg`：媒体列表（首个有图的媒体作为海报），返回接口原始结果。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_medias_msg(
        &self,
        medias: &[MediaCard],
        userid: Option<&str>,
        title: Option<&str>,
        link: Option<&str>,
        buttons: Option<&Value>,
        original_message_id: Option<i64>,
        original_chat_id: Option<&str>,
        parse_mode: Option<&str>,
    ) -> Option<Value> {
        if !self.configured() {
            return None;
        }
        let chat_id = self.target_chat_id(userid, original_chat_id, false);
        let parse_mode = format::normalize_parse_mode(parse_mode);
        let mut image = String::new();
        let mut caption = format_title(title, parse_mode, self.md()).unwrap_or_default();
        for (i, media) in medias.iter().enumerate() {
            let index = i + 1;
            if image.is_empty() {
                image = media.message_image.clone().unwrap_or_default();
            }
            let media_link = format_link(
                &media.title_year,
                media.detail_link.as_deref().unwrap_or("None"),
                parse_mode,
            );
            let type_text = format!("类型：{}", media.media_type.as_deref().unwrap_or(""));
            let detail = if py::truthy(&media.vote_average) {
                format_italic(
                    &format!("{type_text}，评分：{}", py::py_str(&media.vote_average)),
                    parse_mode,
                )
            } else {
                format_italic(&type_text, parse_mode)
            };
            caption = format!("{caption}\n{index}. {media_link}\n{detail}");
        }
        if let Some(link) = link.filter(|l| !l.is_empty()) {
            caption = format!("{caption}\n{}", format_detail_link(link, parse_mode));
        }
        self.send_list(
            &chat_id,
            &image,
            &caption,
            buttons,
            original_message_id,
            original_chat_id,
            parse_mode,
        )
        .await
    }

    /// `send_torrents_msg`：种子列表。保留 Python 的变量遮蔽：结尾“查看详情”使用最后一个种子的链接。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_torrents_msg(
        &self,
        torrents: &[TorrentCard],
        userid: Option<&str>,
        title: Option<&str>,
        link: Option<&str>,
        buttons: Option<&Value>,
        original_message_id: Option<i64>,
        original_chat_id: Option<&str>,
        parse_mode: Option<&str>,
    ) -> Option<Value> {
        if !self.configured() {
            return None;
        }
        let chat_id = self.target_chat_id(userid, original_chat_id, false);
        let parse_mode = format::normalize_parse_mode(parse_mode);
        let mut caption = format_title(title, parse_mode, self.md()).unwrap_or_default();
        if torrents.is_empty() {
            return Some(json!(false));
        }
        let image = torrents[0]
            .media
            .as_ref()
            .and_then(|m| m.message_image.clone())
            .unwrap_or_default();
        let mut link = link.unwrap_or_default().to_owned();
        for (i, torrent) in torrents.iter().enumerate() {
            let index = i + 1;
            let site = torrent.site_name.clone().unwrap_or_default();
            link = torrent.page_url.clone().unwrap_or_default();
            let raw_title = format!(
                "{} {} {} {}",
                torrent.season_episode,
                torrent.resource_term,
                torrent.video_term,
                torrent.release_group
            );
            let torrent_title = py::strip(&py::collapse_whitespace(&raw_title)).to_owned();
            let site = if parse_mode == PARSE_MODE_HTML {
                format::html_escape(&site)
            } else {
                site
            };
            let title_link = format_link(&torrent_title, &link, parse_mode);
            caption = format!(
                "{caption}\n{index}.【{site}】{title_link} {} {} {}↑",
                py::format_compact_size(&torrent.size),
                torrent.volume_factor,
                py::py_str(&torrent.seeders)
            );
        }
        if !link.is_empty() {
            caption = format!("{caption}\n{}", format_detail_link(&link, parse_mode));
        }
        self.send_list(
            &chat_id,
            &image,
            &caption,
            buttons,
            original_message_id,
            original_chat_id,
            parse_mode,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_list(
        &self,
        chat_id: &str,
        image: &str,
        caption: &str,
        buttons: Option<&Value>,
        original_message_id: Option<i64>,
        original_chat_id: Option<&str>,
        parse_mode: &str,
    ) -> Option<Value> {
        let buttons = buttons.filter(|b| py::truthy(b));
        let reply_markup = match buttons.map(format::inline_keyboard) {
            Some(Ok(markup)) => Some(markup),
            Some(Err(e)) => {
                tracing::error!(target: "mp_notify", "发送消息失败：{e}");
                return Some(json!(false));
            }
            None => None,
        };
        let image_opt = (!image.is_empty()).then_some(image);
        if let (Some(message_id), Some(original)) = (
            original_message_id.filter(|i| *i != 0),
            original_chat_id.filter(|c| !c.is_empty()),
        ) {
            return self
                .edit_message(
                    original, message_id, caption, buttons, image_opt, None, parse_mode,
                )
                .await
                .map(Value::Bool);
        }
        Some(
            self.send_request(
                Some(chat_id),
                image_opt.map(ImageSource::Url),
                caption,
                reply_markup,
                None,
                parse_mode,
                None,
                false,
                0.0,
            )
            .await
            .unwrap_or(Value::Null),
        )
    }

    /// `answer_callback_query`。
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &Value,
        text: Option<&str>,
        show_alert: bool,
    ) -> Option<bool> {
        let api = self.api.as_ref()?;
        match api
            .answer_callback_query(callback_query_id, text, Some(show_alert))
            .await
        {
            Ok(_) => Some(true),
            Err(e) => {
                tracing::error!(target: "mp_notify", "回应回调查询失败：{e}");
                Some(false)
            }
        }
    }

    /// `delete_msg`：429 时标记冷却并在预算内重试。
    pub async fn delete_msg(
        &self,
        message_id: i64,
        chat_id: Option<&Value>,
        wait_for_rate_limit: bool,
    ) -> Option<bool> {
        if !self.configured() {
            return None;
        }
        let target = chat_id
            .filter(|c| py::truthy(c))
            .cloned()
            .unwrap_or_else(|| json!(self.chat_id.clone().unwrap_or_default()));
        let target_key = value_str(&target);
        let mut retries = if wait_for_rate_limit {
            RATE_LIMIT_MAX_RETRIES
        } else {
            0
        };
        let mut budget = if wait_for_rate_limit {
            RATE_LIMIT_MAX_WAIT_SECONDS
        } else {
            0.0
        };
        loop {
            let (allowed, rest) = self.wait_for_rate_limit(&target_key, "删除", budget).await;
            budget = rest;
            if !allowed {
                return Some(false);
            }
            let result = match self.api() {
                Ok(api) => api.delete_message(&target, message_id).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(true) => return Some(true),
                Ok(false) => {
                    tracing::error!(target: "mp_notify", "删除Telegram消息失败: chat_id={target_key}, message_id={message_id}");
                    return Some(false);
                }
                Err(e) if e.is_rate_limit() => {
                    self.mark_rate_limit(&target_key, &e, "删除");
                    if retries > 0 {
                        retries -= 1;
                        continue;
                    }
                    return Some(false);
                }
                Err(e) => {
                    tracing::error!(target: "mp_notify", "删除Telegram消息异常: {e}");
                    return Some(false);
                }
            }
        }
    }

    /// 机器人编号（Token 中冒号之前的公开部分）；没有 Token 时为 `None`。
    #[must_use]
    pub fn bot_id(&self) -> Option<&str> {
        self.token.as_deref()?.split(':').next()
    }

    /// 拉取一批更新；没有 Token 时为 `None`。
    pub async fn poll_updates(
        &self,
        offset: Option<i64>,
        timeout: u64,
    ) -> Option<Result<Vec<Value>, TelegramError>> {
        let api = self.api.as_ref()?;
        Some(match api.get_updates(offset, timeout).await {
            Ok(Value::Array(updates)) => Ok(updates),
            Ok(_) => Ok(Vec::new()),
            Err(error) => Err(error),
        })
    }

    /// `register_commands`：先删除再设置（命令名去掉开头的 `/`）。
    pub async fn register_commands(&self, commands: &JsonMap) -> Result<(), TelegramError> {
        let Some(api) = self.api.as_ref() else {
            return Ok(());
        };
        if commands.is_empty() {
            return Ok(());
        }
        api.delete_my_commands().await?;
        let list: Vec<Value> = commands
            .iter()
            .map(|(cmd, desc)| {
                let command: String = cmd.chars().skip(1).collect();
                json!({"command": command, "description": py::py_str(py::get(desc, "description").unwrap_or(&Value::Null))})
            })
            .collect();
        api.set_my_commands(Value::Array(list)).await?;
        Ok(())
    }

    /// `delete_commands`。
    pub async fn delete_commands(&self) -> Result<(), TelegramError> {
        if let Some(api) = self.api.as_ref() {
            api.delete_my_commands().await?;
        }
        Ok(())
    }

    /// `download_file`：`getFile` 后从文件地址下载。
    pub async fn download_file(&self, file_id: &str) -> Option<Vec<u8>> {
        let api = self.api.as_ref()?;
        let file = match api.get_file(file_id).await {
            Ok(file) => file,
            Err(e) => {
                tracing::error!(target: "mp_notify", "下载Telegram文件失败: {e}");
                return None;
            }
        };
        let Some(file_path) = py::get(&file, "file_path")
            .filter(|v| py::truthy(v))
            .map(value_str)
        else {
            tracing::warn!(target: "mp_notify", "Telegram文件信息缺少下载路径: file_id={file_id}");
            return None;
        };
        let transport = Transport {
            proxy: api.proxy().map(str::to_owned),
            trust_env: self.env.trust_env,
            verify: Verify::Disabled,
        };
        let response = http::send(
            &transport,
            Method::GET,
            &api.file_url(&file_path),
            vec![(
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded; charset=UTF-8".to_owned(),
            )],
            Payload::None,
            Duration::from_secs(30),
        )
        .await
        .ok();
        if let Some(response) = response.filter(|r| http::ok(r) && !r.bytes().is_empty()) {
            return Some(response.into_bytes());
        }
        tracing::warn!(
            target: "mp_notify",
            "Telegram文件下载失败: file_id={file_id}, file_path={file_path}, proxy_enabled={}",
            if api.proxy().is_some() { "True" } else { "False" }
        );
        None
    }

    // ---------------------------------------------------------------- 更新处理

    /// `_handle_update`：回调转交 `_handle_callback_query`；消息先处理 `/start`、`/help`，
    /// 记录用户会话映射，再按群聊规则决定是否转发。
    pub async fn handle_update(&self, update: &Value) -> Result<(), TelegramError> {
        self.handle_update_with(update, self.deps.forwarder.as_deref())
            .await
    }

    /// 同 [`Self::handle_update`]，由调用方给出转发目标。
    pub async fn handle_update_with(
        &self,
        update: &Value,
        forwarder: Option<&dyn MessageForwarder>,
    ) -> Result<(), TelegramError> {
        if let Some(call) = update.get("callback_query") {
            return self.handle_callback_query(call, forwarder).await;
        }
        let Some(message) = update.get("message").filter(|m| py::truthy(m)) else {
            return Ok(());
        };
        if !FORWARDED_CONTENT_TYPES
            .iter()
            .any(|k| message.get(*k).is_some())
        {
            return Ok(());
        }
        if self.reply_welcome_if_needed(message).await? {
            return Ok(());
        }
        let sender = py::or_dict(message.get("from"))
            .map_err(|e| TelegramError::Other("AttributeError", e))?;
        let chat_id = message
            .get("chat")
            .and_then(|c| c.get("id"))
            .ok_or_else(|| TelegramError::Other("KeyError", "'chat'".to_owned()))?;
        self.update_user_chat_mapping(sender.and_then(|s| s.get("id")), Some(chat_id));
        if self.should_process_message(message)
            && !forwarder.is_some_and(|f| f.forward(message.clone()))
        {
            tracing::warn!(target: "mp_notify", "Telegram消息转发失败");
        }
        Ok(())
    }

    async fn reply_welcome_if_needed(&self, message: &Value) -> Result<bool, TelegramError> {
        let text = message.get("text").and_then(Value::as_str).unwrap_or("");
        if !text.starts_with('/') {
            return Ok(false);
        }
        let first = text
            .split(py::is_py_space)
            .find(|s| !s.is_empty())
            .unwrap_or("");
        let command = first.chars().skip(1).collect::<String>();
        let command = command.split('@').next().unwrap_or("");
        if command != "start" && command != "help" {
            return Ok(false);
        }
        let chat_id = message
            .get("chat")
            .and_then(|c| c.get("id"))
            .map(value_str)
            .ok_or_else(|| TelegramError::Other("KeyError", "'chat'".to_owned()))?;
        let message_id = message.get("message_id").cloned();
        self.api()?
            .send_message(&MessageArgs {
                chat_id: &chat_id,
                text: Some("温馨提示：直接发送名称或`订阅`+名称，搜索或订阅电影、电视剧"),
                parse_mode: None,
                reply_to_message_id: message_id.as_ref(),
                ..MessageArgs::default()
            })
            .await?;
        Ok(true)
    }

    async fn handle_callback_query(
        &self,
        call: &Value,
        forwarder: Option<&dyn MessageForwarder>,
    ) -> Result<(), TelegramError> {
        let attempt: Result<(), TelegramError> = async {
            let key_error = |k: &str| TelegramError::Other("KeyError", format!("'{k}'"));
            let message = call.get("message").ok_or_else(|| key_error("message"))?;
            let chat_id = message
                .get("chat")
                .ok_or_else(|| key_error("chat"))?
                .get("id")
                .ok_or_else(|| key_error("id"))?;
            let from = call.get("from").ok_or_else(|| key_error("from"))?;
            self.update_user_chat_mapping(Some(from.get("id").ok_or_else(|| key_error("id"))?), Some(chat_id));
            let id = call.get("id").ok_or_else(|| key_error("id"))?;
            let payload = json!({"callback_query": {
                "id": id,
                "from": from,
                "message": {"message_id": message.get("message_id").ok_or_else(|| key_error("message_id"))?, "chat": {"id": chat_id}},
                "data": call.get("data").cloned().unwrap_or(Value::Null),
            }});
            self.api()?.answer_callback_query(id, None, None).await?;
            if !forwarder.is_some_and(|f| f.forward(payload)) {
                tracing::warn!(target: "mp_notify", "Telegram按钮回调转发失败");
            }
            Ok(())
        }
        .await;
        if let Err(err) = attempt {
            tracing::error!(target: "mp_notify", "处理按钮回调失败：{err}");
            let id = call
                .get("id")
                .ok_or_else(|| TelegramError::Other("KeyError", "'id'".to_owned()))?;
            self.api()?
                .answer_callback_query(id, Some("处理失败，请重试"), None)
                .await?;
        }
        Ok(())
    }

    /// `_should_process_message`：私聊、命令、提及机器人（文本或 mention 实体）的群聊消息需要处理。
    #[must_use]
    pub fn should_process_message(&self, message: &Value) -> bool {
        let chat_type = message
            .get("chat")
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str);
        if chat_type == Some("private") {
            return true;
        }
        let text = py::or_chain(&[message.get("text"), message.get("caption")]);
        let text = text.as_str().unwrap_or("");
        if text.starts_with('/') {
            return true;
        }
        if matches!(chat_type, Some("group" | "supergroup")) {
            let Some(username) = self.bot_username.get().map(String::as_str) else {
                return true;
            };
            let mention = format!("@{username}");
            if text.contains(&mention) {
                return true;
            }
            let entities = if message.get("text").is_some_and(|t| !t.is_null()) {
                message.get("entities")
            } else {
                message.get("caption_entities")
            };
            let utf16: Vec<u16> = text.encode_utf16().collect();
            for entity in entities
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
            {
                if entity.get("type").and_then(Value::as_str) != Some("mention") {
                    continue;
                }
                let field = |k: &str| {
                    entity
                        .get(k)
                        .and_then(Value::as_u64)
                        .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
                };
                let (offset, length) = (field("offset"), field("length"));
                let start = offset.min(utf16.len());
                let end = offset.saturating_add(length).min(utf16.len());
                if String::from_utf16_lossy(&utf16[start..end]) == mention {
                    return true;
                }
            }
            return false;
        }
        true
    }
}

/// `Path(name).suffix`。
fn path_suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[i..],
        _ => "",
    }
}
