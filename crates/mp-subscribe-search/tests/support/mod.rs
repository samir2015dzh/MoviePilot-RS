//! 测试共用：捕获日志。

#![allow(dead_code)]

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, Once};

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt as _};

/// 装一个不输出的进程级日志层。`tracing` 按首次遇到日志点的线程缓存是否启用：同一程序里并行的用例没有日志层时，会把
/// 日志点永久关掉，捕获日志的用例就收不到了。
pub fn keep_log_callsites_enabled() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
    });
}

/// 当前线程记录的 INFO 与 WARN 日志。
pub struct Captured {
    lines: Arc<Mutex<Vec<Value>>>,
    _guard: DefaultGuard,
}

impl Captured {
    /// `[级别, 内容]` 的列表。
    pub fn take(&self) -> Value {
        Value::Array(std::mem::take(&mut *self.lines.lock().unwrap()))
    }
}

struct Lines(Arc<Mutex<Vec<Value>>>);

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            write!(self.0, "{value:?}").unwrap();
        }
    }
}

impl<S: Subscriber> Layer<S> for Lines {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // 与 Python 对拍的只有逐页搜索自己的日志与跳过站点的提醒
        let target = event.metadata().target();
        if !target.starts_with("mp_subscribe_search") && target != "mp_search::provider" {
            return;
        }
        let level = match *event.metadata().level() {
            Level::INFO => "info",
            Level::WARN => "warning",
            Level::ERROR => "error",
            _ => return,
        };
        let mut message = Message::default();
        event.record(&mut message);
        self.0.lock().unwrap().push(json!([level, message.0]));
    }
}

/// 开始捕获当前线程的日志，返回值丢弃时结束。
pub fn capture() -> Captured {
    keep_log_callsites_enabled();
    let lines: Arc<Mutex<Vec<Value>>> = Arc::default();
    let subscriber = tracing_subscriber::registry().with(Lines(Arc::clone(&lines)));
    Captured {
        _guard: tracing::subscriber::set_default(subscriber),
        lines,
    }
}
