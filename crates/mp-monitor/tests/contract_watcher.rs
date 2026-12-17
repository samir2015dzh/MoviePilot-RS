//! 对照 `contracts/monitor/watcher.json`：在临时目录上回放变化派发、新增目录展开与延迟重扫、
//! 文件稳定性队列，以及监控循环的退避重启。

mod common;

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use common::{Clock, Sandbox, SharedSettings, assert_json, load_contract, rel};
use mp_monitor::watcher::{
    Change, ChangeSet, DirectoryChangeEvent, StopWait, WatchCallback, WatchCore, run_loop,
};
use serde_json::{Value, json};

struct Recorder {
    root: String,
    events: Mutex<Vec<Value>>,
}

impl Recorder {
    fn rel(&self, path: &Path) -> String {
        rel(path.to_str().unwrap(), Some(&self.root))
    }
}

impl WatchCallback for Recorder {
    fn event_handler(
        &self,
        event: &DirectoryChangeEvent,
        text: &str,
        event_path: &Path,
        file_size: u64,
    ) {
        self.events.lock().unwrap().push(json!([
            "handler",
            event.change_type as u8,
            self.rel(&event.src_path),
            event.is_directory,
            text,
            self.rel(event_path),
            file_size
        ]));
    }

    fn event_unreadable(&self, event_path: &Path) {
        let path = self.rel(event_path);
        self.events
            .lock()
            .unwrap()
            .push(json!(["unreadable", path]));
    }

    fn event_unstable(&self, event_path: &Path) {
        let path = self.rel(event_path);
        self.events.lock().unwrap().push(json!(["unstable", path]));
    }

    fn event_stable(&self, event_path: &Path) {
        let path = self.rel(event_path);
        self.events.lock().unwrap().push(json!(["stable", path]));
    }
}

fn change(kind: &Value) -> Change {
    match kind.as_u64().unwrap() {
        1 => Change::Added,
        2 => Change::Modified,
        3 => Change::Deleted,
        other => panic!("未知变化 {other}"),
    }
}

fn tree(root: &Path) -> Vec<Value> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            out.push(path.clone());
            if path.is_dir() {
                walk(&path, out);
            }
        }
    }
    let mut paths = Vec::new();
    walk(root, &mut paths);
    // Python `sorted(Path)` 按路径组件比较，与 `PathBuf` 的 `Ord` 相同
    paths.sort();
    paths
        .iter()
        .map(|p| {
            let relative = p.strip_prefix(root).unwrap().to_str().unwrap().to_owned();
            let kind = if p.is_dir() {
                json!("dir")
            } else {
                json!(fs::metadata(p).unwrap().len())
            };
            json!([relative, kind])
        })
        .collect()
}

#[allow(clippy::too_many_lines)]
fn replay_scenario(scenario: &Value) {
    let name = scenario["name"].as_str().unwrap();
    let sandbox = Sandbox::new("watch");
    let root = sandbox.root();
    let settings = SharedSettings::new(scenario.get("settings").unwrap_or(&Value::Null));
    let clock = Clock::new(1000.0);
    let wall = Clock::new(1_700_000_000.0);
    let recorder = Arc::new(Recorder {
        root: root.clone(),
        events: Mutex::new(Vec::new()),
    });
    let mut core = WatchCore::new(
        sandbox.0.clone(),
        recorder.clone(),
        settings.provider(),
        clock.func(),
        wall.func(),
        scenario["threaded"].as_bool().unwrap(),
    );
    let steps = scenario["steps"].as_array().unwrap();
    let results = scenario["results"].as_array().unwrap();
    for (index, (step, expected)) in steps.iter().zip(results).enumerate() {
        let target = step
            .get("path")
            .and_then(Value::as_str)
            .map(|p| sandbox.0.join(p));
        match step["op"].as_str().unwrap() {
            "write" => {
                let target = target.unwrap();
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                let size = usize::try_from(step["size"].as_u64().unwrap()).unwrap();
                fs::write(&target, vec![b'x'; size]).unwrap();
                if let Some(ns) = step.get("mtime_ns").and_then(Value::as_u64) {
                    let file = fs::File::options().write(true).open(&target).unwrap();
                    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(ns))
                        .unwrap();
                }
            }
            "mkdir" => fs::create_dir_all(target.unwrap()).unwrap(),
            "mkdir_many" => {
                for i in 0..step["count"].as_u64().unwrap() {
                    let prefix = step["prefix"].as_str().unwrap();
                    fs::create_dir(sandbox.0.join(format!("{prefix}{i:03}"))).unwrap();
                }
            }
            "remove" => {
                let target = target.unwrap();
                if target.is_dir() {
                    fs::remove_dir_all(&target).unwrap();
                } else {
                    fs::remove_file(&target).unwrap();
                }
            }
            "changes" => {
                let changes: ChangeSet = step["changes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| {
                        (
                            PathBuf::from(format!("{root}/{}", c[1].as_str().unwrap())),
                            change(&c[0]),
                        )
                    })
                    .collect();
                core.handle_changes(&changes);
            }
            "changes_many" => {
                let prefix = step["prefix"].as_str().unwrap();
                let changes: ChangeSet = (0..step["count"].as_u64().unwrap())
                    .map(|i| {
                        (
                            PathBuf::from(format!("{root}/{prefix}{i:03}")),
                            Change::Added,
                        )
                    })
                    .collect();
                core.handle_changes(&changes);
            }
            "advance" => clock.advance(step["seconds"].as_f64().unwrap()),
            "rescan" => core.process_pending_rescans(),
            "stability" => core.process_pending_stability(),
            "settings" => {
                let mut overrides = step.as_object().unwrap().clone();
                overrides.remove("op");
                settings.update(&overrides);
            }
            other => panic!("未知操作 {other}"),
        }
        let rel_path = |p: &Path| rel(p.to_str().unwrap(), Some(&root));
        // 重扫队列按路径排序比较（Python 的登记顺序取决于集合迭代顺序）
        let mut rescans: Vec<Value> = core
            .pending_rescans()
            .into_iter()
            .map(|(path, round, due, failures, seen)| {
                json!([rel_path(&path), round, due, failures, seen])
            })
            .collect();
        rescans.sort_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
        let stability: Vec<Value> = core
            .pending_stability()
            .into_iter()
            .map(|(path, kind, checks, due, warned)| {
                json!([rel_path(&path), kind as u8, checks, due, warned])
            })
            .collect();
        let events = std::mem::take(&mut *recorder.events.lock().unwrap());
        let actual = json!({
            "events": events,
            "rescans": if rescans.len() <= 20 { json!(rescans) } else { json!(rescans.len()) },
            "stability": stability,
        });
        assert_json(
            &format!("场景 {name} 第 {index} 步 {step}"),
            &actual,
            expected,
        );
    }
    assert_json(
        &format!("场景 {name} 最终目录"),
        &json!(tree(&sandbox.0)),
        &scenario["tree"],
    );
}

#[test]
fn matches_python_watcher_dispatch() {
    let contract = load_contract("watcher.json");
    for scenario in contract["scenarios"].as_array().unwrap() {
        replay_scenario(scenario);
    }
}

struct FakeStop<'a> {
    flag: &'a Cell<bool>,
    clock: &'a Clock,
    waits: &'a RefCell<Vec<u64>>,
    stop_on_wait: Option<usize>,
}

impl StopWait for FakeStop<'_> {
    fn is_set(&self) -> bool {
        self.flag.get()
    }

    fn wait(&self, seconds: u64) -> bool {
        self.waits.borrow_mut().push(seconds);
        #[allow(clippy::cast_precision_loss)]
        self.clock.advance(seconds as f64);
        if self.stop_on_wait == Some(self.waits.borrow().len()) {
            self.flag.set(true);
        }
        self.flag.get()
    }
}

#[test]
fn matches_python_restart_backoff() {
    let contract = load_contract("watcher.json");
    for scenario in contract["runs"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let clock = Clock::new(1000.0);
        let flag = Cell::new(false);
        let waits = RefCell::new(Vec::new());
        let stop = FakeStop {
            flag: &flag,
            clock: &clock,
            waits: &waits,
            stop_on_wait: scenario
                .get("stop_on_wait")
                .and_then(Value::as_u64)
                .map(|n| usize::try_from(n).unwrap()),
        };
        let stop_in_run = scenario
            .get("stop_in_run")
            .and_then(Value::as_u64)
            .map(|n| usize::try_from(n).unwrap());
        let mut script: Vec<Value> = scenario["runs"].as_array().unwrap().clone();
        let mut calls: Vec<Value> = Vec::new();
        let restart_count = AtomicU64::new(0);
        let last_activity = Cell::new(0.0);
        let mark = || last_activity.set(clock.now());
        let mut run_watch = |force_polling: Option<bool>| -> Result<(), String> {
            calls.push(json!([force_polling, clock.now()]));
            let entry = script.remove(0);
            clock.advance(entry[0].as_f64().unwrap());
            if stop_in_run == Some(calls.len()) {
                flag.set(true);
            }
            match entry[1].as_str() {
                Some(error) => Err(error.to_owned()),
                None => Ok(()),
            }
        };
        run_loop(
            Path::new("/watch"),
            scenario["force_polling"].as_bool(),
            &stop,
            &clock.func(),
            &restart_count,
            &mark,
            &mut run_watch,
        );
        assert_json(
            &format!("退避场景 {name}"),
            &json!({
                "calls": calls,
                "waits": waits.borrow().clone(),
                "restart_count": restart_count.load(Ordering::SeqCst),
                "last_activity": last_activity.get(),
            }),
            &json!({
                "calls": scenario["calls"],
                "waits": scenario["waits"],
                "restart_count": scenario["restart_count"],
                "last_activity": scenario["last_activity"],
            }),
        );
    }
}
