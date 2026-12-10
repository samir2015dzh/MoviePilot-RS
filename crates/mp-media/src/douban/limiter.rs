//! 指数退避限流器（Python `app.runtime.rate.ExponentialBackoffRateLimiter` 与
//! `rate_limit_exponential` 装饰器）。
//!
//! 语义：冷却期内的调用被跳过（`raise_exception` 为真时报 `RateLimitExceededException`，否则返回
//! `None`）；被包装函数抛出限流异常时进入冷却，等待时间从 60 秒起每次翻倍、上限 600 秒，并按
//! `raise_exception` 决定继续抛出还是返回 `None`；成功调用（包括返回 `None`）重置等待时间；其他异常
//! 原样抛出且不改变限流状态。

use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use super::error::DoubanError;

/// 基础等待秒数（`base_wait`）。
pub const BASE_WAIT: f64 = 60.0;
/// 最大等待秒数（`max_wait`）。
pub const MAX_WAIT: f64 = 600.0;
/// 退避倍数（`backoff_factor`）。
pub const BACKOFF_FACTOR: f64 = 2.0;

#[derive(Debug)]
struct State {
    next_allowed: Option<Instant>,
    current_wait: f64,
}

/// 单个被装饰函数的限流器。
#[derive(Debug)]
pub struct ExponentialLimiter {
    source: &'static str,
    state: Mutex<State>,
}

impl ExponentialLimiter {
    /// 创建限流器；`source` 为日志与异常消息里的来源名。
    #[must_use]
    pub fn new(source: &'static str) -> Self {
        Self {
            source,
            state: Mutex::new(State {
                next_allowed: None,
                current_wait: BASE_WAIT,
            }),
        }
    }

    /// 来源名。
    #[must_use]
    pub fn source(&self) -> &'static str {
        self.source
    }

    fn format(&self, message: &str) -> String {
        if self.source.is_empty() {
            message.to_owned()
        } else {
            format!("[{}] {message}", self.source)
        }
    }

    /// `can_call`：冷却期内返回带剩余秒数的消息。
    fn check(&self) -> Result<(), String> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        match state.next_allowed {
            Some(next) if now < next => {
                let wait = (next - now).as_secs_f64();
                let message = format!("限流期间，跳过调用，将在 {wait:.2} 秒后允许继续调用");
                tracing::info!("{}", self.format(&message));
                Err(self.format(&message))
            }
            _ => Ok(()),
        }
    }

    /// `reset`：成功后恢复基础等待时间。
    fn reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.next_allowed.is_some() || state.current_wait > BASE_WAIT {
            tracing::info!(
                "{}",
                self.format(&format!("调用成功，重置限流等待时间为 {BASE_WAIT} 秒"))
            );
        }
        state.next_allowed = None;
        state.current_wait = BASE_WAIT;
    }

    /// `trigger_limit`：进入冷却并加倍下一次的等待时间。
    fn trigger(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let wait = state.current_wait;
        state.next_allowed = Some(Instant::now() + Duration::from_secs_f64(wait));
        state.current_wait = (wait * BACKOFF_FACTOR).min(MAX_WAIT);
        tracing::warn!(
            "{}",
            self.format(&format!("触发限流，将在 {wait:.2} 秒后允许继续调用"))
        );
    }

    /// 以限流规则执行 `call`（`rate_limit_handler` 的异步包装）。
    ///
    /// # Errors
    ///
    /// 冷却期内且 `raise_exception` 时返回 [`DoubanError::RateLimitExceeded`]；`call` 返回限流错误且
    /// `raise_exception` 时原样返回；`call` 的其他错误总是原样返回。
    pub async fn run<T, F>(&self, raise_exception: bool, call: F) -> Result<Option<T>, DoubanError>
    where
        F: Future<Output = Result<T, DoubanError>>,
    {
        if let Err(message) = self.check() {
            return if raise_exception {
                Err(DoubanError::RateLimitExceeded(message))
            } else {
                Ok(None)
            };
        }
        match call.await {
            Ok(value) => {
                self.reset();
                Ok(Some(value))
            }
            Err(err) if err.is_limit() => {
                self.trigger();
                tracing::error!("{}", self.format(&format!("触发限流：{err}")));
                if raise_exception { Err(err) } else { Ok(None) }
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn backoff_doubles_and_resets() {
        let limiter = ExponentialLimiter::new("t");
        let rate_limited = || async { Err::<(), _>(DoubanError::RateLimited("x".into())) };
        assert_eq!(limiter.run(false, rate_limited()).await, Ok(None));
        let err = limiter.run(true, async { Ok(1) }).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("[t] 限流期间，跳过调用，将在 60.00 秒后")
        );
        tokio::time::advance(Duration::from_mins(1)).await;
        assert_eq!(limiter.run(false, rate_limited()).await, Ok(None));
        let err = limiter.run(true, async { Ok(1) }).await.unwrap_err();
        assert!(err.to_string().contains("120.00 秒后"));
        tokio::time::advance(Duration::from_mins(2)).await;
        assert_eq!(limiter.run(false, async { Ok(2) }).await, Ok(Some(2)));
        assert!((limiter.state.lock().unwrap().current_wait - BASE_WAIT).abs() < f64::EPSILON);
    }
}
