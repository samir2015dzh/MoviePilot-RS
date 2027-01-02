//! 区分“查过了，没有这部片”与“数据源没连上”。
//!
//! 识别链把网络失败和未命中都归为没有结果（与 Python 一致）。需要区分的调用方把识别放进 [`watch`]，期间本任务向
//! TMDB、豆瓣发出的请求只要有一次没连上（或对方报告限流、故障），第二个返回值就为真。

use std::sync::atomic::{AtomicBool, Ordering};

tokio::task_local! {
    static OFFLINE: AtomicBool;
}

/// 执行 `future`，并返回期间是否有数据源请求没有得到正常响应。
pub async fn watch<F: Future>(future: F) -> (F::Output, bool) {
    OFFLINE
        .scope(AtomicBool::new(false), async {
            let output = future.await;
            (output, OFFLINE.with(|flag| flag.load(Ordering::Relaxed)))
        })
        .await
}

/// 记录一次没有得到正常响应的请求；不在 [`watch`] 内时不做任何事。
pub fn note() {
    let _ = OFFLINE.try_with(|flag| flag.store(true, Ordering::Relaxed));
}

/// 按响应状态记录：限流与服务端故障不能当作“没有结果”。
pub(crate) fn note_status(status: u16) {
    if status == 429 || status >= 500 {
        note();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_failures_inside_the_scope_count() {
        note();
        assert_eq!(watch(async { 1 }).await, (1, false));
        assert_eq!(watch(async { note_status(404) }).await, ((), false));
        assert_eq!(watch(async { note_status(429) }).await, ((), true));
        assert_eq!(watch(async { note_status(503) }).await, ((), true));
        // 互不影响。
        assert!(!watch(async {}).await.1);
    }
}
