//! tracing 日志层：等级过滤、来源路由、控制台与文件两路输出（Python `LoggerManager`）。

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use jiff::Timestamp;
use regex::Regex;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

use crate::clock::{Clock, SystemClock};
use crate::context::{
    FIELD_CRITICAL, FIELD_MODULE, FIELD_PLUGIN, FIELD_SCOPE_ONLY, LogScope, SpanContext,
};
use crate::format::{LogFormat, Record, Target, console_times, leveltext};
use crate::level::{CRITICAL, DEBUG, ERROR, INFO, LevelError, Levels, WARNING};
use crate::writer::{FileEntry, FileWriter, LOG_STOP_TIMEOUT, WriterSettings};

/// 主日志文件名（相对日志目录）。
pub const MAIN_LOG_FILE: &str = "moviepilot.log";
/// 写入器装配前暂存的文件日志条数上限，超出丢弃最旧的。
pub const PENDING_FILE_LOGS: usize = 1000;
/// 资源日志单条消息的最大字符数。
const SCOPED_MESSAGE_LIMIT: usize = 8192;

/// 渠道关联码属于一次性凭据，所有日志出口前统一隐藏。
static BIND_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(绑定账号\s+)[A-Za-z0-9_-]{20,}").unwrap_or_else(|_| unreachable!())
});

/// 日志策略（Python `LogConfigModel` 中实际生效的字段 + 日志目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    /// `DEBUG`
    pub debug: bool,
    /// `LOG_LEVEL`
    pub log_level: String,
    /// 主日志与插件日志的滚动阈值（字节，`LOG_MAX_FILE_SIZE` MiB）
    pub max_file_size_bytes: i64,
    /// `LOG_BACKUP_COUNT`
    pub backup_count: i64,
    /// `LOG_CONSOLE_FORMAT`
    pub console_format: String,
    /// `LOG_FILE_FORMAT`
    pub file_format: String,
    /// `ASYNC_FILE_QUEUE_SIZE`：文件写队列容量，只在首次装配写入器时生效
    pub queue_size: usize,
    /// `LOG_PATH`
    pub log_path: PathBuf,
}

impl LogConfig {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            debug: settings.debug,
            log_level: settings.log_level.clone(),
            max_file_size_bytes: settings.log_max_file_size_bytes(),
            backup_count: settings.log_backup_count,
            console_format: settings.log_console_format.clone(),
            file_format: settings.log_file_format.clone(),
            queue_size: usize::try_from(settings.async_file_queue_size).unwrap_or(1),
            log_path: settings.log_path(),
        }
    }
}

enum FileState {
    Pending(VecDeque<FileEntry>),
    Running(FileWriter),
    Stopped,
}

type ConsoleSink = Mutex<Box<dyn Write + Send>>;

struct Shared {
    clock: Arc<dyn Clock>,
    levels: Levels,
    console: Option<ConsoleSink>,
    console_format: RwLock<LogFormat>,
    file: Mutex<FileState>,
}

impl Shared {
    fn file(&self) -> MutexGuard<'_, FileState> {
        self.file.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now_utc(&self) -> Timestamp {
        self.clock.now().timestamp()
    }

    fn submit(&self, entry: FileEntry) {
        match &mut *self.file() {
            FileState::Pending(queue) => {
                if queue.len() >= PENDING_FILE_LOGS {
                    queue.pop_front();
                }
                queue.push_back(entry);
            }
            FileState::Running(writer) => {
                writer.try_send(entry);
            }
            FileState::Stopped => {}
        }
    }
}

/// 构造日志层与控制句柄。
pub struct LogBuilder {
    clock: Arc<dyn Clock>,
    console: Option<Box<dyn Write + Send>>,
}

impl Default for LogBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl LogBuilder {
    /// 默认：系统时钟、控制台写到标准错误（与 Python `StreamHandler()` 相同）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            console: Some(Box::new(std::io::stderr())),
        }
    }

    /// 注入时钟。
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// 控制台输出目标。
    #[must_use]
    pub fn console(mut self, writer: impl Write + Send + 'static) -> Self {
        self.console = Some(Box::new(writer));
        self
    }

    /// 关闭控制台输出（Python `MOVIEPILOT_DISABLE_CONSOLE_LOG=1`）。
    #[must_use]
    pub fn no_console(mut self) -> Self {
        self.console = None;
        self
    }

    /// 生成日志层与句柄。装配文件写入器（[`LogHandle::configure`]）之前的文件日志暂存在内存。
    #[must_use]
    pub fn build(self) -> (LogLayer, LogHandle) {
        let shared = Arc::new(Shared {
            clock: self.clock,
            levels: Levels::new(),
            console: self.console.map(Mutex::new),
            console_format: RwLock::new(LogFormat::default_for(Target::Console)),
            file: Mutex::new(FileState::Pending(VecDeque::new())),
        });
        (
            LogLayer {
                shared: shared.clone(),
            },
            LogHandle { shared },
        )
    }
}

/// 日志控制句柄：装配配置、运行期调整等级、插件实例等级覆盖、刷新与关闭。
#[derive(Clone)]
pub struct LogHandle {
    shared: Arc<Shared>,
}

impl fmt::Debug for LogHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogHandle").finish_non_exhaustive()
    }
}

impl LogHandle {
    /// 应用日志策略（Python `configure_log_settings` + `start_log_writer`）。
    ///
    /// 首次调用时启动文件写线程并补写暂存的启动日志（只写文件，不重复输出到控制台）；
    /// 之后再调用会更新等级、格式、滚动阈值与日志目录，对后续日志立即生效。
    /// 格式无法解析时保留默认格式并输出一条警告。
    pub fn configure(&self, config: &LogConfig) {
        let shared = &self.shared;
        shared.levels.set_global(config.debug, &config.log_level);
        let mut warnings = Vec::new();
        let console_format = LogFormat::parse(&config.console_format, Target::Console)
            .unwrap_or_else(|e| {
                warnings.push(e.to_string());
                LogFormat::default_for(Target::Console)
            });
        let file_format = LogFormat::parse(&config.file_format, Target::File).unwrap_or_else(|e| {
            warnings.push(e.to_string());
            LogFormat::default_for(Target::File)
        });
        *shared
            .console_format
            .write()
            .unwrap_or_else(PoisonError::into_inner) = console_format;
        let settings = WriterSettings {
            log_path: config.log_path.clone(),
            max_bytes: config.max_file_size_bytes,
            backup_count: config.backup_count,
            format: file_format,
        };
        {
            let mut state = shared.file();
            match &mut *state {
                FileState::Running(writer) => {
                    *writer
                        .settings
                        .write()
                        .unwrap_or_else(PoisonError::into_inner) = settings;
                }
                FileState::Pending(pending) => {
                    let pending = std::mem::take(pending);
                    match FileWriter::start(settings, config.queue_size) {
                        Ok(writer) => {
                            for entry in pending {
                                writer.send(entry);
                            }
                            *state = FileState::Running(writer);
                        }
                        Err(e) => warnings.push(format!("日志写线程启动失败：{e}")),
                    }
                }
                FileState::Stopped => {}
            }
        }
        for warning in warnings {
            tracing::warn!(target: "mp_log", "{warning}");
        }
    }

    /// 运行期调整全局等级（`DEBUG`、`LOG_LEVEL`），立即生效。
    pub fn set_level(&self, debug: bool, log_level: &str) {
        self.shared.levels.set_global(debug, log_level);
    }

    /// 当前全局等级数值。
    #[must_use]
    pub fn global_level(&self) -> u8 {
        self.shared.levels.global()
    }

    /// 设置插件实例日志等级覆盖（Python `set_plugin_instance_log_level`），只维护进程内状态。
    pub fn set_plugin_instance_log_level(
        &self,
        instance_id: &str,
        level: &str,
        expires_at: Option<Timestamp>,
    ) -> Result<(), LevelError> {
        self.shared
            .levels
            .set_override(instance_id, level, expires_at)
    }

    /// 清除插件实例等级覆盖。
    pub fn clear_plugin_instance_log_level(&self, instance_id: &str) {
        self.shared.levels.clear_override(instance_id);
    }

    /// 插件实例当前的覆盖设置 `(等级名, 失效时间)`，未设置或已过期为 `None`。
    #[must_use]
    pub fn plugin_instance_log_level_override(
        &self,
        instance_id: &str,
    ) -> Option<(&'static str, Option<Timestamp>)> {
        self.shared
            .levels
            .get_override(instance_id, self.shared.now_utc())
    }

    /// 插件实例当前生效的等级名，覆盖过期时回落全局等级名。
    #[must_use]
    pub fn effective_plugin_instance_log_level(&self, instance_id: &str) -> String {
        self.shared
            .levels
            .instance_level_name(instance_id, self.shared.now_utc())
    }

    /// 等待已入队的文件日志写完；未装配写入器时立即返回 `true`。
    #[must_use]
    pub fn flush(&self, timeout: Duration) -> bool {
        match &*self.shared.file() {
            FileState::Running(writer) => writer.flush(timeout),
            _ => true,
        }
    }

    /// 排空并关闭文件写入器，之后的文件日志被丢弃；返回是否在时限内收敛。
    pub fn shutdown(&self) -> bool {
        let state = std::mem::replace(&mut *self.shared.file(), FileState::Stopped);
        if let Some(console) = &self.shared.console {
            let _ = console
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .flush();
        }
        match state {
            FileState::Running(writer) => writer.stop(LOG_STOP_TIMEOUT),
            _ => true,
        }
    }
}

/// tracing 日志层，见 crate 文档。
pub struct LogLayer {
    shared: Arc<Shared>,
}

fn is_ours(target: &str) -> bool {
    target.starts_with("moviepilot") || target.starts_with("mp_")
}

/// 调用来源名：源文件名；`mod.rs` 取所在目录名，`lib.rs`/`main.rs` 取 crate 名
/// （对应 Python 的 `__init__.py` 取包名）。
fn caller_name(meta: &Metadata<'_>) -> String {
    let crate_name = || {
        meta.module_path()
            .unwrap_or(meta.target())
            .split("::")
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    let Some(file) = meta.file() else {
        return meta
            .module_path()
            .and_then(|p| p.rsplit("::").next())
            .map_or_else(|| meta.target().to_owned(), str::to_owned);
    };
    let path = Path::new(file);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.as_str() {
        "mod.rs" => path
            .parent()
            .and_then(Path::file_name)
            .map_or_else(crate_name, |n| n.to_string_lossy().into_owned()),
        "lib.rs" | "main.rs" => crate_name(),
        _ => name,
    }
}

#[derive(Default)]
struct EventFields {
    message: String,
    module: Option<String>,
    plugin: Option<String>,
    scope_only: bool,
    critical: bool,
    extra: String,
}

impl Visit for EventFields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => value.clone_into(&mut self.message),
            FIELD_MODULE => self.module = Some(value.to_owned()),
            FIELD_PLUGIN => self.plugin = Some(value.to_owned()),
            name if name.starts_with("log.") => {}
            name => {
                let _ = write!(self.extra, " {name}={value}");
            }
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        match field.name() {
            FIELD_SCOPE_ONLY => self.scope_only = value,
            FIELD_CRITICAL => self.critical = value,
            _ => self.record_str(field, if value { "True" } else { "False" }),
        }
    }
}

#[derive(Default)]
struct EventContext {
    correlation_id: Option<String>,
    plugin: Option<String>,
    plugin_instance: Option<String>,
    scope: Option<Arc<LogScope>>,
}

impl LogLayer {
    fn write_console(&self, name: &str, level: u8, message: &str, correlation_id: &str) {
        let Some(console) = &self.shared.console else {
            return;
        };
        let now = self.shared.clock.now();
        let (created, msecs, asctime) = console_times(&now);
        let leveltext = leveltext(level);
        let mut line = self
            .shared
            .console_format
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .render(&Record {
                name,
                level,
                created,
                msecs,
                asctime: &asctime,
                message,
                correlation_id,
                leveltext: Some(&leveltext),
                process: std::process::id(),
            });
        line.push('\n');
        let mut console = console.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = console.write_all(line.as_bytes());
        let _ = console.flush();
    }

    fn file(&self, level: u8, message: String, rel_path: PathBuf, correlation_id: &str) {
        self.shared.submit(FileEntry {
            level,
            message,
            rel_path,
            timestamp: self.shared.clock.now(),
            correlation_id: correlation_id.to_owned(),
        });
    }
}

impl<S> Layer<S> for LogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        let ours = is_ours(meta.target());
        if meta.is_span() {
            return if ours {
                Interest::always()
            } else {
                Interest::never()
            };
        }
        let level = *meta.level();
        if level == Level::TRACE || (!ours && level > Level::WARN) {
            Interest::never()
        } else {
            Interest::always()
        }
    }

    fn enabled(&self, meta: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        let ours = is_ours(meta.target());
        if meta.is_span() {
            return ours;
        }
        let level = *meta.level();
        level != Level::TRACE && (ours || level <= Level::WARN)
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = SpanContext::default();
        attrs.record(&mut fields);
        let outer = span.parent().and_then(|parent| {
            parent.scope().find_map(|s| {
                s.extensions()
                    .get::<SpanContext>()
                    .and_then(|c| c.scope.clone())
            })
        });
        fields.finish_scope(outer.as_ref());
        if !fields.is_empty() {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &SpanRecord<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut extensions = span.extensions_mut();
        if let Some(fields) = extensions.get_mut::<SpanContext>() {
            values.record(fields);
        } else {
            let mut fields = SpanContext::default();
            values.record(&mut fields);
            if !fields.is_empty() {
                extensions.insert(fields);
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut fields = EventFields::default();
        event.record(&mut fields);
        let level = match *meta.level() {
            Level::ERROR if fields.critical => CRITICAL,
            Level::ERROR => ERROR,
            Level::WARN => WARNING,
            Level::INFO => INFO,
            Level::DEBUG => DEBUG,
            Level::TRACE => return,
        };
        let ours = is_ours(meta.target());

        let mut context = EventContext::default();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope {
                let extensions = span.extensions();
                let Some(c) = extensions.get::<SpanContext>() else {
                    continue;
                };
                if context.correlation_id.is_none() {
                    context.correlation_id.clone_from(&c.correlation_id);
                }
                if context.plugin.is_none() {
                    context.plugin.clone_from(&c.plugin);
                }
                if context.plugin_instance.is_none() {
                    context.plugin_instance.clone_from(&c.plugin_instance);
                }
                if context.scope.is_none() {
                    context.scope.clone_from(&c.scope);
                }
            }
        }

        // 命中插件实例时按实例覆盖等级过滤，否则按全局等级；第三方 crate 至少 WARNING。
        let levels = &self.shared.levels;
        let mut threshold = match &context.plugin_instance {
            Some(instance) => levels.instance_level(instance, self.shared.now_utc()),
            None => levels.global(),
        };
        if !ours {
            threshold = threshold.max(WARNING);
        }
        let ordinary = !fields.scope_only && level >= threshold;
        let scope = if ours { context.scope.take() } else { None };
        if !ordinary && scope.is_none() {
            return;
        }

        let caller = fields.module.take().unwrap_or_else(|| caller_name(meta));
        let raw = format!("{caller} - {}{}", fields.message, fields.extra);
        let message = BIND_CODE.replace_all(&raw, "${1}[已隐藏]").into_owned();
        let correlation_id = context.correlation_id.as_deref().unwrap_or("-");

        if let Some(scope) = scope {
            let scoped: String = message.chars().take(SCOPED_MESSAGE_LIMIT).collect();
            if scope.accept(level, &scoped) {
                self.file(
                    level,
                    format!(
                        "[来源={} 轮次={}] {scoped}",
                        scope.source, scope.operation_id
                    ),
                    PathBuf::from(&scope.category).join(format!("{}.log", scope.resource_id)),
                    correlation_id,
                );
            }
        }
        if !ordinary {
            return;
        }
        if !ours {
            // 第三方库的告警只上控制台，与 Python 标准库 logging 未接入文件日志时一致。
            self.write_console("moviepilot", level, &message, correlation_id);
            return;
        }
        let plugin = fields.plugin.or(context.plugin);
        let (rel_path, name) = match &plugin {
            Some(plugin) => (
                PathBuf::from("plugins").join(format!("{plugin}.log")),
                format!("plugins/{plugin}"),
            ),
            None => (PathBuf::from(MAIN_LOG_FILE), "moviepilot".to_owned()),
        };
        self.file(level, message.clone(), rel_path, correlation_id);
        self.write_console(&name, level, &message, correlation_id);
    }
}

static GLOBAL: OnceLock<LogHandle> = OnceLock::new();

/// 进程级日志守卫：析构时排空并关闭文件写入器。
#[derive(Debug)]
#[must_use = "守卫析构时会关闭文件日志，应保存到 main 结束"]
pub struct LogGuard {
    handle: LogHandle,
}

impl LogGuard {
    /// 控制句柄。
    #[must_use]
    pub fn handle(&self) -> &LogHandle {
        &self.handle
    }
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

/// 安装进程级日志（全局默认 subscriber）。控制台写到标准错误，环境变量
/// `MOVIEPILOT_DISABLE_CONSOLE_LOG=1` 时关闭；文件日志在 [`apply_settings`] 之前暂存。
///
/// # Panics
///
/// 已经安装过全局 subscriber 时 panic。
pub fn init() -> LogGuard {
    let mut builder = LogBuilder::new();
    if std::env::var_os("MOVIEPILOT_DISABLE_CONSOLE_LOG").is_some_and(|v| v == "1") {
        builder = builder.no_console();
    }
    let (layer, handle) = builder.build();
    tracing_subscriber::registry().with(layer).init();
    let _ = GLOBAL.set(handle.clone());
    LogGuard { handle }
}

/// 把部署配置应用到进程级日志（未调用 [`init`] 时什么也不做）。
pub fn apply_settings(settings: &mp_config::Settings) {
    if let Some(handle) = GLOBAL.get() {
        handle.configure(&LogConfig::from_settings(settings));
    }
}

/// 进程级日志句柄（[`init`] 之后可用）。
#[must_use]
pub fn handle() -> Option<&'static LogHandle> {
    GLOBAL.get()
}
