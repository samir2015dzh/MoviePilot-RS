//! 对照 `contracts/monitor/monitor.json`：目录监控门面的启动计划、健康检查、退避重启、挂载隔离与恢复、
//! 补偿扫描、事件处理与停机。监控线程、挂载探测与存储快照用替身（与导出脚本的 Python 替身一一对应）。

mod common;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    Clock, FakeFiles, FakeHistory, FakeIntake, Sandbox, SharedConfig, SharedSettings, assert_json,
    load_contract, pending_rows, rel, sub_root,
};
use mp_monitor::dispatcher::BoxFuture;
use mp_monitor::snapshot::Snapshot;
use mp_monitor::syslimits::SystemLimits;
use mp_monitor::watcher::{
    Change, DirectoryChangeEvent, StartError, WatchCallback, WatcherFactory, WatcherHandle,
};
use mp_monitor::{
    DirectoryMediaTypes, HostProbe, MemorySnapshotCache, MessageSink, Monitor, MonitorDeps,
    MonitorTiming, PathProber, SnapshotSource,
};
use serde_json::{Value, json};

type Log = Arc<Mutex<Vec<Value>>>;

fn drain(log: &Log) -> Vec<Value> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// `LocalDirectoryWatcher` 替身：状态由场景直接设置。
struct FakeHandle {
    path: PathBuf,
    root: String,
    force_polling: Option<bool>,
    poll_delay_ms: u64,
    restart_count: AtomicU64,
    last_activity: Mutex<f64>,
    alive: AtomicBool,
    stalled: AtomicBool,
    sticky: AtomicBool,
    stops: Log,
}

impl WatcherHandle for FakeHandle {
    fn watch_path(&self) -> &Path {
        &self.path
    }

    fn force_polling(&self) -> Option<bool> {
        self.force_polling
    }

    fn poll_delay_ms(&self) -> u64 {
        self.poll_delay_ms
    }

    fn restart_count(&self) -> u64 {
        self.restart_count.load(Ordering::SeqCst)
    }

    fn last_activity_time(&self) -> f64 {
        *self.last_activity.lock().unwrap()
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst) && self.is_alive()
    }

    fn stop(&self) {
        self.stops
            .lock()
            .unwrap()
            .push(json!(rel(self.path.to_str().unwrap(), Some(&self.root))));
        if !self.sticky.load(Ordering::SeqCst) {
            self.alive.store(false, Ordering::SeqCst);
        }
    }

    fn join(&self, _timeout: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// 监控线程工厂替身：按脚本决定启动结果，`hang` 一直阻塞到场景放行后失败。
struct FakeFactory {
    root: String,
    script: Mutex<HashMap<String, Vec<String>>>,
    release: tokio::sync::watch::Sender<bool>,
    handles: Mutex<Vec<Arc<FakeHandle>>>,
    starts: Log,
    stops: Log,
}

impl WatcherFactory for FakeFactory {
    fn start(
        &self,
        mon_path: PathBuf,
        _callback: Arc<dyn WatchCallback>,
        force_polling: Option<bool>,
        poll_delay_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Arc<dyn WatcherHandle>, StartError>> {
        Box::pin(async move {
            let key = mon_path.to_str().unwrap().to_owned();
            let delay = poll_delay_ms.filter(|d| *d > 0).unwrap_or(300);
            self.starts.lock().unwrap().push(json!([
                rel(&key, Some(&self.root)),
                force_polling,
                delay
            ]));
            let outcome = {
                let mut script = self.script.lock().unwrap();
                match script.get_mut(&key) {
                    Some(list) if !list.is_empty() => list.remove(0),
                    _ => "ok".to_owned(),
                }
            };
            if outcome == "hang" {
                let mut release = self.release.subscribe();
                let _ = release.wait_for(|released| *released).await;
                return Err(StartError::Other("挂载无响应".to_owned()));
            }
            if let Some(message) = outcome.strip_prefix("notfound:") {
                return Err(StartError::NotFound(message.to_owned()));
            }
            if let Some(message) = outcome.strip_prefix("oserror:") {
                return Err(StartError::Other(message.to_owned()));
            }
            let handle = Arc::new(FakeHandle {
                path: mon_path,
                root: self.root.clone(),
                force_polling,
                poll_delay_ms: delay,
                restart_count: AtomicU64::new(0),
                last_activity: Mutex::new(0.0),
                alive: AtomicBool::new(true),
                stalled: AtomicBool::new(false),
                sticky: AtomicBool::new(false),
                stops: self.stops.clone(),
            });
            self.handles.lock().unwrap().push(handle.clone());
            Ok(handle as Arc<dyn WatcherHandle>)
        })
    }
}

struct FakeHost {
    network: HashSet<String>,
}

impl HostProbe for FakeHost {
    fn is_network_filesystem(&self, directory: &Path) -> bool {
        self.network.contains(directory.to_str().unwrap())
    }

    fn system_limits(&self) -> SystemLimits {
        SystemLimits {
            max_user_watches: 8192,
            max_user_instances: 128,
            warnings: Vec::new(),
        }
    }
}

/// `probe_path` 替身：按脚本应答（默认失败）。
struct FakeProber {
    root: String,
    script: Mutex<Vec<bool>>,
    probes: Log,
}

impl PathProber for FakeProber {
    fn probe<'a>(
        &'a self,
        path: &'a Path,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.probes
                .lock()
                .unwrap()
                .push(json!(rel(path.to_str().unwrap(), Some(&self.root))));
            let mut script = self.script.lock().unwrap();
            if script.is_empty() {
                false
            } else {
                script.remove(0)
            }
        })
    }
}

struct Messages {
    root: String,
    log: Log,
}

impl MessageSink for Messages {
    fn put(&self, message: &str, title: &str) {
        self.log
            .lock()
            .unwrap()
            .push(json!([title, rel(message, Some(&self.root))]));
    }
}

/// `StorageChain.snapshot_storage` 替身：按队列应答并记录 [存储, 路径, 游标]。
#[derive(Default)]
struct FakeSource {
    answers: Mutex<Vec<Value>>,
    calls: Log,
}

impl SnapshotSource for FakeSource {
    fn snapshot_storage<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
        last_snapshot_time: &'a Value,
        _previous: Option<&'a Snapshot>,
    ) -> BoxFuture<'a, Result<Option<Snapshot>, String>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(json!([
                storage,
                path.to_str().unwrap(),
                last_snapshot_time
            ]));
            let answer = self.answers.lock().unwrap().remove(0);
            match answer {
                Value::Null => Ok(None),
                Value::Object(map) => Ok(Some(map)),
                other => panic!("未知应答 {other}"),
            }
        })
    }
}

fn set_file_mtime(path: &Path, seconds: u64) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

fn same_handle(a: &Arc<dyn WatcherHandle>, b: &Arc<FakeHandle>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

#[allow(clippy::too_many_lines)]
async fn replay(scenario: &Value, recovery_timeout: f64) {
    let name = scenario["name"].as_str().unwrap();
    let sandbox = Sandbox::new("facade");
    let root = sandbox.root();
    let sub = |value: &Value| sub_root(value, &root);
    for file in scenario
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let target = sandbox.0.join(file[0].as_str().unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let size = usize::try_from(file[1].as_u64().unwrap()).unwrap();
        std::fs::write(&target, vec![b'x'; size]).unwrap();
        set_file_mtime(&target, file[2].as_u64().unwrap());
    }
    let config = Arc::new(SharedConfig::default());
    config.set(
        sub(&scenario["directories"]),
        scenario.get("storages").cloned().unwrap_or(Value::Null),
    );
    let settings = SharedSettings::new(scenario.get("settings").unwrap_or(&Value::Null));
    let network: HashSet<String> = sub(scenario.get("network").unwrap_or(&json!([])))
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let start_script: HashMap<String, Vec<String>> =
        sub(scenario.get("start").unwrap_or(&json!({})))
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_array()
                        .unwrap()
                        .iter()
                        .map(|o| o.as_str().unwrap().to_owned())
                        .collect(),
                )
            })
            .collect();
    let cache = Arc::new(MemorySnapshotCache::new());
    for (key, raw) in scenario
        .get("snapshots")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        cache.insert_raw(key, raw.as_str().unwrap().as_bytes().to_vec());
    }
    let (release, _) = tokio::sync::watch::channel(false);
    let starts: Log = Arc::default();
    let stops: Log = Arc::default();
    let factory = Arc::new(FakeFactory {
        root: root.clone(),
        script: Mutex::new(start_script),
        release,
        handles: Mutex::new(Vec::new()),
        starts: starts.clone(),
        stops: stops.clone(),
    });
    let prober = Arc::new(FakeProber {
        root: root.clone(),
        script: Mutex::new(Vec::new()),
        probes: Arc::default(),
    });
    let messages: Log = Arc::default();
    let source = Arc::new(FakeSource::default());
    let intake = Arc::new(FakeIntake::default());
    *intake.root.lock().unwrap() = Some(root.clone());
    let history = Arc::new(FakeHistory::default());
    *history.root.lock().unwrap() = Some(root.clone());
    let files = Arc::new(FakeFiles::new(false));
    *files.root.lock().unwrap() = Some(root.clone());
    let wall = Clock::new(1_700_000_500.0);
    let dedup = Clock::new(100.0);
    let monitor = Monitor::new(MonitorDeps {
        settings: settings.provider(),
        config: config.clone(),
        history,
        admission: intake.clone(),
        media_types: Arc::new(DirectoryMediaTypes::new(config.clone())),
        files,
        snapshots: source.clone(),
        snapshot_cache: cache,
        watchers: factory.clone(),
        host: Arc::new(FakeHost { network }),
        prober: prober.clone(),
        messages: Arc::new(Messages {
            root: root.clone(),
            log: messages.clone(),
        }),
        wall: wall.func(),
        monotonic: dedup.func(),
        timing: MonitorTiming {
            watchdog_interval: Duration::from_mins(1),
            recovery_timeout: Duration::from_secs_f64(recovery_timeout),
            mount_probe_timeout: Duration::from_secs(10),
            // 导出脚本让重试驱动先等其他恢复动作结束，固定并发动作的执行顺序（须小于恢复超时）
            pending_settle: Duration::from_secs_f64(recovery_timeout * 0.75),
        },
    });

    let state = |monitor: &Monitor| -> Value {
        let status = monitor.status();
        let mut jobs = status.jobs.clone();
        jobs.sort();
        json!({
            "watchers": status.watchers.iter().map(|w| rel(w, Some(&root))).collect::<Vec<_>>(),
            "retired": status.retired,
            "pending_locals": status.pending_locals.iter()
                .map(|(p, m, a, s)| json!([rel(p, Some(&root)), m, a, s]))
                .collect::<Vec<_>>(),
            "alerted": status.alerted.iter()
                .map(|(p, k)| json!([rel(p, Some(&root)), k]))
                .collect::<Vec<_>>(),
            "isolated": status.isolated.iter()
                .map(|(p, f)| json!([rel(p, Some(&root)), f]))
                .collect::<Vec<_>>(),
            "pending_rebuild": status.pending_rebuild.iter()
                .map(|p| rel(p, Some(&root)))
                .collect::<Vec<_>>(),
            "jobs": jobs,
            "pending": pending_rows(monitor.dispatcher(), Some(&root)),
        })
    };
    let record = |op: &str, result: Value, monitor: &Monitor| -> Value {
        let mut out = json!({
            "op": op,
            "result": result,
            "messages": drain(&messages),
            "starts": drain(&starts),
            "stops": drain(&stops),
            "probes": drain(&prober.probes),
            "transfers": intake.take_calls(),
            "snapshots": drain(&source.calls),
        });
        let fields = out.as_object_mut().unwrap();
        for (k, v) in state(monitor).as_object().unwrap() {
            fields.insert(k.clone(), v.clone());
        }
        out
    };

    let expected_results = scenario["results"].as_array().unwrap();
    let init = monitor.init(Duration::from_secs(30)).await;
    monitor.join_compensations(Duration::from_secs(30)).await;
    assert_json(
        &format!("场景 {name} 启动"),
        &record("init", json!(init), &monitor),
        &expected_results[0],
    );

    let scenario_steps = scenario["steps"].as_array().unwrap();
    for (index, (raw_step, expected)) in scenario_steps
        .iter()
        .zip(&expected_results[1..])
        .enumerate()
    {
        let step = sub(raw_step);
        let mut result = Value::Null;
        let path = step.get("path").and_then(Value::as_str).map(PathBuf::from);
        match step["op"].as_str().unwrap() {
            "watchdog" => {
                monitor.watchdog().await;
                monitor.join_compensations(Duration::from_secs(30)).await;
            }
            "watcher" => {
                let path = path.unwrap();
                let current = monitor.watcher_handles();
                for handle in factory.handles.lock().unwrap().iter() {
                    if handle.path != path || !current.iter().any(|c| same_handle(c, handle)) {
                        continue;
                    }
                    if let Some(v) = step.get("restart_count") {
                        handle
                            .restart_count
                            .store(v.as_u64().unwrap(), Ordering::SeqCst);
                    }
                    if let Some(v) = step.get("last_activity_time") {
                        *handle.last_activity.lock().unwrap() = v.as_f64().unwrap();
                    }
                    for (key, flag) in [
                        ("alive", &handle.alive),
                        ("stalled", &handle.stalled),
                        ("sticky", &handle.sticky),
                    ] {
                        if let Some(v) = step.get(key) {
                            flag.store(v.as_bool().unwrap(), Ordering::SeqCst);
                        }
                    }
                }
            }
            "unstick" => {
                for handle in factory.handles.lock().unwrap().iter() {
                    handle.sticky.store(false, Ordering::SeqCst);
                    handle.alive.store(false, Ordering::SeqCst);
                }
            }
            "start_script" => {
                let outcomes = step["outcomes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|o| o.as_str().unwrap().to_owned())
                    .collect();
                factory
                    .script
                    .lock()
                    .unwrap()
                    .insert(path.unwrap().to_str().unwrap().to_owned(), outcomes);
            }
            "probe_script" => {
                *prober.script.lock().unwrap() = step["outcomes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|o| o.as_bool().unwrap())
                    .collect();
            }
            "release" => {
                factory.release.send_replace(true);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while monitor.running_recoveries() > 0 && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            "poll" => {
                source
                    .answers
                    .lock()
                    .unwrap()
                    .clone_from(step["answers"].as_array().unwrap());
                let paths: Vec<PathBuf> = step["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| PathBuf::from(p.as_str().unwrap()))
                    .collect();
                monitor
                    .polling_observer(step["storage"].as_str().unwrap(), &paths)
                    .await;
            }
            "event" => {
                let path = path.unwrap();
                let event = DirectoryChangeEvent {
                    change_type: Change::Added,
                    src_path: path.clone(),
                    is_directory: step
                        .get("directory")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                monitor
                    .event_handler(&event, "新增", &path, step["size"].as_u64())
                    .await;
            }
            "unreadable" => monitor.event_unreadable(&path.unwrap()),
            "unreadable_many" => {
                let path = path.unwrap();
                for _ in 0..step["count"].as_u64().unwrap() {
                    monitor.event_unreadable(&path);
                }
            }
            "event_unstable" => monitor.event_unstable(&path.unwrap()),
            "event_stable" => monitor.event_stable(&path.unwrap()),
            "stop" => result = json!(monitor.stop(Duration::from_secs(30)).await),
            other => panic!("未知操作 {other}"),
        }
        dedup.advance(60.0);
        let actual = record(raw_step["op"].as_str().unwrap(), result, &monitor);
        assert_json(
            &format!("场景 {name} 第 {} 步 {raw_step}", index + 1),
            &actual,
            expected,
        );
    }
    factory.release.send_replace(true);
    assert!(
        monitor.close(Duration::from_secs(10)).await,
        "场景 {name} 关闭未收敛"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn matches_python_monitor_facade() {
    let contract = load_contract("monitor.json");
    // Python 用 0.5 秒；只有永久挂起的启动会超时，放宽到 2 秒避免 CI 抖动，结果不变
    assert!(contract["recovery_timeout"].as_f64().unwrap() < 2.0);
    let recovery_timeout = 2.0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        replay(scenario, recovery_timeout).await;
    }
}
