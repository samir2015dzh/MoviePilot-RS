//! 与 Python 版导出的日志契约（`contracts/log/`）逐字节比对。
//!
//! 夹具由 `scripts/export_log_http_contract.py` 用真实的 `LoggerManager`、`NonBlockingFileHandler`
//! 与 `RotatingFileHandler` 生成，时钟固定、时区 `Asia/Shanghai`。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, ZonedDateTime};
use mp_log::{
    DEFAULT_CONSOLE_FORMAT, DEFAULT_FILE_FORMAT, FixedClock, LogBuilder, LogConfig, LogFormat,
    Record, RotatingFile, Target, file_times, global_level, global_level_name, parse_plugin_level,
};
use serde_json::Value;
use tracing::Level;
use tracing_subscriber::prelude::*;

fn contract(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/log")
        .join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mp-log-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn instant(meta: &Value, index: &Value) -> ZonedDateTime {
    let ns = meta["times_ns"][usize::try_from(index.as_u64().unwrap()).unwrap()]
        .as_i64()
        .unwrap();
    let offset =
        Offset::from_seconds(i32::try_from(meta["utc_offset_seconds"].as_i64().unwrap()).unwrap())
            .unwrap();
    Timestamp::from_nanosecond(i128::from(ns))
        .unwrap()
        .to_zoned_datetime(TimeZone::fixed(offset))
}

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

fn expected_tree(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect()
}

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

fn emit(method: &str, caller: &str, plugin: Option<&str>, message: &str) {
    macro_rules! ev {
        ($level:expr $(, $key:ident = $value:expr)*) => {
            tracing::event!(target: "mp_test", $level, module = caller, plugin = plugin $(, $key = $value)*, "{}", message)
        };
    }
    match method {
        "debug" => ev!(Level::DEBUG),
        "info" => ev!(Level::INFO),
        "warning" | "warn" => ev!(Level::WARN),
        "error" => ev!(Level::ERROR),
        "critical" => ev!(Level::ERROR, critical = true),
        "scoped_info" => ev!(Level::INFO, scope_only = true),
        other => panic!("未知方法 {other}"),
    }
}

fn run_event(event: &Value, clock: &FixedClock, meta: &Value) {
    clock.set(instant(meta, &event["time"]));
    let mut guards = Vec::new();
    for scope in event["scope"].as_array().into_iter().flatten() {
        let span = mp_log::log_scope(
            scope[0].as_str().unwrap(),
            scope[1].as_i64().unwrap(),
            scope[2].as_str().unwrap(),
            scope[3].as_str().unwrap(),
        )
        .unwrap();
        guards.push(span.entered());
    }
    if let Some(instance) = event["instance"].as_str() {
        guards.push(
            tracing::info_span!(target: "mp_test", "plugin", plugin_instance = instance).entered(),
        );
    }
    if let Some(cid) = event["cid"].as_str() {
        guards.push(
            tracing::info_span!(target: "mp_test", "request", correlation_id = cid).entered(),
        );
    }
    emit(
        event["method"].as_str().unwrap(),
        event["caller"].as_str().unwrap(),
        event["plugin"].as_str(),
        event["message"].as_str().unwrap(),
    );
    while let Some(guard) = guards.pop() {
        drop(guard);
    }
}

#[test]
fn log_cases_match_python_bytes() {
    let doc = contract("cases.json");
    let meta = &doc["meta"];
    for case in doc["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = &case["input"];
        let dir = temp_dir(id);
        let clock = Arc::new(FixedClock::new(instant(meta, &Value::from(0))));
        let console = Buffer::default();
        let (layer, handle) = LogBuilder::new()
            .clock(clock.clone())
            .console(console.clone())
            .build();
        let settings = &input["settings"];
        let text = |key: &str, default: &str| settings[key].as_str().unwrap_or(default).to_owned();
        handle.configure(&LogConfig {
            debug: settings["DEBUG"].as_bool().unwrap_or(false),
            log_level: text("LOG_LEVEL", "INFO"),
            max_file_size_bytes: 5 * 1024 * 1024,
            backup_count: 10,
            console_format: text("LOG_CONSOLE_FORMAT", DEFAULT_CONSOLE_FORMAT),
            file_format: text("LOG_FILE_FORMAT", DEFAULT_FILE_FORMAT),
            queue_size: 100_000,
            log_path: dir.join("logs"),
        });
        for item in input["overrides"].as_array().into_iter().flatten() {
            let expires = item[2].as_str().map(|s| s.parse::<Timestamp>().unwrap());
            handle
                .set_plugin_instance_log_level(
                    item[0].as_str().unwrap(),
                    item[1].as_str().unwrap(),
                    expires,
                )
                .unwrap();
        }
        let subscriber = tracing_subscriber::registry().with(layer);
        // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        tracing::subscriber::with_default(subscriber, || {
            let burst = &input["detail_burst"];
            if burst.is_null() {
                for event in input["events"].as_array().unwrap() {
                    run_event(event, &clock, meta);
                }
            } else {
                let scope = &burst["scope"];
                let _outer = mp_log::log_scope(
                    scope[0].as_str().unwrap(),
                    scope[1].as_i64().unwrap(),
                    scope[2].as_str().unwrap(),
                    scope[3].as_str().unwrap(),
                )
                .unwrap()
                .entered();
                for i in 0..burst["count"].as_u64().unwrap() {
                    let message = format!("详情 {}", i % 120);
                    let event = serde_json::json!({
                        "method": "debug", "caller": "sub.py", "message": message, "time": burst["time"],
                    });
                    run_event(&event, &clock, meta);
                }
                for event in input["events"].as_array().unwrap() {
                    run_event(event, &clock, meta);
                }
            }
        });
        assert!(handle.flush(Duration::from_secs(10)));
        assert!(handle.shutdown());
        let files = read_tree(&dir.join("logs"));
        let expected = expected_tree(&case["output"]["files"]);
        assert_eq!(files, expected, "场景 {id} 的文件内容");
        let console = String::from_utf8(console.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            console,
            case["output"]["console"].as_str().unwrap(),
            "场景 {id} 的控制台输出"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn global_levels_match_python() {
    let doc = contract("cases.json");
    for case in doc["global_levels"].as_array().unwrap() {
        let debug = case["DEBUG"].as_bool().unwrap();
        let level = case["LOG_LEVEL"].as_str().unwrap();
        assert_eq!(
            u64::from(global_level(debug, level)),
            case["level"].as_u64().unwrap(),
            "{case}"
        );
        assert_eq!(
            global_level_name(debug, level),
            case["effective_name"].as_str().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn plugin_levels_match_python() {
    let doc = contract("cases.json");
    for case in doc["plugin_levels"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        match parse_plugin_level(input) {
            Ok((level, name)) => {
                assert!(case["ok"].as_bool().unwrap(), "{case}");
                assert_eq!(name, case["stored"].as_str().unwrap());
                assert_eq!(u64::from(level), case["level"].as_u64().unwrap());
            }
            Err(error) => {
                assert!(!case["ok"].as_bool().unwrap(), "{case}");
                assert_eq!(error.to_string(), case["error"].as_str().unwrap());
            }
        }
    }
    for (level, name) in doc["level_names"].as_object().unwrap() {
        assert_eq!(
            mp_log::level_name(level.parse().unwrap()),
            name.as_str().unwrap()
        );
    }
}

#[test]
fn constants_and_defaults_match_python() {
    let doc = contract("cases.json");
    let constants = &doc["constants"];
    assert_eq!(
        constants["_SCOPED_LOG_MAX_BYTES"],
        mp_log::SCOPED_LOG_MAX_BYTES
    );
    assert_eq!(constants["_SCOPED_LOG_BACKUPS"], mp_log::SCOPED_LOG_BACKUPS);
    assert_eq!(
        constants["_SCOPED_LOG_MAX_HANDLERS"],
        mp_log::SCOPED_LOG_MAX_HANDLERS
    );
    assert_eq!(
        Duration::from_secs_f64(constants["_SCOPED_LOG_IDLE_SECONDS"].as_f64().unwrap()),
        mp_log::SCOPED_LOG_IDLE
    );
    assert_eq!(
        constants["_SCOPED_LOG_TOTAL_BYTES"],
        mp_log::SCOPED_LOG_TOTAL_BYTES
    );
    assert_eq!(
        constants["_SCOPED_LOG_DETAIL_LIMIT"],
        mp_log::SCOPED_LOG_DETAIL_LIMIT
    );
    assert_eq!(
        Duration::from_secs_f64(constants["_LOG_STOP_TIMEOUT_SECONDS"].as_f64().unwrap()),
        mp_log::LOG_STOP_TIMEOUT
    );
    let defaults = &doc["defaults"];
    assert_eq!(defaults["LOG_CONSOLE_FORMAT"], DEFAULT_CONSOLE_FORMAT);
    assert_eq!(defaults["LOG_FILE_FORMAT"], DEFAULT_FILE_FORMAT);
    assert_eq!(defaults["pending_maxlen"], mp_log::PENDING_FILE_LOGS);
    assert_eq!(defaults["main_log_file"], mp_log::MAIN_LOG_FILE);
    // 默认值与 mp-config 的字段默认值一致。
    let settings = mp_config::Settings::from_values(
        mp_config::Environment::new(Vec::<(String, String)>::new()),
        mp_config::SettingValues::defaults(&mp_config::Environment::new(
            Vec::<(String, String)>::new(),
        )),
    );
    let config = LogConfig::from_settings(&settings);
    assert_eq!(
        defaults["LOG_MAX_FILE_SIZE_BYTES"],
        config.max_file_size_bytes
    );
    assert_eq!(defaults["LOG_BACKUP_COUNT"], config.backup_count);
    assert_eq!(defaults["ASYNC_FILE_QUEUE_SIZE"], config.queue_size);
    assert_eq!(config.console_format, DEFAULT_CONSOLE_FORMAT);
    assert_eq!(config.file_format, DEFAULT_FILE_FORMAT);
}

#[test]
fn rotation_matches_python() {
    let doc = contract("rotation.json");
    let meta = &doc["meta"];
    let format = LogFormat::default_for(Target::File);
    for case in doc["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = &case["input"];
        let dir = temp_dir(id).join("logs");
        fs::create_dir_all(&dir).unwrap();
        for (name, content) in input["existing"].as_object().into_iter().flatten() {
            fs::write(dir.join(name), content.as_str().unwrap()).unwrap();
        }
        let mut file = RotatingFile::new(
            dir.join("test.log"),
            input["max_bytes"].as_i64().unwrap(),
            input["backup_count"].as_i64().unwrap(),
        );
        for message in input["messages"].as_array().unwrap() {
            let ts = instant(meta, &message[2]);
            let (created, msecs, asctime) = file_times(&ts);
            let level = match message[0].as_str().unwrap() {
                "INFO" => mp_log::INFO,
                "WARNING" => mp_log::WARNING,
                "ERROR" => mp_log::ERROR,
                other => panic!("{other}"),
            };
            let line = format.render(&Record {
                name: "",
                level,
                created,
                msecs,
                asctime: &asctime,
                message: message[1].as_str().unwrap(),
                correlation_id: "-",
                leveltext: None,
                process: 0,
            });
            file.write_record(&line).unwrap();
        }
        file.close();
        assert_eq!(
            read_tree(&dir),
            expected_tree(&case["files"]),
            "滚动场景 {id}"
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }
}
