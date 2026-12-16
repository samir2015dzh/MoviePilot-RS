//! 对照 `contracts/monitor/units.json`：常量、默认配置、快照存储、过滤与路径规则、目录配置、监控模式决策。

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{
    Clock, FakeFiles, FakeHistory, FakeIntake, Sandbox, assert_json, load_contract,
    monitor_settings,
};
use indexmap::IndexMap;
use mp_config::{Environment, PyValue, Settings};
use mp_monitor::config::{self, MonitorConfigSource};
use mp_monitor::dispatcher::{self, DispatcherDeps};
use mp_monitor::settings::fixed_settings;
use mp_monitor::snapshot::{self, Snapshot};
use mp_monitor::syslimits::{self, SystemLimits};
use mp_monitor::{
    DirectoryMediaTypes, HostProbe, MemorySnapshotCache, MonitorSettings, SnapshotStore,
    StaticConfig, TransferDispatcher, filter, monitor, paths, poller, recovery, watcher,
};
use serde_json::{Map, Value, json};

fn cases<'a>(contract: &'a Value, key: &str) -> &'a [Value] {
    let items = contract[key].as_array().unwrap();
    assert!(!items.is_empty(), "{key} 没有样例");
    items
}

fn object(value: &Value) -> Snapshot {
    value.as_object().unwrap().clone()
}

#[test]
fn constants_match_python() {
    let contract = load_contract("units.json");
    // Python 的 `CONFIG_WATCH` 是集合，契约按排序输出
    let mut config_watch = monitor::CONFIG_WATCH.to_vec();
    config_watch.sort_unstable();
    let actual = json!({
        "compensation_margin": monitor::COMPENSATION_MARGIN,
        "config_watch": config_watch,
        "count_max_check": syslimits::COUNT_MAX_CHECK,
        "dedup_maxsize": dispatcher::DEDUP_MAXSIZE,
        "dedup_ttl": dispatcher::DEDUP_TTL,
        "default_rescan_delays": watcher::DEFAULT_RESCAN_DELAYS,
        "failure_alert_threshold": poller::FAILURE_ALERT_THRESHOLD,
        "file_stability_checks": watcher::FILE_STABILITY_CHECKS,
        "file_stability_delay": watcher::FILE_STABILITY_DELAY,
        "file_stability_warning_seconds": watcher::FILE_STABILITY_WARNING_SECONDS,
        "healthy_uptime": watcher::HEALTHY_UPTIME,
        "lifecycle_close_timeout": monitor::LIFECYCLE_CLOSE_TIMEOUT,
        "max_compensation_files": monitor::MAX_COMPENSATION_FILES,
        "max_pending_rescans": watcher::MAX_PENDING_RESCANS,
        "max_pending_retries": dispatcher::MAX_PENDING_RETRIES,
        "max_rescan_failures": watcher::MAX_RESCAN_FAILURES,
        "max_retry_attempts": dispatcher::MAX_RETRY_ATTEMPTS,
        "message_title": monitor::MESSAGE_TITLE,
        "mount_probe_timeout": monitor::MOUNT_PROBE_TIMEOUT,
        "pending_key": monitor::PENDING_KEY,
        "poll_delay_local_ms": watcher::POLL_DELAY_LOCAL_MS,
        "poll_delay_network_ms": watcher::POLL_DELAY_NETWORK_MS,
        "probe_key": monitor::PROBE_KEY,
        "probe_kill_grace": recovery::PROBE_KILL_GRACE,
        "rebuild_key_prefix": monitor::REBUILD_KEY_PREFIX,
        "recovery_stable_cycles": monitor::RECOVERY_STABLE_CYCLES,
        "recovery_timeout": monitor::RECOVERY_TIMEOUT,
        "reload_stop_timeout": monitor::RELOAD_STOP_TIMEOUT,
        "restart_backoff": watcher::RESTART_BACKOFF,
        "restart_stall_lookback": monitor::RESTART_STALL_LOOKBACK,
        "snapshot_version": snapshot::VERSION,
        "stall_timeout": watcher::STALL_TIMEOUT,
        "watchdog_interval": monitor::WATCHDOG_INTERVAL,
    });
    assert_json("常量", &actual, &contract["constants"]);
}

#[test]
fn settings_defaults_match_python() {
    let contract = load_contract("units.json");
    let sandbox = Sandbox::new("settings");
    let root = sandbox.root();
    std::fs::create_dir_all(sandbox.0.join("config")).unwrap();
    let env = Environment::new([
        ("CONFIG_DIR".to_owned(), format!("{root}/config")),
        ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ("HOME".to_owned(), root.clone()),
    ]);
    let settings = Settings::load_with(env, Vec::<(String, PyValue)>::new()).unwrap();
    let actual = MonitorSettings::from_settings(&settings);
    let expected = &contract["settings_defaults"];
    assert_json(
        "默认配置",
        &json!({
            "RMT_MEDIAEXT": actual.media_extensions,
            "RMT_SUBEXT": actual.subtitle_extensions,
            "RMT_AUDIOEXT": actual.audio_extensions,
            "DOWNLOAD_TMPEXT": actual.download_tmpext,
            "MONITOR_NETWORK_FAST_MODE": actual.network_fast_mode,
            "MONITOR_POLL_DELAY_NETWORK": actual.poll_delay_network,
            "MONITOR_RESCAN_DELAYS": actual.rescan_delays,
            "all_exts": actual.all_extensions(),
        }),
        expected,
    );
}

#[test]
fn snapshot_compare_and_interval() {
    let contract = load_contract("units.json");
    for case in cases(&contract, "compare") {
        let changes = snapshot::compare(&object(&case["old"]), &object(&case["new"]));
        assert_json(
            &format!("快照对比 {case}"),
            &json!({"added": changes.added, "modified": changes.modified}),
            &json!({"added": case["added"], "modified": case["modified"]}),
        );
    }
    for case in cases(&contract, "adjust_interval") {
        // 快照里的 `file_count` 经过与门面相同的非负转换
        let count = usize::try_from(case[0].as_i64().unwrap()).unwrap_or(0);
        assert_eq!(
            json!(snapshot::adjust_interval(count)),
            case[1],
            "轮询间隔 {case}"
        );
    }
}

#[test]
fn snapshot_save_matches_python_text() {
    let contract = load_contract("units.json");
    for case in cases(&contract, "save") {
        let cache = Arc::new(MemorySnapshotCache::new());
        let now = case["now"].as_f64().unwrap();
        let store = SnapshotStore::new(cache.clone(), Arc::new(move || now));
        // 条目键顺序影响保存文本：用输入的原始文本（契约整体按键排序）
        let snapshot: Snapshot =
            serde_json::from_str(case["snapshot_text"].as_str().unwrap()).unwrap();
        let ok = store.save(
            "st",
            &snapshot,
            usize::try_from(case["file_count"].as_u64().unwrap()).unwrap(),
            case.get("last"),
            case.get("pinned"),
        );
        let stored = cache
            .raw("st_snapshot")
            .map(|raw| String::from_utf8(raw).unwrap());
        assert_eq!(json!(ok), case["ok"], "保存 {}", case["name"]);
        assert_eq!(json!(stored), case["stored"], "保存文本 {}", case["name"]);
    }
}

fn aliases(case: &Value) -> IndexMap<String, String> {
    case.get("aliases")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn snapshot_load_and_reset() {
    let contract = load_contract("units.json");
    for case in cases(&contract, "load") {
        let cache = Arc::new(MemorySnapshotCache::new());
        for (key, raw) in case["entries"].as_object().unwrap() {
            let bytes = if let Some(text) = raw.get("text") {
                text.as_str().unwrap().as_bytes().to_vec()
            } else {
                raw["hex"]
                    .as_str()
                    .unwrap()
                    .split_whitespace()
                    .map(|b| u8::from_str_radix(b, 16).unwrap())
                    .collect()
            };
            cache.insert_raw(key, bytes);
        }
        let store = SnapshotStore::new(cache, Arc::new(|| 0.0));
        store.configure_storage_aliases(aliases(case));
        let (data, ok) = store.load_checked(case["storage"].as_str().unwrap());
        assert_json(
            &format!("读取 {}", case["name"]),
            &json!({"data": data, "ok": ok}),
            &json!({"data": case["data"], "ok": case["ok"]}),
        );
    }
    for case in cases(&contract, "reset") {
        let cache = Arc::new(MemorySnapshotCache::new());
        for key in case["entries"].as_array().unwrap() {
            cache.insert_raw(key.as_str().unwrap(), b"{}".to_vec());
        }
        let store = SnapshotStore::new(cache.clone(), Arc::new(|| 0.0));
        store.configure_storage_aliases(aliases(case));
        let ok = store.reset(case["storage"].as_str().unwrap());
        assert_json(
            &format!("重置 {}", case["name"]),
            &json!({"ok": ok, "remaining": cache.keys()}),
            &json!({"ok": case["ok"], "remaining": case["remaining"]}),
        );
    }
}

#[test]
fn rescan_delays_and_default_filter() {
    let contract = load_contract("units.json");
    for case in cases(&contract, "rescan_delays") {
        let actual = watcher::parse_rescan_delays(case[0].as_str());
        assert_eq!(json!(actual), case[1], "重扫轮次 {case}");
    }
    for case in cases(&contract, "default_filter") {
        let actual = filter::default_filter(case[0].as_str().unwrap());
        assert_eq!(json!(actual), case[1], "默认过滤 {case}");
    }
}

fn plain_dispatcher(settings: MonitorSettings) -> TransferDispatcher {
    TransferDispatcher::new(
        DispatcherDeps {
            settings: fixed_settings(settings),
            history: Arc::new(FakeHistory::default()),
            admission: Arc::new(FakeIntake::default()),
            files: Arc::new(FakeFiles::new(false)),
            media_types: Arc::new(DirectoryMediaTypes::new(Arc::new(StaticConfig::default()))),
            clock: Clock::new(0.0).func(),
        },
        None,
    )
}

#[test]
fn candidates_and_bluray_paths() {
    let contract = load_contract("units.json");
    for case in cases(&contract, "candidates") {
        let mut overrides = Map::new();
        if !case["download_tmpext"].is_null() {
            overrides.insert(
                "DOWNLOAD_TMPEXT".to_owned(),
                case["download_tmpext"].clone(),
            );
        }
        let settings = monitor_settings(&Value::Object(overrides));
        let tmpext = settings.download_tmpext.clone();
        let dispatcher = plain_dispatcher(settings);
        dispatcher.set_all_exts(case["all_exts"].as_array().map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        }));
        for row in case["results"].as_array().unwrap() {
            let path = Path::new(row[0].as_str().unwrap());
            assert_eq!(
                json!(dispatcher.is_transfer_candidate_path(path)),
                row[1],
                "候选路径 {row}（{case}）"
            );
        }
        for row in case["tmp"].as_array().unwrap() {
            let path = Path::new(row[0].as_str().unwrap());
            assert_eq!(
                json!(paths::has_suffix_in(path, &tmpext)),
                row[1],
                "临时文件 {row}"
            );
        }
    }
    for case in cases(&contract, "bluray") {
        let path = Path::new(case["path"].as_str().unwrap());
        let actual = json!({
            "path": case["path"],
            "is_sub": paths::is_bluray_sub(path),
            "dir": paths::bluray_dir(path).map(|d| paths::posix(&d)),
            "src_file": dispatcher::build_transfer_src_path(path, false),
            "src_dir": dispatcher::build_transfer_src_path(path, true),
            "key_local": dispatcher::pending_key("local", path),
            "key_remote": dispatcher::pending_key("u115", path),
        });
        assert_json("蓝光路径", &actual, case);
    }
}

#[test]
fn media_type_and_directories() {
    let contract = load_contract("units.json");
    for case in cases(&contract, "media_type") {
        let storages = case.get("storages").cloned().unwrap_or(Value::Null);
        let results: Vec<Value> = case["queries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|query| {
                let storage = query[0].as_str().unwrap();
                let path = query[1].as_str().unwrap();
                let mtype = config::monitor_media_type(
                    &case["directories"],
                    &storages,
                    storage,
                    Path::new(path),
                );
                json!([
                    storage,
                    path,
                    mtype.map(mp_meta::identity::MediaType::as_str)
                ])
            })
            .collect();
        assert_json(
            &format!("媒体类型 {}", case["name"]),
            &json!(results),
            &case["results"],
        );
    }
    for case in cases(&contract, "directories") {
        let source = StaticConfig {
            directories: case["directories"].clone(),
            storages: case.get("storages").cloned().unwrap_or(Value::Null),
        };
        let snapshot = config::storage_snapshot(&source.storages());
        let dirs: Vec<Value> = config::download_dirs(&source.directories())
            .into_iter()
            .map(|d| config::bind_directory(&snapshot, d))
            .map(|d| {
                json!({
                    "name": d.conf.name,
                    "priority": d.conf.priority.unwrap_or(0),
                    "storage": d.conf.storage,
                    "download_path": d.conf.download_path,
                    "library_storage": d.conf.library_storage,
                    "library_path": d.conf.library_path,
                    "monitor_type": d.conf.monitor_type,
                    "monitor_mode": d.monitor_mode,
                    "media_type": d.conf.media_type,
                })
            })
            .collect();
        assert_json(
            &format!("目录配置 {}", case["name"]),
            &json!({
                "result": dirs,
                "aliases": snapshot.legacy_snapshot_aliases(),
                "references": snapshot.references(),
            }),
            &json!({
                "result": case["result"],
                "aliases": case["aliases"],
                "references": case["references"],
            }),
        );
    }
}

struct FakeHost {
    network: bool,
    limits: SystemLimits,
}

impl HostProbe for FakeHost {
    fn is_network_filesystem(&self, _directory: &Path) -> bool {
        self.network
    }

    fn system_limits(&self) -> SystemLimits {
        self.limits.clone()
    }
}

#[tokio::test]
async fn tips_and_mode_decisions() {
    let contract = load_contract("units.json");
    for (system, expected) in contract["tips"].as_object().unwrap() {
        assert_eq!(
            json!(syslimits::optimization_tips_for(system)),
            *expected,
            "优化建议 {system}"
        );
    }
    for case in cases(&contract, "decide") {
        let limits = &case["limits"];
        let host = FakeHost {
            network: case["network"].as_bool().unwrap(),
            limits: SystemLimits {
                max_user_watches: limits["max_user_watches"].as_i64().unwrap(),
                max_user_instances: limits["max_user_instances"].as_i64().unwrap(),
                warnings: limits["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect(),
            },
        };
        let files = FakeFiles::new(false);
        *files.counts.lock().unwrap() = case["counts"].clone();
        let decision = syslimits::decide_monitor_mode(
            Path::new("/watch"),
            case["mode"].as_str().unwrap(),
            case["fast_mode"].as_bool().unwrap(),
            &host,
            &files,
        )
        .await;
        let limits = decision.limits.map(|l| {
            json!({
                "max_user_watches": l.max_user_watches,
                "max_user_instances": l.max_user_instances,
                "warnings": l.warnings,
            })
        });
        assert_json(
            &format!("模式决策 {}", case["name"]),
            &json!({
                "result": [decision.use_polling, decision.reason, limits, decision.file_count],
                "counted": !files.take_calls().is_empty(),
            }),
            &json!({"result": case["result"], "counted": case["counted"]}),
        );
    }
}
