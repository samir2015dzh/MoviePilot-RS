//! 单个订阅的日志作用域（Python `app/application/subscription/observability.py` 的 `subscription_log_scope`）。

use std::future::Future;

use tracing::{Instrument as _, Span};

use crate::activity::new_hex;

/// 订阅日志的类别，也是日志目录名。
pub const LOG_CATEGORY: &str = "subscriptions";

/// 把 `work` 期间的日志归集到该订阅的日志文件 `LOG_PATH/subscriptions/<ID>.log`，结束时补一条被限流省略的
/// 诊断条数。
///
/// `source` 为触发来源；`operation_id` 为空时生成新的轮次标识。同一订阅嵌套时沿用外层轮次，由外层汇总。
/// `work` 出错、恐慌或被丢弃时同样汇总。
pub async fn subscription_log_scope<F: Future>(
    subscription_id: i64,
    source: &str,
    operation_id: Option<&str>,
    work: F,
) -> F::Output {
    let identity = operation_id
        .filter(|id| !id.is_empty())
        .map_or_else(new_hex, str::to_owned);
    let span = mp_log::log_scope(LOG_CATEGORY, subscription_id, &identity, source)
        .unwrap_or_else(|_| Span::none());
    let _summary = SuppressionSummary {
        span: span.clone(),
        identity,
    };
    work.instrument(span).await
}

/// 离开作用域时输出省略的条数。
struct SuppressionSummary {
    span: Span,
    identity: String,
}

impl Drop for SuppressionSummary {
    fn drop(&mut self) {
        self.span.in_scope(|| {
            let suppressed = mp_log::current_log_scope()
                .filter(|scope| scope.operation_id == self.identity)
                .map_or(0, |scope| scope.suppressed());
            if suppressed > 0 {
                tracing::info!(
                    scope_only = true,
                    "本轮合并或省略重复诊断详情 {suppressed} 条"
                );
            }
        });
    }
}
