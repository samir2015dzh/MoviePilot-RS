//! 工作流契约回放（`contracts/transfer_workflow/workflow.json`）：在相同的临时目录树与种子表行上调用
//! `do_transfer`（后台模式），送入整理队列的任务由探针记录；提交结果、入队任务的规划输入投影与请求参数、
//! 显式身份识别调用与表行规范化后与 Python `TransferChain._run_transfer_workflow` 的输出逐值一致。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{
    TempDir, assert_json_eq, build_sized_tree, clock, contract, denormalize, fresh_db,
    local_storage, media_from_spec, normalize, seed_table, table_rows,
};
use mp_history::retry::FailedRetryCache;
use mp_meta::{MediaType, MetaInfo, ParseOptions, ParseOptionsInput};
use mp_naming::{CategoryResolver, NamingSettings};
use mp_recognize::MediaInfo;
use mp_transfer::planner::build_planning_input;
use mp_transfer_flow::files::FileRules;
use mp_transfer_flow::format::EpisodeFormat;
use mp_transfer_flow::recognizer::{BoxFuture, FlowRecognizer, IdQuery, MetaQuery};
use mp_transfer_flow::workflow::{
    FlowConfig, FlowDeps, FlowEnv, FlowEnvSource, FlowTask, TransferFlow, TransferRequest,
};
use serde_json::{Map, Value, json};

fn strings(value: &Value) -> Vec<String> {
    serde_json::from_value(value.clone()).unwrap()
}

/// 识别替身：只按规范媒体标识返回契约中的固定结果，并记录调用参数。
struct FakeRecognizer {
    recognized: Map<String, Value>,
    calls: Mutex<Vec<Value>>,
}

impl FlowRecognizer for FakeRecognizer {
    fn recognize_by_meta<'a>(
        &'a self,
        _meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async { None })
    }

    fn recognize_media(&self, query: IdQuery) -> BoxFuture<'_, Option<MediaInfo>> {
        self.calls.lock().unwrap().push(json!({
            "media_id": query.media_id,
            "media_source": query.media_source,
            "mtype": query.mtype.map(MediaType::as_str),
        }));
        let media = self
            .recognized
            .get(&query.media_id)
            .and_then(media_from_spec);
        Box::pin(async move { media })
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

/// 契约中的系统配置与扩展名。
struct ContractEnv {
    system_config: Value,
    media: Vec<String>,
    subtitle: Vec<String>,
    audio: Vec<String>,
}

impl FlowEnvSource for ContractEnv {
    fn load(&self) -> BoxFuture<'_, Result<FlowEnv, String>> {
        let all: Vec<String> = [&self.media, &self.subtitle, &self.audio]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let env = FlowEnv::from_config(FlowConfig {
            directories: self.system_config["Directories"].clone(),
            storages: self.system_config["Storages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_object().unwrap().clone())
                .collect(),
            resolver: CategoryResolver::new(None),
            naming: NamingSettings {
                movie_rename_format: String::new(),
                tv_rename_format: String::new(),
                default_sub: None,
                media_extensions: self.media.clone(),
                subtitle_extensions: self.subtitle.clone(),
                audio_extensions: self.audio.clone(),
                instance_name: "contract-host".into(),
            },
            exclude_words: self.system_config["TransferExcludeWords"].clone(),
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

/// Python `_task_record`：规划输入投影与队列任务的请求参数。
fn task_record(task: &FlowTask, accepted: bool, root: &str) -> Value {
    let input = build_planning_input(&task.task, None).unwrap();
    let t = &task.task;
    normalize(
        &json!({
            "planning_input": Value::Object(input.to_payload()),
            "manual": t.manual,
            "background": t.background,
            "preview": t.preview,
            "downloader": t.downloader,
            "download_hash": t.download_hash,
            "username": t.username,
            "admission_task_id": t.admission_task_id(),
            "accepted": accepted,
        }),
        root,
    )
}

fn apply_args(request: &mut TransferRequest, args: &Map<String, Value>) {
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
    let flag = |key: &str| args.get(key).and_then(Value::as_bool);
    request.report_results = flag("report_results").unwrap_or(false);
    request.skip_success = flag("skip_success").unwrap_or(false);
    request.manual = flag("manual").unwrap_or(false);
    request.sync_extra_files = flag("sync_extra_files").unwrap_or(false);
    request.min_filesize = args
        .get("min_filesize")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    request.season = args.get("season").and_then(Value::as_i64);
    request.transfer_type = text("transfer_type");
    request.scrape = flag("scrape");
    request.library_type_folder = flag("library_type_folder");
    request.library_category_folder = flag("library_category_folder");
    request.media_source = text("media_source");
    request.media_id = text("media_id");
    request.mtype = text("mtype").and_then(|t| MediaType::from_zh(&t));
    request.downloader = text("downloader");
    request.download_hash = text("download_hash");
    request.target_storage = text("target_storage");
    request.target_path = text("target_path");
    request.epformat = args
        .get("epformat")
        .and_then(Value::as_object)
        .map(EpisodeFormat::from_json);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn workflow_matches_python() {
    let doc = contract("workflow.json");
    let temp = TempDir::new("mp-transfer-flow-wf-");
    let root = temp.root();
    build_sized_tree(
        &temp.0,
        doc["tree"].as_array().unwrap(),
        doc["tree_mtime"].as_f64().unwrap(),
    );
    let (_db, pool) = fresh_db("t50_workflow").await;
    for table in [
        "transferhistory",
        "transferpending",
        "downloadhistory",
        "downloadfiles",
    ] {
        seed_table(&pool, table, &denormalize(&doc["seed"][table], &root)).await;
    }
    let env = Arc::new(ContractEnv {
        system_config: denormalize(&doc["system_config"], &root),
        media: strings(&doc["media_extensions"]),
        subtitle: strings(&doc["subtitle_extensions"]),
        audio: strings(&doc["audio_extensions"]),
    });
    let storage = local_storage();
    for scenario in doc["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let accept = scenario["queue"].as_bool().unwrap();
        let queued = Arc::new(Mutex::new(Vec::new()));
        let recognizer = Arc::new(FakeRecognizer {
            recognized: doc["recognized"].as_object().unwrap().clone(),
            calls: Mutex::new(Vec::new()),
        });
        let probe_root = root.clone();
        let probe_queue = queued.clone();
        let (_manual, history_clock) = clock();
        let flow = TransferFlow::new(FlowDeps {
            pool: pool.clone(),
            clock: history_clock,
            owner_id: "contract-owner".into(),
            storage: storage.clone(),
            rules: FileRules {
                media_exts: env.media.clone(),
                subtitle_exts: env.subtitle.clone(),
                audio_exts: env.audio.clone(),
                unfinished_exts: Vec::new(),
            }
            .into(),
            recognizer: recognizer.clone(),
            env: env.clone(),
            retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
            effects: None,
            followup: None,
            scrape: None,
            queue_probe: Some(Arc::new(move |task: &FlowTask| {
                probe_queue
                    .lock()
                    .unwrap()
                    .push(task_record(task, accept, &probe_root));
                accept
            })),
        });
        let source = Path::new(&root).join(scenario["source"].as_str().unwrap());
        let fileitem = storage.get_item(&source).await.unwrap().unwrap();
        assert_json_eq(
            &normalize(&fileitem.to_json().unwrap(), &root),
            &scenario["fileitem"],
            &format!("{name} 源文件项"),
        );
        let mut request = TransferRequest::new(fileitem);
        let args = denormalize(&scenario["args"], &root);
        let args = Value::Object(
            args.as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| {
                    let v = match v {
                        Value::String(s) => Value::String(s.replace("{root}", &root)),
                        other => other.clone(),
                    };
                    (k.clone(), v)
                })
                .collect(),
        );
        apply_args(&mut request, args.as_object().unwrap());
        let result = flow.do_transfer_local(request, None).await.unwrap();
        let actual = normalize(
            &json!({"success": result.success, "payload": result.payload}),
            &root,
        );
        assert_json_eq(&actual, &scenario["result"], &format!("{name} 提交结果"));
        let queued = Value::Array(queued.lock().unwrap().clone());
        assert_json_eq(&queued, &scenario["queued"], &format!("{name} 入队任务"));
        let calls = Value::Array(recognizer.calls.lock().unwrap().clone());
        assert_json_eq(
            &calls,
            &scenario["recognize_calls"],
            &format!("{name} 识别调用"),
        );
    }
    for table in ["transferhistory", "transferpending"] {
        let rows: Vec<Value> = table_rows(&pool, table)
            .await
            .iter()
            .map(|row| normalize(row, &root))
            .collect();
        assert_json_eq(
            &Value::Array(rows),
            &doc["rows_after"][table],
            &format!("{table} 表行"),
        );
    }
}
