//! 夹具之外的行为：启动前暂存、第三方日志、关联 ID、调用来源、格式回落与运行期等级。

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_log::jiff::tz::TimeZone;
use mp_log::jiff::{Timestamp, ZonedDateTime};
use mp_log::{
    DEFAULT_CONSOLE_FORMAT, DEFAULT_FILE_FORMAT, FixedClock, LogBuilder, LogConfig, LogHandle,
};
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn at(second: i64) -> ZonedDateTime {
    Timestamp::from_second(second)
        .unwrap()
        .to_zoned_datetime(TimeZone::fixed(
            mp_log::jiff::tz::Offset::from_hours(8).unwrap(),
        ))
}

fn temp_dir() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mp-log-behavior-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path) -> LogConfig {
    LogConfig {
        debug: false,
        log_level: "INFO".into(),
        max_file_size_bytes: 5 * 1024 * 1024,
        backup_count: 3,
        console_format: DEFAULT_CONSOLE_FORMAT.into(),
        file_format: DEFAULT_FILE_FORMAT.into(),
        queue_size: 1000,
        log_path: dir.to_path_buf(),
    }
}

struct Setup {
    console: Buffer,
    clock: Arc<FixedClock>,
    handle: LogHandle,
    _guard: tracing::subscriber::DefaultGuard,
}

fn setup() -> Setup {
    let console = Buffer::default();
    // 2025-12-06 13:46:40 +08:00
    let clock = Arc::new(FixedClock::new(at(1_765_000_000)));
    let (layer, handle) = LogBuilder::new()
        .clock(clock.clone())
        .console(console.clone())
        .build();
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    Setup {
        console,
        clock,
        handle,
        _guard: guard,
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn pending_logs_written_to_file_once_configured() {
    let s = setup();
    tracing::info!(target: "moviepilot", "启动早期日志");
    assert_eq!(s.console.lines().len(), 1);
    s.clock.set(at(1_765_000_100));
    let dir = temp_dir();
    s.handle.configure(&config(&dir));
    assert!(s.handle.flush(Duration::from_secs(5)));
    let file = read(&dir.join("moviepilot.log"));
    // 暂存的日志保留产生时的时间，补写时不再上控制台。
    assert_eq!(
        file,
        "【INFO】2025-12-06 13:46:40,000 [-] - behavior.rs - 启动早期日志\n"
    );
    assert_eq!(s.console.lines().len(), 1);
    assert!(s.handle.shutdown());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn third_party_events_go_to_console_only_at_warning_and_above() {
    let s = setup();
    let dir = temp_dir();
    s.handle.configure(&config(&dir));
    tracing::info!(target: "hyper::proto", "第三方信息");
    tracing::warn!(target: "hyper::proto", "第三方告警");
    s.handle.set_level(true, "DEBUG");
    tracing::debug!(target: "hyper::proto", "第三方调试");
    assert!(s.handle.flush(Duration::from_secs(5)));
    let lines = s.console.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("[moviepilot]") && lines[0].ends_with("behavior.rs - 第三方告警"));
    assert_eq!(read(&dir.join("moviepilot.log")), "");
    assert!(s.handle.shutdown());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn correlation_id_caller_and_extra_fields() {
    let s = setup();
    assert_eq!(mp_log::current_correlation_id(), None);
    let span = tracing::info_span!(target: "moviepilot", "req", correlation_id = "cid-7");
    span.in_scope(|| {
        assert_eq!(mp_log::current_correlation_id().as_deref(), Some("cid-7"));
        let inner = tracing::info_span!(target: "moviepilot", "inner");
        inner.in_scope(|| {
            assert_eq!(mp_log::current_correlation_id().as_deref(), Some("cid-7"));
            tracing::info!(target: "moviepilot", module = "chain", count = 3, "带字段");
        });
    });
    mp_log::critical!(target: "moviepilot", "严重");
    let lines = s.console.lines();
    assert!(
        lines[0].ends_with("[cid-7] chain - 带字段 count=3"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].starts_with("\x1b[91mCRITICAL:\x1b[0m[moviepilot]"),
        "{}",
        lines[1]
    );
}

#[test]
fn invalid_format_falls_back_with_warning() {
    let s = setup();
    let dir = temp_dir();
    s.handle.configure(&LogConfig {
        console_format: "%(unknown)s".into(),
        ..config(&dir)
    });
    tracing::info!(target: "moviepilot", "之后的日志");
    let lines = s.console.lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].starts_with("\x1b[33mWARNING:\x1b[0m [moviepilot]"),
        "{}",
        lines[0]
    );
    assert_eq!(
        lines[1],
        "\x1b[32mINFO:\x1b[0m    [moviepilot] 2025-12-06 13:46:40,000 [-] behavior.rs - 之后的日志"
    );
    assert!(s.handle.shutdown());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn level_changes_apply_immediately() {
    let s = setup();
    tracing::debug!(target: "moviepilot", "默认不输出");
    s.handle.set_level(false, "warning");
    tracing::info!(target: "moviepilot", "被过滤");
    tracing::warn!(target: "moviepilot", "告警");
    s.handle.set_level(true, "ERROR");
    tracing::debug!(target: "moviepilot", "调试");
    let lines = s.console.lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].ends_with("告警") && lines[1].ends_with("调试"));
    assert_eq!(s.handle.global_level(), mp_log::DEBUG);
}
