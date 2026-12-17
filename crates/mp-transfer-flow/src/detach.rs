//! 在独立阻塞线程上驱动整理执行的 future。
//!
//! #47 的执行器（`TaskExecutor`）内部大量使用借用参数的异步闭包，当前编译器无法为这类 future
//! 证明“对任意生命周期都是 `Send`”，因此不能直接交给 `tokio::spawn` 或 axum 处理器。这里把 future
//! 的构造与驱动都放到 `spawn_blocking` 线程中，用当前运行时句柄 `block_on`，future 本身从不跨线程移动；
//! 对外返回的等待句柄是 `Send` 的。这与 Python 用独立线程执行整理任务的模型一致。

use std::future::Future;

use tokio::runtime::Handle;

/// 在阻塞线程上构造并驱动 `make()` 返回的 future，等待其结果。须在 tokio 运行时内调用。
///
/// # Panics
///
/// 被驱动的 future 恐慌时在调用方重新抛出。
pub async fn detached<F, Fut, T>(make: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T>,
    T: Send + 'static,
{
    let handle = Handle::current();
    match tokio::task::spawn_blocking(move || handle.block_on(make())).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
