//! 网页实时消息（Python `MessageHelper`）：系统与插件消息经 `GET /system/message` 推送给已登录的页面。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_media::text::py_str;
use mp_notify::py;
use mp_runtime::clock::Clock;
use serde_json::{Value, json};

/// 队列上限；已满时丢弃最旧的一条。
const QUEUE_SIZE: usize = 100;
/// 去重记录的数量上限。
const RECENT_SIZE: usize = 500;
/// 去重记录的有效期（秒）。
const RECENT_SECONDS: i64 = 60;

/// 消息来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 系统。
    System,
    /// 插件。
    Plugin,
}

/// 严重级别，决定网页上的图标与颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// 一般。
    Info,
    /// 成功。
    Success,
    /// 警告。
    Warning,
    /// 错误。
    Error,
}

impl Level {
    /// Python 中的取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// 一条实时消息（`MessageHelper.put` 的参数）。
#[derive(Debug, Clone, PartialEq)]
pub struct SystemMessage {
    /// 内容；一般为文本，也可以是任意 JSON。
    pub message: Value,
    /// 来源。
    pub role: Role,
    /// 标题。
    pub title: Option<String>,
    /// 附加数据。
    pub note: Value,
    /// 业务类型。
    pub mtype: Option<String>,
    /// 严重级别。
    pub level: Option<Level>,
}

impl SystemMessage {
    /// 系统消息。
    #[must_use]
    pub fn system(title: &str, message: &str, level: Level) -> Self {
        Self {
            message: message.into(),
            role: Role::System,
            title: Some(title.to_owned()),
            note: Value::Null,
            mtype: None,
            level: Some(level),
        }
    }

    /// 没有级别的插件通道消息（`put(message, title=...)` 的默认来源）。
    #[must_use]
    pub fn plugin(title: &str, message: &str) -> Self {
        Self {
            role: Role::Plugin,
            level: None,
            ..Self::system(title, message, Level::Info)
        }
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<String>,
    recent: VecDeque<(Timestamp, String)>,
}

/// 实时消息队列；克隆共享同一队列。
#[derive(Clone)]
pub struct SystemMessages {
    clock: Arc<dyn Clock>,
    tz: TimeZone,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for SystemMessages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemMessages").finish_non_exhaustive()
    }
}

impl SystemMessages {
    /// 空队列。
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, tz: TimeZone) -> Self {
        Self {
            clock,
            tz,
            state: Arc::default(),
        }
    }

    /// 放入一条消息；一分钟内内容相同的只保留第一条。
    pub fn put(&self, message: SystemMessage) {
        let instant = self.clock.now();
        let now = instant.to_zoned_datetime(self.tz.clone());
        let mut title = message.title;
        let role = match message.role {
            Role::System => "system",
            Role::Plugin => {
                title = title
                    .filter(|title| !title.is_empty())
                    .or_else(|| Some("插件通知".into()));
                "plugin"
            }
        };
        let note = if py::truthy(&message.note) {
            message.note.clone()
        } else {
            json!({})
        };
        let key = json!([
            role,
            title.as_deref().unwrap_or_default(),
            py_str(&message.message),
            note,
            now.strftime("%Y-%m-%d %H:%M").to_string(),
        ])
        .to_string();
        let payload = json!({
            "type": role,
            "title": title,
            "text": message.message,
            "date": now.strftime("%Y-%m-%d %H:%M:%S").to_string(),
            "note": message.note,
            "mtype": message.mtype,
            "level": message.level.map(Level::as_str),
        });
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let ttl = SignedDuration::from_secs(RECENT_SECONDS);
        state
            .recent
            .retain(|(time, _)| instant.duration_since(*time) < ttl);
        if state.recent.iter().any(|(_, seen)| *seen == key) {
            return;
        }
        if state.recent.len() >= RECENT_SIZE {
            state.recent.pop_front();
        }
        state.recent.push_back((instant, key));
        if state.queue.len() >= QUEUE_SIZE {
            state.queue.pop_front();
            tracing::debug!("实时消息队列已满，丢弃最旧的一条消息");
        }
        state.queue.push_back(py::dumps(&payload, true));
    }

    /// 按次序取出当前积压的全部消息。
    #[must_use]
    pub fn drain(&self) -> Vec<String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.queue.drain(..).collect()
    }

    /// 清空未推送的消息与去重记录。
    pub fn close(&self) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = State::default();
    }
}
