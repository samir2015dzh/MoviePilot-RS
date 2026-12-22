//! 搜索事件流：把搜索事件合并、拆批后写成 SSE（Python `search.py` 的 `_iter_batched_search_events` 与
//! `_stream_search_events`）。
//!
//! 响应体拥有搜索本身，客户端断开时响应体被丢弃，搜索随之取消，在途站点请求中止。

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;
use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use mp_core::pyjson::{self, DumpOptions};
use mp_search::SearchError;
use mp_search::service::random_search_id;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::search::StreamTiming;
use crate::torrent_secrets::Sealer;

/// 单个事件携带的资源上限。
const MAX_ITEMS: usize = 48;

/// 搜索事件。
pub(crate) type Event = Map<String, Value>;

type Search = Pin<Box<dyn Future<Output = Result<(), SearchError>> + Send>>;

fn kind(event: &Event) -> &str {
    event.get("type").and_then(Value::as_str).unwrap_or("")
}

fn stage(event: &Event) -> Option<&str> {
    event.get("stage").and_then(Value::as_str)
}

fn has_items(event: &Event) -> bool {
    event
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

fn object(value: Value) -> Event {
    match value {
        Value::Object(map) => map,
        _ => Event::new(),
    }
}

/// 把新的 `append` 事件并入待发事件：其余字段以新事件为准，资源累加。
fn merge(pending: Option<Event>, mut event: Event) -> Event {
    let added = event
        .get_mut("items")
        .map(Value::take)
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]));
    let Some(mut merged) = pending else {
        event.insert("items".into(), added);
        return event;
    };
    for (name, value) in event {
        if name != "items" {
            merged.insert(name, value);
        }
    }
    if let (Some(Value::Array(items)), Value::Array(added)) = (merged.get_mut("items"), added) {
        items.extend(added);
    }
    merged
}

/// 把过大的 `replace` 事件拆成有序批次，首批替换、其余追加。
fn split(mut event: Event) -> Vec<Event> {
    let large = kind(&event) == "replace"
        && event
            .get("items")
            .and_then(Value::as_array)
            .is_some_and(|items| items.len() > MAX_ITEMS);
    if !large {
        return vec![event];
    }
    let items = match event.get_mut("items").map(Value::take) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let count = items.len().div_ceil(MAX_ITEMS);
    items
        .chunks(MAX_ITEMS)
        .enumerate()
        .map(|(index, items)| {
            let mut batch = event.clone();
            let kind = if index == 0 { "replace" } else { "append" };
            batch.insert("type".into(), kind.into());
            batch.insert("items".into(), items.into());
            batch.insert("replace_batch".into(), true.into());
            batch.insert("batch_index".into(), index.into());
            batch.insert("batch_count".into(), count.into());
            batch
        })
        .collect()
}

/// 合并后的事件序列。
struct Batches {
    search: Option<Search>,
    received: UnboundedReceiver<Event>,
    timing: StreamTiming,
    pending: Option<Event>,
    ready: VecDeque<Event>,
    ended: bool,
}

impl Batches {
    /// 搜索的下一个事件；`None` 表示正常结束。搜索出错前发布的事件先交付。
    async fn source(&mut self) -> Result<Option<Event>, SearchError> {
        poll_fn(|cx| {
            loop {
                if let Poll::Ready(event) = self.received.poll_recv(cx) {
                    return Poll::Ready(Ok(event));
                }
                let Some(search) = self.search.as_mut() else {
                    return Poll::Pending;
                };
                match search.as_mut().poll(cx) {
                    Poll::Ready(Err(error)) if self.received.is_empty() => {
                        self.search = None;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Ready(Err(error)) => {
                        self.search = Some(Box::pin(std::future::ready(Err(error))));
                    }
                    // 搜索结束时发送端一并释放，下一轮读完剩余事件后得到结束标记。
                    Poll::Ready(Ok(())) => self.search = None,
                    Poll::Pending if self.received.is_empty() => return Poll::Pending,
                    Poll::Pending => {}
                }
            }
        })
        .await
    }

    async fn next(&mut self) -> Result<Option<Event>, SearchError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            if self.ended {
                return Ok(self.pending.take());
            }
            let wait = if self.pending.is_some() {
                self.timing.flush
            } else {
                self.timing.heartbeat
            };
            let Ok(event) = tokio::time::timeout(wait, self.source()).await else {
                let heartbeat = || object(json!({"type": "heartbeat"}));
                return Ok(Some(self.pending.take().unwrap_or_else(heartbeat)));
            };
            match event? {
                None => self.ended = true,
                Some(event) if kind(&event) == "append" => {
                    let merged = merge(self.pending.take(), event);
                    let items = merged.get("items").and_then(Value::as_array);
                    if items.is_some_and(|items| items.len() >= MAX_ITEMS) {
                        return Ok(Some(merged));
                    }
                    self.pending = Some(merged);
                }
                Some(event) => {
                    self.ready.extend(self.pending.take());
                    self.ready.extend(split(event));
                }
            }
        }
    }
}

/// 一条事件流；丢弃时写结束日志。
struct Stream {
    batches: Option<Batches>,
    sealer: Sealer,
    /// 已发送带资源的整体替换，完成事件不再重复携带资源
    replaced: bool,
    id: String,
    path: String,
    started: Instant,
    state: &'static str,
    events: usize,
    bytes: usize,
}

impl Stream {
    async fn next(&mut self) -> Option<String> {
        let batches = self.batches.as_mut()?;
        let event = match batches.next().await {
            Ok(Some(event)) => self.prepare(event),
            Ok(None) => {
                self.batches = None;
                if self.state != "completed" {
                    self.state = "source_exhausted";
                }
                return None;
            }
            Err(error) => {
                tracing::error!("渐进式搜索出错：{error}");
                self.batches = None;
                self.state = "error";
                object(json!({
                    "type": "error",
                    "success": false,
                    "message": "搜索失败，请稍后重试",
                }))
            }
        };
        let text = pyjson::dumps(
            &Value::Object(event),
            &DumpOptions {
                ensure_ascii: false,
                ..DumpOptions::PYTHON_DEFAULT
            },
        );
        let frame = format!("data: {text}\n\n");
        self.events += 1;
        self.bytes += frame.len();
        Some(frame)
    }

    /// 发送前的处理：去掉资源的站点凭据，完成事件不重复携带资源。
    fn prepare(&mut self, mut event: Event) -> Event {
        if let Some(Value::Array(items)) = event.get_mut("items") {
            items
                .iter_mut()
                .filter_map(Value::as_object_mut)
                .for_each(|item| self.sealer.hide(item));
        }
        match kind(&event) {
            "replace" if has_items(&event) => self.replaced = true,
            "done" => {
                self.state = "completed";
                if self.replaced && stage(&event) == Some("done") && has_items(&event) {
                    event.shift_remove("items");
                }
            }
            _ => {}
        }
        event
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        tracing::info!(
            "渐进式搜索流结束，搜索ID：{}，路径：{}，状态：{}，事件数：{}，发送字节：{}，耗时：{:.2}秒",
            self.id,
            self.path,
            self.state,
            self.events,
            self.bytes,
            self.started.elapsed().as_secs_f64()
        );
    }
}

/// 以 `search` 的事件作为响应；`search` 得到事件发送端并返回搜索 future。
pub(crate) fn respond<F>(
    path: &str,
    timing: StreamTiming,
    sealer: Sealer,
    search: impl FnOnce(UnboundedSender<Event>) -> F,
) -> Response
where
    F: Future<Output = Result<(), SearchError>> + Send + 'static,
{
    let (sender, received) = unbounded_channel();
    let mut id = random_search_id();
    id.truncate(12);
    tracing::info!("渐进式搜索流已建立，搜索ID：{id}，路径：{path}");
    let stream = Stream {
        batches: Some(Batches {
            search: Some(Box::pin(search(sender))),
            received,
            timing,
            pending: None,
            ready: VecDeque::new(),
            ended: false,
        }),
        sealer,
        replaced: false,
        id,
        path: path.to_owned(),
        started: Instant::now(),
        state: "client_disconnected",
        events: 0,
        bytes: 0,
    };
    let body = futures_util::stream::unfold(stream, |mut stream| async move {
        let frame = stream.next().await?;
        Some((Ok::<_, std::convert::Infallible>(frame), stream))
    });
    let mut response = Response::new(Body::from_stream(body));
    for (name, value) in [
        (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use http_body_util::BodyExt;

    use super::*;

    fn contract() -> Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/search_api/stream.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn sealer() -> Sealer {
        Sealer::from_secret("test").unwrap()
    }

    /// 按脚本等待并发布事件；`raise` 表示出错。
    async fn play(steps: Vec<Value>, events: UnboundedSender<Event>) -> Result<(), SearchError> {
        for step in steps {
            let wait = step[0].as_f64().unwrap();
            if wait > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            }
            if step[1] == "raise" {
                return Err(SearchError::Sites("站点目录不可用".to_owned()));
            }
            events.send(object(step[1].clone())).unwrap();
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn frames_match_python() {
        let contract = contract();
        let timing = StreamTiming::default();
        assert_eq!(json!(timing.flush.as_secs()), contract["flush"]);
        assert_eq!(json!(timing.heartbeat.as_secs()), contract["heartbeat"]);
        let scenarios = contract["scenarios"].as_array().unwrap();
        assert!(!scenarios.is_empty());
        for scenario in scenarios {
            let steps = scenario["steps"].as_array().unwrap().clone();
            let started = tokio::time::Instant::now();
            let mut body =
                respond("/x", timing, sealer(), |events| play(steps, events)).into_body();
            let mut frames = Vec::new();
            while let Some(frame) = body.frame().await {
                let bytes = frame.unwrap().into_data().unwrap();
                let at = started.elapsed().as_secs_f64();
                frames.push(json!([at, String::from_utf8(bytes.to_vec()).unwrap()]));
            }
            let want = scenario["frames"].as_array().unwrap();
            assert_eq!(frames.len(), want.len(), "{}：{frames:?}", scenario["name"]);
            for (got, want) in frames.iter().zip(want) {
                assert_eq!(got[1], want[1], "{}", scenario["name"]);
                // tokio 的定时精度是 1 毫秒，逐次向上取整。
                let drift = got[0].as_f64().unwrap() - want[0].as_f64().unwrap();
                assert!(
                    drift.abs() < 0.01,
                    "{}：{} 与 {}",
                    scenario["name"],
                    got[0],
                    want[0]
                );
            }
        }
    }

    /// 响应体拥有搜索：断开即取消，不留后台任务。
    #[tokio::test(start_paused = true)]
    async fn dropping_the_body_drops_the_search() {
        struct Guard(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = Guard(std::sync::Arc::clone(&dropped));
        let mut body = respond(
            "/x",
            StreamTiming::default(),
            sealer(),
            |events| async move {
                let _guard = guard;
                events
                    .send(object(json!({"type": "progress"})))
                    .map_err(|_| SearchError::Sites(String::new()))?;
                std::future::pending().await
            },
        )
        .into_body();
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(&frame[..], b"data: {\"type\": \"progress\"}\n\n");
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        drop(body);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
