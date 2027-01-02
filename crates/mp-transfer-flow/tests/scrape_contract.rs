//! 整理批次的刮削事件契约回放（`contracts/transfer_scrape/transfer_scrape.json`，工单 #113）：每个场景在相同的
//! 目录树上依次执行整理请求、工作线程、重启与取消，成功通知入队、批次释放与 `metadata.scrape` 载荷的顺序和内容
//! 与 Python `TransferChain` 逐条一致，并且事件载荷可以还原成刮削请求。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    TempDir, assert_json_eq, build_sized_tree, clock, denormalize, fresh_db, local_storage,
    media_from_spec, normalize, table_rows,
};
use mp_history::retry::FailedRetryCache;
use mp_meta::{MetaInfo, ParseOptions, ParseOptionsInput};
use mp_naming::{CategoryResolver, NamingSettings};
use mp_recognize::MediaInfo;
use mp_transfer::planner::build_planning_input;
use mp_transfer_exec::executor::{SettledTask, TransferFollowup};
use mp_transfer_flow::candidates::ContinueFn;
use mp_transfer_flow::files::FileRules;
use mp_transfer_flow::recognizer::{BoxFuture, FlowRecognizer, IdQuery, MetaQuery};
use mp_transfer_flow::scrape::{ScrapeEvent, event_from_payload, event_payload};
use mp_transfer_flow::workflow::{
    FlowConfig, FlowDeps, FlowEnv, FlowEnvSource, FlowTask, QueueProbe, TransferFlow,
    TransferRequest,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::{Notify, watch};

type Record = Arc<Mutex<Vec<Value>>>;

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_scrape/transfer_scrape.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 识别替身：按文件名解析出的名称查表。后台场景关上 `gate`，等请求都提交后再放行，与导出脚本“先入队再启动
/// 工作线程”的顺序一致。
struct NameRecognizer {
    media: Map<String, Value>,
    gate: watch::Receiver<bool>,
    entered: Arc<Notify>,
}

impl FlowRecognizer for NameRecognizer {
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        let media = self
            .media
            .get(meta.name().as_str())
            .and_then(media_from_spec);
        let mut gate = self.gate.clone();
        self.entered.notify_one();
        Box::pin(async move {
            gate.wait_for(|open| *open).await.unwrap();
            media
        })
    }

    fn recognize_media(&self, _query: IdQuery) -> BoxFuture<'_, Option<MediaInfo>> {
        Box::pin(async { None })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: i64,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }
}

/// 成功通知聚合器的记录器；入队条件与生产实现相同（有目标文件且目录开启通知）。
struct Followup(Record);

impl TransferFollowup for Followup {
    fn settled<'a>(
        &'a self,
        _task_id: &'a str,
        settled: &'a SettledTask,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let info = &settled.transferinfo;
        if info.success && info.target_item.is_some() && info.need_notify == Some(true) {
            let batch = settled.transfer_batch_id.is_some();
            self.0
                .lock()
                .unwrap()
                .push(json!({"op": "notify", "batch": batch, "loop": !batch}));
        }
        Box::pin(async {})
    }

    fn release_batch(&self, _batch_id: &str, notification_debounce: bool) {
        self.0
            .lock()
            .unwrap()
            .push(json!({"op": "release", "loop": notification_debounce}));
    }
}

#[derive(Clone)]
struct Extensions {
    media: Vec<String>,
    subtitle: Vec<String>,
    audio: Vec<String>,
}

struct Env {
    directories: Value,
    storages: Vec<Map<String, Value>>,
    extensions: Extensions,
}

impl FlowEnvSource for Env {
    fn load(&self) -> BoxFuture<'_, Result<FlowEnv, String>> {
        let Extensions {
            media,
            subtitle,
            audio,
        } = self.extensions.clone();
        let all = [media.clone(), subtitle.clone(), audio.clone()].concat();
        // 命名模板取缺省配置（同导出环境）。
        let settings = mp_config::Settings::load_with(
            mp_config::Environment::new([(
                "CONFIG_DIR",
                std::env::temp_dir().to_string_lossy().into_owned(),
            )]),
            Vec::new(),
        )
        .unwrap();
        let env = FlowEnv::from_config(FlowConfig {
            directories: self.directories.clone(),
            storages: self.storages.clone(),
            resolver: CategoryResolver::new(None),
            naming: NamingSettings::from_settings(&settings, "contract-host"),
            exclude_words: json!([]),
            parse_options: ParseOptions::from_input(ParseOptionsInput {
                media_exts: Some(all),
                ..ParseOptionsInput::default()
            }),
            scrape_follow_tmdb: true,
            max_failed_retries: 3,
        });
        Box::pin(async move { Ok(env) })
    }
}

/// 一个场景的固定部分；重启时用同样的依赖重新装配整理链。
struct World {
    pool: PgPool,
    root: String,
    env: Arc<Env>,
    media: Map<String, Value>,
    retry_cache: &'static FailedRetryCache,
    record: Record,
    gate: watch::Sender<bool>,
    /// 识别开始时通知。
    entered: Arc<Notify>,
}

impl World {
    fn flow(&self) -> Arc<TransferFlow> {
        self.flow_with(self.record.clone(), None)
    }

    fn flow_with(&self, record: Record, probe: Option<QueueProbe>) -> Arc<TransferFlow> {
        let (_manual, history_clock) = clock();
        let Extensions {
            media,
            subtitle,
            audio,
        } = self.env.extensions.clone();
        let root = self.root.clone();
        Arc::new(TransferFlow::new(FlowDeps {
            pool: self.pool.clone(),
            clock: history_clock,
            owner_id: mp_transfer_flow::workflow::new_owner_id(),
            storage: local_storage(),
            rules: FileRules {
                media_exts: media,
                subtitle_exts: subtitle,
                audio_exts: audio,
                unfinished_exts: Vec::new(),
            }
            .into(),
            recognizer: Arc::new(NameRecognizer {
                media: self.media.clone(),
                gate: self.gate.subscribe(),
                entered: self.entered.clone(),
            }),
            env: self.env.clone(),
            retry_cache: self.retry_cache,
            effects: None,
            followup: Some(Arc::new(Followup(record.clone()))),
            scrape: Some(Arc::new(move |mut payload: Value| {
                assert_round_trip(&payload);
                mask(&mut payload["fileitem"]);
                record
                    .lock()
                    .unwrap()
                    .push(json!({"op": "scrape", "payload": normalize(&payload, &root)}));
            })),
            queue_probe: probe,
        }))
    }

    /// 等到队列处理完，且持久登记都已结算（`pending` 为假时只等到有事件）。
    async fn idle(&self, flow: &TransferFlow, pending: bool) -> bool {
        for _ in 0..1200 {
            let left = if pending {
                // 失败结算的登记保留为终态，供手动重试。
                let rows = table_rows(&self.pool, "transferpending").await;
                rows.iter()
                    .filter(|row| row["terminal_history_id"].is_null())
                    .count()
            } else {
                usize::from(self.record.lock().unwrap().is_empty())
            };
            if left == 0 && flow.queued_count() == 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

/// 目标目录的时间由本次整理产生（导出脚本 `_mask`）。
fn mask(fileitem: &mut Value) {
    for key in ["modify_time", "modify_time_ns", "change_time_ns"] {
        if fileitem.get(key).is_some_and(|value| !value.is_null()) {
            fileitem[key] = json!("<time>");
        }
    }
}

/// 载荷还原成刮削请求后再生成载荷，内容不变。
fn assert_round_trip(payload: &Value) {
    let event = event_from_payload(payload);
    let restored = payload["meta"].get("_explicit_episodes") == Some(&Value::Null);
    let again = ScrapeEvent {
        meta: event.meta,
        mediainfo: event.mediainfo,
        fileitem: event.fileitem.unwrap(),
        file_list: event.file_list,
        overwrite: event.overwrite,
    };
    let again = event_payload(&again, restored);
    assert_json_eq(&again, payload, "载荷还原");
}

fn request(item: mp_storage::FileItem, args: &Map<String, Value>) -> TransferRequest {
    let mut request = TransferRequest::new(item);
    for (key, value) in args {
        let text = || value.as_str().map(str::to_owned);
        match key.as_str() {
            "background" => request.background = value.as_bool().unwrap(),
            "manual" => request.manual = value.as_bool().unwrap(),
            "preview" => request.preview = value.as_bool().unwrap(),
            "scrape" => request.scrape = value.as_bool(),
            "target_storage" => request.target_storage = text(),
            "target_path" => request.target_path = text(),
            "transfer_type" => request.transfer_type = text(),
            other => panic!("未处理的参数 {other}"),
        }
    }
    request
}

/// 依次执行场景步骤，返回各步结果与结束时仍打开的批次数。
#[allow(clippy::too_many_lines)]
async fn run(world: &World, steps: &[Value], pending: bool) -> (Vec<Value>, usize) {
    let mut flow = world.flow();
    flow.start(1);
    let mut results = Vec::new();
    let mut detached = false;
    for (index, step) in steps.iter().enumerate() {
        let mut result = Value::Null;
        match step["op"].as_str().unwrap() {
            "transfer" => {
                let queued = steps[index..].iter().any(|step| step["op"] == "worker");
                world.gate.send_replace(!queued);
                let source = PathBuf::from(&world.root).join(step["source"].as_str().unwrap());
                let item = local_storage().get_item(&source).await.unwrap().unwrap();
                let args = denormalize(&step["args"], &world.root);
                let request = request(item, args.as_object().unwrap());
                let (jobs, record) = (flow.clone(), world.record.clone());
                let callback: Option<ContinueFn> = match step["cancel"].as_str() {
                    Some("registered") => Some(Arc::new(move || jobs.jobs().pending_total() == 0)),
                    Some("notified") => Some(Arc::new(move || record.lock().unwrap().is_empty())),
                    _ => None,
                };
                let next = steps[index + 1..].first();
                let outcome = if detached || next.is_some_and(|next| next["op"] == "restart") {
                    let taken: Arc<Mutex<Vec<FlowTask>>> = Arc::default();
                    let sink = taken.clone();
                    let probe: QueueProbe = Arc::new(move |task: &FlowTask| {
                        sink.lock().unwrap().push(task.clone());
                        true
                    });
                    // 重启前没有执行的请求：只留下持久登记，未结束的批次随进程丢弃。
                    let record = if detached {
                        world.record.clone()
                    } else {
                        Record::default()
                    };
                    let builder = world.flow_with(record, Some(probe));
                    let outcome = builder.do_transfer(request, callback).await.unwrap();
                    let tasks: Vec<FlowTask> = taken.lock().unwrap().drain(..).collect();
                    for mut task in tasks {
                        if detached {
                            // 与恢复回放的任务相同：不带批次标识。
                            task.transfer_batch_id = None;
                            assert!(Box::pin(flow.put_to_queue(task)).await.unwrap());
                        } else {
                            builder
                                .leases()
                                .admit_transfer(&mut task.task, None, |task| {
                                    build_planning_input(task, None)
                                })
                                .await
                                .unwrap();
                            builder.leases().release_task(&task.task, None).await;
                        }
                    }
                    outcome
                } else {
                    flow.do_transfer(request, callback).await.unwrap()
                };
                let cancelled = outcome.payload.as_str().is_some_and(|m| m.contains("取消"));
                result = json!({"success": outcome.success, "cancelled": cancelled});
            }
            "worker" => {
                world.gate.send_replace(true);
                if !world.idle(&flow, pending).await {
                    flow.close().await;
                    panic!("第 {index} 步：整理队列未在期限内完成");
                }
            }
            "restart" => {
                flow.close().await;
                flow = world.flow();
                flow.start(1);
            }
            "detached" => detached = true,
            "lose_leases" => {
                for id in flow.leases().owned_task_ids() {
                    let token = flow.leases().owned_token(&id).unwrap();
                    flow.leases().forget(&id, &token);
                }
            }
            other => panic!("未处理的步骤 {other}"),
        }
        results.push(result);
    }
    let left = flow.open_batches().len();
    flow.close().await;
    (results, left)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batches_and_events_match_python() {
    let doc = contract();
    let strings = |key: &str| -> Vec<String> { serde_json::from_value(doc[key].clone()).unwrap() };
    let extensions = Extensions {
        media: strings("media_extensions"),
        subtitle: strings("subtitle_extensions"),
        audio: strings("audio_extensions"),
    };
    let (_db, pool) = fresh_db("t113_scrape").await;
    for scenario in doc["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        println!("场景 {name}");
        sqlx::query("TRUNCATE transferhistory, transferpending RESTART IDENTITY CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        let temp = TempDir::new("mp-transfer-flow-scrape-");
        build_sized_tree(
            &temp.0,
            scenario["tree"].as_array().unwrap(),
            doc["tree_mtime"].as_f64().unwrap(),
        );
        let world = World {
            pool: pool.clone(),
            root: temp.root(),
            env: Arc::new(Env {
                directories: json!([denormalize(&scenario["directory"], &temp.root())]),
                storages: serde_json::from_value(doc["storages"].clone()).unwrap(),
                extensions: extensions.clone(),
            }),
            media: doc["media"].as_object().unwrap().clone(),
            retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
            record: Arc::default(),
            gate: watch::channel(true).0,
            entered: Arc::default(),
        };
        let steps = scenario["steps"].as_array().unwrap();
        let recovers = steps.iter().any(|step| step["op"] == "lose_leases");
        let (results, left) = Box::pin(run(&world, steps, !recovers)).await;
        let expected: Vec<Value> = steps.iter().map(|step| step["result"].clone()).collect();
        assert_json_eq(&json!(results), &json!(expected), &format!("{name} 结果"));
        assert_eq!(left, scenario["left"], "{name} 遗留批次");
        let events: Vec<Value> = steps
            .iter()
            .flat_map(|step| step["events"].as_array().unwrap().clone())
            .collect();
        let mut record = world.record.lock().unwrap().clone();
        if recovers {
            // 导出时不起恢复调度；这里取不到租约的任务随即被回放，之后的事件都不属于批次。
            for event in record.split_off(events.len()) {
                assert_ne!(event["op"], "release", "{name} 重复释放");
                assert_ne!(event["batch"], true, "{name} 回放的任务带批次");
            }
        }
        assert_json_eq(
            &Value::Array(record),
            &Value::Array(events),
            &format!("{name} 事件"),
        );
        if recovers {
            continue;
        }
        let histories: Vec<Value> = table_rows(&pool, "transferhistory")
            .await
            .iter()
            .map(|row| json!({"src": row["src"], "status": row["status"]}))
            .collect();
        assert_json_eq(
            &normalize(&Value::Array(histories), &temp.root()),
            &scenario["histories"],
            &format!("{name} 整理历史"),
        );
    }
}

/// 停机：已领取的任务整理完，未领取的留下持久登记；批次随内存丢弃，既不释放也不发刮削事件（已完成的那一集不会补发，
/// 与 Python 相同）。下次启动后回放的任务按作业直接发出事件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_discards_batches_and_replays_directly() {
    let doc = contract();
    let scenario = doc["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|scenario| scenario["name"] == "season_sync")
        .unwrap();
    let strings = |key: &str| -> Vec<String> { serde_json::from_value(doc[key].clone()).unwrap() };
    let (_db, pool) = fresh_db("t113_stop").await;
    let temp = TempDir::new("mp-transfer-flow-stop-");
    build_sized_tree(
        &temp.0,
        &scenario["tree"].as_array().unwrap()[..2],
        doc["tree_mtime"].as_f64().unwrap(),
    );
    let world = World {
        pool: pool.clone(),
        root: temp.root(),
        env: Arc::new(Env {
            directories: json!([denormalize(&scenario["directory"], &temp.root())]),
            storages: serde_json::from_value(doc["storages"].clone()).unwrap(),
            extensions: Extensions {
                media: strings("media_extensions"),
                subtitle: strings("subtitle_extensions"),
                audio: strings("audio_extensions"),
            },
        }),
        media: doc["media"].as_object().unwrap().clone(),
        retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
        record: Arc::default(),
        gate: watch::channel(false).0,
        entered: Arc::default(),
    };
    let flow = world.flow();
    flow.start(1);
    let item = local_storage()
        .get_item(&temp.0.join("downloads/Show.S01"))
        .await
        .unwrap()
        .unwrap();
    let outcome = flow
        .do_transfer(TransferRequest::new(item), None)
        .await
        .unwrap();
    assert!(outcome.success);
    assert_eq!(flow.open_batches().len(), 1);
    // 第一集停在识别上时开始停机，随后放行。
    world.entered.notified().await;
    let closing = tokio::spawn({
        let flow = flow.clone();
        async move { flow.close().await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    world.gate.send_replace(true);
    closing.await.unwrap();
    assert!(flow.open_batches().is_empty(), "停机后仍有批次");
    let stopped = world.record.lock().unwrap().clone();
    assert_eq!(
        stopped,
        vec![json!({"op": "notify", "batch": true, "loop": false})]
    );
    assert_eq!(table_rows(&pool, "transferpending").await.len(), 1);

    let next = world.flow();
    next.start(1);
    let settled = world.idle(&next, true).await;
    next.close().await;
    assert!(settled, "回放未在期限内完成");
    let record = world.record.lock().unwrap().split_off(1);
    assert_eq!(record.len(), 2, "{record:?}");
    assert_eq!(
        record[0],
        json!({"op": "notify", "batch": false, "loop": true})
    );
    assert_eq!(
        record[1]["payload"]["file_list"],
        json!(["<root>/library/电视剧/Show (2025)/Season 1/Show - S01E02 - 第 2 集.mkv"])
    );
}
