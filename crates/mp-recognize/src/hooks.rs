//! 识别链的扩展点：插件链式事件、模块异常与共享命中计数。
//!
//! - [`RecognitionHooks`] 对应 Python 识别链用到的 `eventmanager`（`check` 与 `async_send_event`）
//!   和模块调度器的 `system_error_handler`。插件系统尚未移植，默认实现 [`NoHooks`] 没有任何处理器；
//!   以后的插件宿主、外部模型辅助识别（识别失败时入队并回调）都从这里接入。
//! - [`ShareHitCounter`] 对应 `SystemConfigOper.increment(SystemConfigKey.MediaRecognizeShareCount)`，
//!   生产实现 [`PgShareHitCounter`] 写 `systemconfig` 表。

use std::future::Future;
use std::pin::Pin;

use serde_json::{Map, Value};
use sqlx::{PgPool, Row};

use crate::error::ModuleFailure;
use crate::media_info::MediaInfo;

/// 装箱的 `Send` future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 识别链广播的链式事件（Python `ChainEventType`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChainEvent {
    /// 名称辅助识别（`name.recognize`）：载荷 `{"title"}`，处理器返回 `name`、`year`、`season`、`episode`
    NameRecognize,
    /// 媒体识别补充（`media.recognize`）：载荷 `{"title", "year", "season", "type", "media_source", "media_id"}`，
    /// 处理器在 `mediainfo` 中返回带来源身份的媒体信息字典
    MediaRecognize,
}

impl ChainEvent {
    /// 事件取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NameRecognize => "name.recognize",
            Self::MediaRecognize => "media.recognize",
        }
    }
}

/// 识别链的扩展点。
pub trait RecognitionHooks: Send + Sync {
    /// 是否有处理器（`eventmanager.check`）。
    fn check(&self, event: ChainEvent) -> bool;

    /// 发送链式事件（`eventmanager.async_send_event`），返回处理后的事件数据（载荷加上处理器写入的键）；
    /// 没有处理器响应时为 `None`。
    fn send(
        &self,
        event: ChainEvent,
        data: Map<String, Value>,
    ) -> BoxFuture<'_, Option<Map<String, Value>>>;

    /// 识别模块抛出异常（调度器隔离后继续下一个模块）；默认只记日志。
    fn module_error(&self, failure: &ModuleFailure) {
        tracing::error!(
            "模块 {} 执行 {} 出错：{}",
            failure.module,
            failure.method,
            failure.error
        );
    }
}

/// 完整识别结果的分类收口（Python `classification_service.async_finalize`）：识别链在
/// `recognize_media` 与 `recognize_by_meta` 得到结果后交给它复制并写入分类结果。
pub trait MediaFinalizer: Send + Sync {
    /// 返回写入分类结果后的媒体信息。
    fn finalize(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo>;
}

/// 没有任何插件处理器。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl RecognitionHooks for NoHooks {
    fn check(&self, _event: ChainEvent) -> bool {
        false
    }

    fn send(
        &self,
        _event: ChainEvent,
        _data: Map<String, Value>,
    ) -> BoxFuture<'_, Option<Map<String, Value>>> {
        Box::pin(async { None })
    }
}

/// 共享识别命中计数。
pub trait ShareHitCounter: Send + Sync {
    /// 原子递增并返回新值；失败时返回错误描述（识别链只记日志）。
    fn increment(&self) -> BoxFuture<'_, Result<i64, String>>;
}

/// 系统配置键 `MediaRecognizeShareCount`。
pub const SHARE_COUNT_KEY: &str = "MediaRecognizeShareCount";

/// 写 `systemconfig` 表的共享命中计数（在一个事务内锁定配置行后递增，没有该行时插入）。
///
/// 现值按 Python `int(value or 0)` 解释：空值为 0，整数、布尔、截断后的浮点与十进制字符串取其整数，
/// 其他值报错（不改动）。
#[derive(Debug, Clone)]
pub struct PgShareHitCounter {
    pool: PgPool,
}

impl PgShareHitCounter {
    /// 由连接池构造。
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn increment_inner(&self) -> Result<i64, String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        let row = sqlx::query(
            "SELECT id, value::text AS value FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1 FOR UPDATE",
        )
        .bind(SHARE_COUNT_KEY)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let (id, current) = match &row {
            Some(row) => {
                let id: i32 = row.try_get("id").map_err(|e| e.to_string())?;
                let text: Option<String> = row.try_get("value").map_err(|e| e.to_string())?;
                (Some(id), text)
            }
            None => (None, None),
        };
        let current: Value = match current {
            Some(text) => serde_json::from_str(&text).map_err(|e| e.to_string())?,
            None => Value::Null,
        };
        let value = config_int(&current)? + 1;
        let text = value.to_string();
        match id {
            Some(id) => {
                sqlx::query("UPDATE systemconfig SET value = CAST($2 AS json) WHERE id = $1")
                    .bind(id)
                    .bind(&text)
                    .execute(&mut *tx)
                    .await
            }
            None => {
                sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                    .bind(SHARE_COUNT_KEY)
                    .bind(&text)
                    .execute(&mut *tx)
                    .await
            }
        }
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(value)
    }
}

/// `int(value or 0)`。
fn config_int(value: &Value) -> Result<i64, String> {
    if !mp_media::text::truthy(Some(value)) {
        return Ok(0);
    }
    let parsed = match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            n.as_f64().map(|f| f.trunc() as i64)
        }),
        Value::String(s) => mp_media::text::parse_py_int(mp_config::py_strip(s)),
        _ => None,
    };
    parsed.ok_or_else(|| format!("无法把 {} 转换为整数", mp_media::text::py_repr(value)))
}

impl ShareHitCounter for PgShareHitCounter {
    fn increment(&self) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(self.increment_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ints() {
        assert_eq!(config_int(&json!(null)), Ok(0));
        assert_eq!(config_int(&json!("")), Ok(0));
        assert_eq!(config_int(&json!(" 7 ")), Ok(7));
        assert_eq!(config_int(&json!(3.9)), Ok(3));
        assert!(config_int(&json!([1])).is_err());
        assert_eq!(ChainEvent::MediaRecognize.as_str(), "media.recognize");
    }
}
