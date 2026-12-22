//! MoviePilot 日志：基于 tracing，输出与 Python 版 `app/runtime/log.py` 逐字节一致。
//!
//! # 输出
//!
//! - 文件：`LOG_PATH/moviepilot.log`，插件日志 `LOG_PATH/plugins/<插件>.log`，资源日志
//!   `LOG_PATH/<类别>/<ID>.log`（订阅为 `subscriptions/<ID>.log`）。格式默认
//!   `【LEVEL】YYYY-mm-dd HH:MM:SS,mmm [关联ID] - 来源 - 消息`，按大小滚动为 `name.1`…`name.N`
//!   （主日志与插件日志：`LOG_MAX_FILE_SIZE` MiB / `LOG_BACKUP_COUNT`；订阅日志：1 MiB / 2，
//!   目录总量 64 MiB）。滚动规则见 [`RotatingFile`]。
//! - 控制台（标准错误）：`<彩色LEVEL:>[moviepilot] 时间 [关联ID] 来源 - 消息`，插件为 `[plugins/<插件>]`。
//! - 第三方 crate（target 不以 `moviepilot`/`mp_` 开头）只输出 WARNING 及以上到控制台，不写文件。
//!
//! # 用法
//!
//! 业务代码直接用 `tracing` 宏。保留字段：
//!
//! | 字段 | 位置 | 作用 |
//! |---|---|---|
//! | `module` | 事件 | 来源名，缺省取源文件名（`mod.rs` 取目录名，`lib.rs`/`main.rs` 取 crate 名） |
//! | `plugin` | 事件或 span | 插件名，日志写入插件文件 |
//! | `plugin_instance` | span | 插件实例 ID，按实例等级覆盖过滤 |
//! | `correlation_id` | span | 关联 ID，缺省 `-` |
//! | `scope_only` | 事件 | 只写资源日志（Python `scoped_info`） |
//! | `critical` | 事件 | 记为 CRITICAL，见 [`critical!`] |
//!
//! 资源日志作用域用 [`log_scope`] 创建 span。其余字段以 ` 名=值` 追加在消息后。
//! 资源日志用 [`ScopedLogReader`] 读取、跟随与归档，其余日志按文件名用 [`LogDirectory`] 读取。
//!
//! # 与 Python 版的差异
//!
//! - 来源名来自 Rust 源文件（`xxx.rs`），不是 Python 文件名；插件、实例、关联 ID 由 span 传递，
//!   不靠调用栈识别。
//! - 不输出异常堆栈（Python `exc_info`）；需要时把错误链写进消息。
//! - 装配前暂存的启动日志保留原始时间戳（Python 补写时取补写时刻）。
//! - 文件写队列满时丢弃（Python 只在协程环境丢弃，线程环境同步写）；写失败的提示输出到标准错误。
//! - 运行中修改格式与滚动阈值对已打开的文件立即生效（Python 只对新建的处理器生效）；
//!   格式无法解析时回退默认格式并告警（Python 每条日志都会格式化失败）。
//! - 模板只支持本项目记录上有意义的属性，见 [`LogFormat`]。

mod clock;
mod context;
mod directory;
mod format;
mod layer;
mod level;
mod reader;
mod rotate;
mod writer;

pub use clock::{Clock, FixedClock, SystemClock};
pub use context::{
    FIELD_CORRELATION_ID, FIELD_CRITICAL, FIELD_MODULE, FIELD_PLUGIN, FIELD_PLUGIN_INSTANCE,
    FIELD_SCOPE_ONLY, LogScope, SCOPED_LOG_DETAIL_LIMIT, ScopeError, current_correlation_id,
    current_log_scope, log_scope,
};
pub use directory::{
    LogDirectory, LogPath, LogTail, OpenLog, ReversedLines, TailQuery, archive_name,
};
pub use format::{
    DEFAULT_CONSOLE_FORMAT, DEFAULT_FILE_FORMAT, FormatError, LogFormat, Record, Target,
    console_times, file_times, leveltext,
};
pub use jiff;
pub use layer::{
    LogBuilder, LogConfig, LogGuard, LogHandle, LogLayer, MAIN_LOG_FILE, PENDING_FILE_LOGS,
    apply_settings, handle, init,
};
pub use level::{
    CRITICAL, DEBUG, ERROR, INFO, LOG_LEVELS, LevelError, WARNING, global_level, global_level_name,
    level_name, parse_plugin_level,
};
pub use reader::{LogCursor, LogFile, LogReadError, ScopedLogReader};
pub use rotate::RotatingFile;
pub use writer::{
    LOG_STOP_TIMEOUT, SCOPED_LOG_BACKUPS, SCOPED_LOG_IDLE, SCOPED_LOG_MAX_BYTES,
    SCOPED_LOG_MAX_HANDLERS, SCOPED_LOG_TOTAL_BYTES,
};

#[doc(hidden)]
pub mod __private {
    pub use tracing;
}

/// 输出 CRITICAL 日志（tracing 没有该等级，以带 `critical = true` 的 ERROR 事件表示）。
#[macro_export]
macro_rules! critical {
    (target: $target:expr, $($arg:tt)+) => {
        $crate::__private::tracing::error!(target: $target, critical = true, $($arg)+)
    };
    ($($arg:tt)+) => {
        $crate::__private::tracing::error!(critical = true, $($arg)+)
    };
}
