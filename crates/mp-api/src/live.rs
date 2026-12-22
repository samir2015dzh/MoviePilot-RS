//! 没有尽头的事件流（日志、进度）与大块内容的响应体。
//!
//! 流由响应体持有，只在客户端取走上一段之后才产生下一段：慢客户端只会让自己的流变慢，不缓存、不影响日志与进度的写入。
//! 客户端断开时响应体被丢弃，流、占用的名额与打开的文件随之释放；服务停止时流在一个轮询间隔内结束。

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use futures_util::stream;
use mp_search::ports::StopFlag;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::response::ApiError;
use crate::subscriptions::LogStreamTiming;

/// 没有新内容，或日志中的空行。
pub(crate) const KEEPALIVE: &str = ": keepalive\n\n";

/// 同时打开的长连接名额；用完时拒绝新的请求。
#[derive(Debug, Clone)]
pub struct StreamSlots(Arc<Semaphore>);

impl StreamSlots {
    /// 指定名额数量。
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(Semaphore::new(limit)))
    }

    /// 剩余的名额。
    #[must_use]
    pub fn available(&self) -> usize {
        self.0.available_permits()
    }

    /// 占用一个名额，随返回值一起释放。
    pub(crate) fn acquire(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        Arc::clone(&self.0).try_acquire_owned().map_err(|_| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "同时打开的连接过多，请稍后重试",
            )
        })
    }
}

/// 流的一段输出。
pub(crate) enum Piece {
    /// 之后还有
    More(String),
    /// 最后一段
    Last(String),
    /// 读取失败，中断连接
    Broken(io::Error),
}

/// 事件流的内容来源。
pub(crate) trait Feed: Send + 'static {
    /// 令牌与权限是否仍然有效；核对本身出错也按无效处理。
    fn allowed(&mut self) -> impl Future<Output = bool> + Send;
    /// 取下一段内容。
    fn poll(&mut self) -> impl Future<Output = Piece> + Send;
}

struct Live<F> {
    feed: F,
    timing: LogStreamTiming,
    stop: StopFlag,
    /// 上次核对令牌与权限的时刻
    checked: Instant,
    /// 是否已取过一次；之后每次取之前先等待
    started: bool,
    _slot: Option<OwnedSemaphorePermit>,
}

impl<F: Feed> Live<F> {
    /// 下一段输出，以及之后是否还有；`None` 表示流结束。
    async fn next(&mut self) -> Option<(io::Result<String>, bool)> {
        if std::mem::replace(&mut self.started, true) {
            tokio::time::sleep(self.timing.poll).await;
        }
        if self.stop.is_stopped() {
            return None;
        }
        if self.checked.elapsed() >= self.timing.recheck {
            if !self.feed.allowed().await {
                return None;
            }
            self.checked = Instant::now();
        }
        Some(match self.feed.poll().await {
            Piece::More(text) => (Ok(text), true),
            Piece::Last(text) => (Ok(text), false),
            Piece::Broken(error) => (Err(error), false),
        })
    }
}

/// 以 `feed` 的内容作为响应体；请求处理时刚核对过令牌，之后按 `timing.recheck` 重新核对。
pub(crate) fn body(
    feed: impl Feed,
    timing: LogStreamTiming,
    stop: StopFlag,
    slot: Option<OwnedSemaphorePermit>,
) -> Body {
    let live = Live {
        feed,
        timing,
        stop,
        checked: Instant::now(),
        started: false,
        _slot: slot,
    };
    Body::from_stream(stream::unfold(Some(live), |live| async move {
        let mut live = live?;
        let (piece, more) = live.next().await?;
        Some((piece, more.then_some(live)))
    }))
}

/// 在阻塞线程中逐块产生的响应体；等待客户端取走时不占用线程。
pub(crate) fn blocks<T, I>(blocks: I, slot: OwnedSemaphorePermit) -> Body
where
    T: Into<Bytes> + Send + 'static,
    I: Iterator<Item = io::Result<T>> + Send + 'static,
{
    Body::from_stream(stream::unfold(Some((blocks, slot)), |state| async move {
        let (mut blocks, slot) = state?;
        let step = tokio::task::spawn_blocking(move || {
            // 压缩时可能一时没有输出，空块不发给客户端。
            let block = blocks.by_ref().map(|block| block.map(Into::into)).find(
                |block: &io::Result<Bytes>| {
                    block.as_ref().is_ok_and(|b| !b.is_empty()) || block.is_err()
                },
            );
            (block, blocks)
        })
        .await;
        match step {
            Ok((block, blocks)) => {
                let block = block?;
                let next = block.is_ok().then_some((blocks, slot));
                Some((block, next))
            }
            Err(error) => Some((Err(io::Error::other(error)), None)),
        }
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use http_body_util::BodyExt as _;

    use super::*;

    #[derive(Default)]
    struct Counter {
        polls: Arc<AtomicUsize>,
        dropped: Arc<AtomicUsize>,
        denied: bool,
    }

    impl Drop for Counter {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Feed for Counter {
        async fn allowed(&mut self) -> bool {
            !self.denied
        }
        async fn poll(&mut self) -> Piece {
            let count = self.polls.fetch_add(1, Ordering::SeqCst);
            if count == 5 {
                Piece::Last("末".to_owned())
            } else {
                Piece::More("段".to_owned())
            }
        }
    }

    const TIMING: LogStreamTiming = LogStreamTiming {
        poll: Duration::from_millis(500),
        recheck: Duration::from_hours(1),
    };

    async fn text(body: &mut Body) -> Option<String> {
        let data = body.frame().await?.unwrap().into_data().unwrap();
        Some(String::from_utf8(data.to_vec()).unwrap())
    }

    /// 客户端不取就不再产生内容；断开时立即释放来源与名额。
    #[tokio::test(start_paused = true)]
    async fn slow_clients_hold_only_themselves() {
        let slots = StreamSlots::new(1);
        let counter = Counter::default();
        let (polls, dropped) = (Arc::clone(&counter.polls), Arc::clone(&counter.dropped));
        let slot = slots.acquire().unwrap();
        assert!(slots.acquire().is_err());
        let mut body = body(counter, TIMING, StopFlag::default(), Some(slot));
        assert_eq!(text(&mut body).await.as_deref(), Some("段"));
        tokio::time::sleep(Duration::from_hours(1)).await;
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        drop(body);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(slots.available(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn ends_on_last_piece_stop_and_denial() {
        let mut last = body(Counter::default(), TIMING, StopFlag::default(), None);
        for _ in 0..5 {
            assert_eq!(text(&mut last).await.as_deref(), Some("段"));
        }
        assert_eq!(text(&mut last).await.as_deref(), Some("末"));
        assert_eq!(text(&mut last).await, None);

        let stop = StopFlag::default();
        let mut stopped = body(Counter::default(), TIMING, stop.clone(), None);
        assert!(text(&mut stopped).await.is_some());
        stop.stop();
        assert_eq!(text(&mut stopped).await, None);

        let strict = LogStreamTiming {
            recheck: Duration::ZERO,
            ..TIMING
        };
        let mut feed = Counter::default();
        feed.denied = true;
        let mut denied = body(feed, strict, StopFlag::default(), None);
        assert_eq!(text(&mut denied).await, None);
    }

    #[tokio::test]
    async fn blocks_skip_empty_and_stop_after_errors() {
        let slots = StreamSlots::new(1);
        let parts = vec![
            Ok(b"a".to_vec()),
            Ok(Vec::new()),
            Ok(b"b".to_vec()),
            Err(io::Error::other("坏")),
            Ok(b"c".to_vec()),
        ];
        let mut body = blocks(parts.into_iter(), slots.acquire().unwrap());
        assert_eq!(text(&mut body).await.as_deref(), Some("a"));
        assert_eq!(text(&mut body).await.as_deref(), Some("b"));
        assert!(body.frame().await.unwrap().is_err());
        assert!(body.frame().await.is_none());
        drop(body);
        assert_eq!(slots.available(), 1);
    }
}
