//! 等待（`time.sleep`）的可替换实现：生产用 tokio 计时器，测试可记录等待而不真正休眠。

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// 等待指定秒数。
pub trait Sleeper: Send + Sync + Debug {
    /// 等待 `seconds` 秒（非正数立即返回）。
    fn sleep(&self, seconds: f64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// 基于 `tokio::time::sleep` 的实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, seconds: f64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if seconds.is_finite() && seconds > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
            }
        })
    }
}
