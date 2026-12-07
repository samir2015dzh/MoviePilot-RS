//! 日志等级：全局等级（`DEBUG`/`LOG_LEVEL`）与插件实例等级覆盖。

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};

use jiff::Timestamp;
use mp_config::py_strip;

/// `logging.DEBUG`
pub const DEBUG: u8 = 10;
/// `logging.INFO`
pub const INFO: u8 = 20;
/// `logging.WARNING`
pub const WARNING: u8 = 30;
/// `logging.ERROR`
pub const ERROR: u8 = 40;
/// `logging.CRITICAL`
pub const CRITICAL: u8 = 50;

/// 插件实例等级覆盖允许的取值（Python `LOG_LEVELS`）。
pub const LOG_LEVELS: [&str; 5] = ["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];

/// 等级数值对应的名称（`logging.getLevelName`）。
#[must_use]
pub fn level_name(level: u8) -> Cow<'static, str> {
    match level {
        0 => Cow::Borrowed("NOTSET"),
        DEBUG => Cow::Borrowed("DEBUG"),
        INFO => Cow::Borrowed("INFO"),
        WARNING => Cow::Borrowed("WARNING"),
        ERROR => Cow::Borrowed("ERROR"),
        CRITICAL => Cow::Borrowed("CRITICAL"),
        other => Cow::Owned(format!("Level {other}")),
    }
}

/// 全局日志等级（Python `_current_global_log_level`）：`DEBUG` 为真时是 DEBUG，否则按
/// `getattr(logging, LOG_LEVEL.upper(), logging.INFO)`，不认识的名称（含首尾空白）回落 INFO。
#[must_use]
pub fn global_level(debug: bool, log_level: &str) -> u8 {
    if debug {
        return DEBUG;
    }
    match log_level.to_uppercase().as_str() {
        "CRITICAL" | "FATAL" => CRITICAL,
        "ERROR" => ERROR,
        "WARNING" | "WARN" => WARNING,
        "DEBUG" => DEBUG,
        "NOTSET" => 0,
        _ => INFO,
    }
}

/// 展示用的全局等级名（Python `get_effective_plugin_instance_log_level` 的回落值）：
/// `DEBUG` 为真时是 `"DEBUG"`，否则是 `LOG_LEVEL` 的大写原文（不校验、不去空白）。
#[must_use]
pub fn global_level_name(debug: bool, log_level: &str) -> String {
    if debug {
        "DEBUG".to_owned()
    } else {
        log_level.to_uppercase()
    }
}

/// 不支持的插件实例日志等级。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelError(pub String);

impl fmt::Display for LevelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "不支持的日志等级：{}", self.0)
    }
}

impl std::error::Error for LevelError {}

/// 解析插件实例覆盖等级：去首尾空白后转大写，必须是 [`LOG_LEVELS`] 之一。
pub fn parse_plugin_level(level: &str) -> Result<(u8, &'static str), LevelError> {
    let normalized = py_strip(level).to_uppercase();
    LOG_LEVELS
        .iter()
        .zip([DEBUG, INFO, WARNING, ERROR, CRITICAL])
        .find(|(name, _)| **name == normalized)
        .map(|(name, value)| (value, *name))
        .ok_or_else(|| LevelError(level.to_owned()))
}

#[derive(Debug, Clone)]
struct Override {
    level: u8,
    name: &'static str,
    expires_at: Option<Timestamp>,
}

/// 运行期等级状态：全局等级与插件实例覆盖缓存（过期在读取时惰性清理）。
#[derive(Debug)]
pub(crate) struct Levels {
    global: AtomicU8,
    source: RwLock<(bool, String)>,
    overrides: Mutex<HashMap<String, Override>>,
}

impl Levels {
    pub(crate) fn new() -> Self {
        Self {
            global: AtomicU8::new(INFO),
            source: RwLock::new((false, "INFO".to_owned())),
            overrides: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn set_global(&self, debug: bool, log_level: &str) {
        *self.source.write().unwrap_or_else(PoisonError::into_inner) =
            (debug, log_level.to_owned());
        self.global
            .store(global_level(debug, log_level), Ordering::Relaxed);
    }

    pub(crate) fn global(&self) -> u8 {
        self.global.load(Ordering::Relaxed)
    }

    pub(crate) fn global_name(&self) -> String {
        let source = self.source.read().unwrap_or_else(PoisonError::into_inner);
        global_level_name(source.0, &source.1)
    }

    pub(crate) fn set_override(
        &self,
        instance_id: &str,
        level: &str,
        expires_at: Option<Timestamp>,
    ) -> Result<(), LevelError> {
        let (value, name) = parse_plugin_level(level)?;
        self.lock().insert(
            instance_id.to_owned(),
            Override {
                level: value,
                name,
                expires_at,
            },
        );
        Ok(())
    }

    pub(crate) fn clear_override(&self, instance_id: &str) {
        self.lock().remove(instance_id);
    }

    fn live(&self, instance_id: &str, now: Timestamp) -> Option<Override> {
        let mut overrides = self.lock();
        let entry = overrides.get(instance_id)?;
        if entry.expires_at.is_some_and(|at| at <= now) {
            overrides.remove(instance_id);
            return None;
        }
        Some(entry.clone())
    }

    pub(crate) fn get_override(
        &self,
        instance_id: &str,
        now: Timestamp,
    ) -> Option<(&'static str, Option<Timestamp>)> {
        self.live(instance_id, now).map(|o| (o.name, o.expires_at))
    }

    pub(crate) fn instance_level(&self, instance_id: &str, now: Timestamp) -> u8 {
        self.live(instance_id, now)
            .map_or_else(|| self.global(), |o| o.level)
    }

    pub(crate) fn instance_level_name(&self, instance_id: &str, now: Timestamp) -> String {
        self.live(instance_id, now)
            .map_or_else(|| self.global_name(), |o| o.name.to_owned())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Override>> {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
