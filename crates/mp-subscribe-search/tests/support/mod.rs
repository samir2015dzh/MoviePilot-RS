//! 测试共用：捕获日志。

#![allow(dead_code)]

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, Once, OnceLock};

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt as _};

thread_local! {
    /// 当前用例的日志；用例都在单线程运行时里执行，自己的日志都在自己的线程上。
    static LINES: RefCell<Option<Arc<Mutex<Vec<Value>>>>> = const { RefCell::new(None) };
}

/// 装上进程级日志层，内容写给所在线程的用例。
///
/// 不用线程内的临时日志层：`tracing` 按首次遇到日志点的线程缓存是否启用，并行的用例会互相影响；作用域跨到别的线程关闭
/// 时也会找不到。
pub fn install() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let (files, handle) = mp_log::LogBuilder::new().console(std::io::sink()).build();
        let _ = FILES.set(handle);
        let subscriber = tracing_subscriber::registry().with(Lines).with(files);
        tracing::subscriber::set_global_default(subscriber).unwrap();
    });
}

static FILES: OnceLock<mp_log::LogHandle> = OnceLock::new();

/// 从现在起把日志写进 `dir` 下的日志文件；整个进程共用。
pub fn files(dir: &Path) -> &'static mp_log::LogHandle {
    install();
    let handle = FILES.get().unwrap();
    handle.configure(&mp_log::LogConfig {
        debug: false,
        log_level: "INFO".into(),
        max_file_size_bytes: 5 * 1024 * 1024,
        backup_count: 3,
        console_format: mp_log::DEFAULT_CONSOLE_FORMAT.into(),
        file_format: mp_log::DEFAULT_FILE_FORMAT.into(),
        queue_size: 1000,
        log_path: dir.to_owned(),
    });
    handle
}

/// 当前线程记录的 INFO、WARN 与 ERROR 日志。
pub struct Captured {
    lines: Arc<Mutex<Vec<Value>>>,
}

impl Drop for Captured {
    fn drop(&mut self) {
        LINES.with_borrow_mut(Option::take);
    }
}

impl Captured {
    /// `[级别, 内容]` 的列表。
    pub fn take(&self) -> Value {
        Value::Array(std::mem::take(&mut *self.lines.lock().unwrap()))
    }
}

struct Lines;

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
        LINES.with_borrow(|lines| {
            if let Some(lines) = lines {
                lines.lock().unwrap().push(json!([level, message.0]));
            }
        });
    }
}

/// 开始捕获当前线程的日志，返回值丢弃时结束。
pub fn capture() -> Captured {
    install();
    let lines: Arc<Mutex<Vec<Value>>> = Arc::default();
    LINES.set(Some(Arc::clone(&lines)));
    Captured { lines }
}
