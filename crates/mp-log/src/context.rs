//! 日志上下文：关联 ID、插件、插件实例与资源日志作用域，都通过 tracing span 字段传递。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use tracing::field::{Field, Visit};
use tracing_subscriber::Registry;
use tracing_subscriber::registry::LookupSpan;

use crate::level::DEBUG;

/// span 字段：请求关联 ID（Python `correlation_id`，日志中缺省为 `-`）。
pub const FIELD_CORRELATION_ID: &str = "correlation_id";
/// span 或事件字段：插件名，日志写入 `plugins/<插件>.log`。
pub const FIELD_PLUGIN: &str = "plugin";
/// span 字段：插件实例 ID，用于实例日志等级覆盖（Python `bind_plugin_instance`）。
pub const FIELD_PLUGIN_INSTANCE: &str = "plugin_instance";
/// 事件字段：调用来源（Python 日志里 `调用文件名 - 消息` 的前半段），缺省由源文件名推导。
pub const FIELD_MODULE: &str = "module";
/// 事件字段：为真时只写入资源日志（Python `scoped_info`）。
pub const FIELD_SCOPE_ONLY: &str = "scope_only";
/// 事件字段：为真时把 ERROR 事件记为 CRITICAL（见 [`critical!`](crate::critical)）。
pub const FIELD_CRITICAL: &str = "critical";

const SCOPE_CATEGORY: &str = "log_scope.category";
const SCOPE_RESOURCE_ID: &str = "log_scope.resource_id";
const SCOPE_OPERATION_ID: &str = "log_scope.operation_id";
const SCOPE_SOURCE: &str = "log_scope.source";

/// 一轮资源日志内允许的 DEBUG 详情条数（Python `_SCOPED_LOG_DETAIL_LIMIT`）。
pub const SCOPED_LOG_DETAIL_LIMIT: u32 = 300;
/// 同一条 DEBUG 消息在一轮内最多保留的次数。
const SCOPED_LOG_REPEAT_LIMIT: u32 = 3;

#[derive(Debug, Default)]
struct Counters {
    details: u32,
    suppressed: u64,
    repetitions: HashMap<String, u32>,
}

/// 资源日志作用域（Python `LogScope`）：路由到 `<category>/<resource_id>.log` 并限制本轮 DEBUG 详情。
#[derive(Debug)]
pub struct LogScope {
    /// 资源类别（日志子目录名）
    pub category: String,
    /// 资源 ID
    pub resource_id: u64,
    /// 本轮操作标识
    pub operation_id: String,
    /// 触发来源
    pub source: String,
    counters: Mutex<Counters>,
}

impl LogScope {
    /// 是否接收这条消息：高于 DEBUG 的直接放行；DEBUG 超过本轮限额或同一消息已有 3 次时抑制。
    pub fn accept(&self, level: u8, message: &str) -> bool {
        if level > DEBUG {
            return true;
        }
        let mut counters = self.counters.lock().unwrap_or_else(PoisonError::into_inner);
        let count = counters.repetitions.get(message).copied().unwrap_or(0);
        if counters.details >= SCOPED_LOG_DETAIL_LIMIT || count >= SCOPED_LOG_REPEAT_LIMIT {
            counters.suppressed += 1;
            return false;
        }
        counters.repetitions.insert(message.to_owned(), count + 1);
        counters.details += 1;
        true
    }

    /// 已被抑制的 DEBUG 条数。
    #[must_use]
    pub fn suppressed(&self) -> u64 {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .suppressed
    }

    fn same_resource(&self, other: &PartialScope) -> bool {
        other.category.as_deref() == Some(self.category.as_str())
            && other.resource_id == Some(self.resource_id)
    }
}

/// 资源日志标识无效。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeError;

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("日志资源标识无效")
    }
}

impl std::error::Error for ScopeError {}

/// 创建资源日志作用域 span（Python `bind_log_scope`），进入后其中的日志额外写入
/// `<category>/<resource_id>.log`。`category` 必须是小写 ASCII 字母，`resource_id` 必须为正。
/// 同一资源嵌套时沿用外层的轮次、来源与计数。
pub fn log_scope(
    category: &str,
    resource_id: i64,
    operation_id: &str,
    source: &str,
) -> Result<tracing::Span, ScopeError> {
    if category.is_empty() || !category.bytes().all(|b| b.is_ascii_lowercase()) || resource_id <= 0
    {
        return Err(ScopeError);
    }
    Ok(tracing::info_span!(
        target: "mp_log",
        "log_scope",
        log_scope.category = category,
        log_scope.resource_id = resource_id,
        log_scope.operation_id = operation_id,
        log_scope.source = source,
    ))
}

#[derive(Debug, Default)]
struct PartialScope {
    category: Option<String>,
    resource_id: Option<u64>,
    operation_id: Option<String>,
    source: Option<String>,
}

/// 保存在 span 扩展里的上下文字段。
#[derive(Debug, Default)]
pub(crate) struct SpanContext {
    pub correlation_id: Option<String>,
    pub plugin: Option<String>,
    pub plugin_instance: Option<String>,
    pub scope: Option<Arc<LogScope>>,
    partial: PartialScope,
}

impl SpanContext {
    pub(crate) fn is_empty(&self) -> bool {
        self.correlation_id.is_none()
            && self.plugin.is_none()
            && self.plugin_instance.is_none()
            && self.scope.is_none()
            && self.partial.category.is_none()
    }

    /// 字段齐全时生成作用域；`outer` 为外层最近的作用域，同一资源时直接沿用。
    pub(crate) fn finish_scope(&mut self, outer: Option<&Arc<LogScope>>) {
        if self.scope.is_some() {
            return;
        }
        let partial = &self.partial;
        let (Some(category), Some(resource_id)) = (&partial.category, partial.resource_id) else {
            return;
        };
        if let Some(outer) = outer.filter(|o| o.same_resource(partial)) {
            self.scope = Some(outer.clone());
            return;
        }
        self.scope = Some(Arc::new(LogScope {
            category: category.clone(),
            resource_id,
            operation_id: partial.operation_id.clone().unwrap_or_default(),
            source: partial.source.clone().unwrap_or_default(),
            counters: Mutex::new(Counters::default()),
        }));
    }
}

impl Visit for SpanContext {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let value = Some(value.to_owned());
        match field.name() {
            FIELD_CORRELATION_ID => self.correlation_id = value,
            FIELD_PLUGIN => self.plugin = value,
            FIELD_PLUGIN_INSTANCE => self.plugin_instance = value,
            SCOPE_CATEGORY => self.partial.category = value,
            SCOPE_OPERATION_ID => self.partial.operation_id = value,
            SCOPE_SOURCE => self.partial.source = value,
            SCOPE_RESOURCE_ID => {
                self.partial.resource_id = value.and_then(|v| v.parse().ok());
            }
            _ => {}
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == SCOPE_RESOURCE_ID {
            self.partial.resource_id = u64::try_from(value).ok();
        } else {
            self.record_str(field, &value.to_string());
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == SCOPE_RESOURCE_ID {
            self.partial.resource_id = Some(value);
        } else {
            self.record_str(field, &value.to_string());
        }
    }
}

/// 在当前 span 链上由内到外查找第一个有值的上下文字段。
fn find_context<T>(pick: impl Fn(&SpanContext) -> Option<T>) -> Option<T> {
    let span = tracing::Span::current();
    let id = span.id()?;
    tracing::dispatcher::get_default(|dispatch| {
        let registry = dispatch.downcast_ref::<Registry>()?;
        let span = registry.span(&id)?;
        span.scope()
            .find_map(|s| s.extensions().get::<SpanContext>().and_then(&pick))
    })
}

/// 当前 span 链上最近的关联 ID（HTTP 客户端用它填 `X-Request-ID`）。
/// 未安装本 crate 的日志层或不在任何带 `correlation_id` 的 span 内时为 `None`。
#[must_use]
pub fn current_correlation_id() -> Option<String> {
    find_context(|context| context.correlation_id.clone())
}

/// 当前所在的资源日志作用域；没有时为 `None`（条件同 [`current_correlation_id`]）。
#[must_use]
pub fn current_log_scope() -> Option<Arc<LogScope>> {
    find_context(|context| context.scope.clone())
}
