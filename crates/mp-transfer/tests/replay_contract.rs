//! 启动回放的契约回放（`contracts/transfer/replay.json`）。
//!
//! 导出脚本在临时库与临时目录树上按固定时钟准入 12 条登记（planned、`provider_pending`、带上下文与
//! 旧入口 accepted、队列拒绝、源文件消失、带步骤证据、蓝光目录、远端存储、投影损坏、他人租约），
//! 然后运行 Python `TransferChain.__replay_pending`，记录送入队列的任务、旧入口参数、本进程持有的
//! 租约与最终表行。这里以相同输入在新临时库上运行 `TransferReplayer::replay_pending` 并逐项比较。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use common::{
    TempDir, assert_json_eq, at, build_tree, contract, denormalize, fresh_db, manual_clock,
    normalize, pending_rows,
};
use mp_transfer::admission::{AdmitRequest, TransferAdmissions};
use mp_transfer::codec::fingerprint;
use mp_transfer::lease::TransferLeases;
use mp_transfer::model::{TransferPlanCheckpoint, TransferPlanningInput};
use mp_transfer::replay::{LegacyReplay, ReplaySink, TransferReplayer};
use mp_transfer::snapshot::{media_to_dict, meta_kind_name, meta_to_dict};
use mp_transfer::task::TransferTask;
use mp_transfer::tokens::SequentialTokens;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

fn text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |v| Value::String(v.to_owned()))
}

fn flag(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Bool)
}

/// 导出脚本 `_task_dict`。
fn task_dict(task: &TransferTask) -> Value {
    let episodes: Vec<Value> = task
        .episodes_info
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(Value::Object)
        .collect();
    json!({
        "fileitem": task.fileitem.to_json().unwrap(),
        "meta": task.meta.as_ref().map_or(Value::Null, |meta| Value::Object(meta_to_dict(meta))),
        "meta_kind": task.meta.as_ref().map_or(Value::Null, |meta| json!(meta_kind_name(meta))),
        "mediainfo": task
            .mediainfo
            .as_ref()
            .map_or(Value::Null, |media| Value::Object(media_to_dict(media))),
        "mtype": task.mtype.map_or(Value::Null, |kind| json!(kind.as_str())),
        "media_source": text(task.media_source.as_deref()),
        "media_id": text(task.media_id.as_deref()),
        "target_directory": task.target_directory.clone().map_or(Value::Null, Value::Object),
        "target_storage": text(task.target_storage.as_deref()),
        "target_path": text(task.target_path.as_deref()),
        "transfer_type": text(task.transfer_type.as_deref()),
        "scrape": flag(task.scrape),
        "library_type_folder": flag(task.library_type_folder),
        "library_category_folder": flag(task.library_category_folder),
        "episodes_info": episodes,
        "username": text(task.username.as_deref()),
        "downloader": text(task.downloader.as_deref()),
        "download_hash": text(task.download_hash.as_deref()),
        "manual": flag(task.manual),
        "background": flag(task.background),
        "preview": flag(task.preview),
        "admission_task_id": text(task.admission_task_id()),
        "lease_owner": text(task.lease_owner()),
        "lease_token": text(task.lease_token()),
        "planning_input": task
            .planning_input()
            .map_or(Value::Null, |input| Value::Object(input.to_payload())),
        "plan_checkpoint": task
            .plan_checkpoint()
            .map_or(Value::Null, |checkpoint| Value::Object(checkpoint.to_payload())),
        "planning_context_restored": task.planning_context_restored(),
    })
}

/// 已知差异：Python `meta.to_dict()` 在属性被赋值过时带 `_explicit_episodes: null`，
/// Rust 只在非空时输出；比较前去掉值为 null 的该键。
fn strip_null_explicit(value: &mut Value) {
    if let Some(meta) = value
        .pointer_mut("/task/meta")
        .and_then(Value::as_object_mut)
        && meta.get("_explicit_episodes").is_some_and(Value::is_null)
    {
        meta.remove("_explicit_episodes");
    }
}

/// 记录回放下游收到的任务；按登记的设定接收或拒绝。
struct RecordingSink {
    leases: TransferLeases,
    root: String,
    specs: HashMap<String, Value>,
    events: Mutex<Vec<Value>>,
}

impl ReplaySink for RecordingSink {
    async fn queue(&self, task: TransferTask) -> bool {
        let spec = &self.specs[task.admission_task_id().unwrap()];
        let accepted = spec["queue"].as_bool().unwrap_or(true);
        self.events.lock().unwrap().push(json!({
            "kind": "queue",
            "task": normalize(&task_dict(&task), &self.root),
            "accepted": accepted,
        }));
        accepted
    }

    async fn legacy(&self, request: LegacyReplay) {
        let admission = &request.admission;
        let spec = &self.specs[&admission.task_id];
        let mut kwargs = Map::new();
        kwargs.insert("fileitem".into(), request.fileitem.to_json().unwrap());
        kwargs.insert("recovery_admission".into(), json!(admission.task_id));
        kwargs.extend(request.kwargs.to_json().unwrap());
        self.events.lock().unwrap().push(json!({
            "kind": "legacy",
            "kwargs": normalize(&Value::Object(kwargs), &self.root),
        }));
        if spec["legacy_enqueue"].as_bool().unwrap_or(true) {
            self.leases.mark_queued(
                &admission.task_id,
                admission.lease_token.as_deref().unwrap(),
            );
        }
    }
}

/// 导出脚本 `_normalized_rows`：根目录写成 `<root>`，与载荷一致的输入指纹换成规范化载荷的指纹。
async fn normalized_rows(pool: &PgPool, root: &str) -> Value {
    let rows = pending_rows(pool).await;
    Value::Array(
        rows.into_iter()
            .map(|mut row| {
                let payload: Value =
                    serde_json::from_str(row["planning_input"].as_str().unwrap()).unwrap();
                if row["input_fingerprint"].as_str()
                    == Some(fingerprint(payload.as_object().unwrap()).as_str())
                {
                    let normalized = normalize(&payload, root);
                    row["input_fingerprint"] = json!(fingerprint(normalized.as_object().unwrap()));
                }
                normalize(&row, root)
            })
            .collect(),
    )
}

async fn execute(pool: &PgPool, sql: &'static str, task_id: &str) {
    sqlx::query(sql).bind(task_id).execute(pool).await.unwrap();
}

#[tokio::test]
async fn startup_replay_matches_python() {
    let document = contract("replay.json");
    let temp = TempDir::new("mp-transfer-replay-");
    let root = temp.root();
    build_tree(
        &temp.0,
        document["tree"].as_array().unwrap(),
        1_700_000_000.0,
    );
    let (_db, pool) = fresh_db("rpl").await;
    let (manual, clock) = manual_clock();
    let tokens = Arc::new(SequentialTokens::new());
    let admissions = TransferAdmissions::with_tokens(pool.clone(), clock, tokens.clone());

    let specs = document["rows_spec"].as_array().unwrap();
    let setup = document["setup"].as_array().unwrap();
    let mut by_task = HashMap::new();
    for (index, (spec, entry)) in specs.iter().zip(setup).enumerate() {
        manual.set(at(f64::from(u32::try_from(index).unwrap())));
        // 导出脚本的源文件项大小固定为 1；目录项在规范化快照中被遮盖为 `<dir_size>`。
        let mut payload = denormalize(&entry["planning_input"], &root);
        if payload["source_fileitem"]["size"] == "<dir_size>" {
            payload["source_fileitem"]["size"] = json!(1);
        }
        let input = TransferPlanningInput::from_payload(&payload).unwrap();
        let src_path = denormalize(&entry["src_path"], &root);
        let admission = admissions
            .admit(AdmitRequest {
                storage: entry["storage"].as_str().unwrap(),
                src_path: src_path.as_str().unwrap(),
                planning_input: &input,
                replace_inactive: false,
                legacy_storages: &[],
            })
            .await
            .unwrap();
        assert_eq!(admission.task_id, entry["task_id"].as_str().unwrap());
        let task_id = admission.task_id;
        if !entry["checkpoint"].is_null() {
            let claimed = admissions
                .claim_task(&task_id, "planner", 60)
                .await
                .unwrap()
                .unwrap();
            let token = claimed.lease_token.unwrap();
            let checkpoint =
                TransferPlanCheckpoint::from_payload(&denormalize(&entry["checkpoint"], &root))
                    .unwrap();
            admissions
                .checkpoint_plan(&task_id, &token, &input.fingerprint(), &checkpoint)
                .await
                .unwrap();
            admissions
                .release_claim(&task_id, &token, None)
                .await
                .unwrap();
        }
        if spec["step"].as_bool() == Some(true) {
            execute(
                &pool,
                "INSERT INTO transferexecutionstep (task_id, operation_id, checkpoint_fingerprint, \
                 ordinal, phase, kind, state, attempt_count, intent_version, intent_payload, \
                 prepared_at, updated_at) VALUES ($1, 'op-1', 'fp', 0, 'planning', 'reject', \
                 'prepared', 0, 1, '{}', '2026-08-27 10:00:00.000000', '2026-08-27 18:00:00')",
                &task_id,
            )
            .await;
        }
        if spec["corrupt"].as_bool() == Some(true) {
            execute(
                &pool,
                "UPDATE transferpending SET input_fingerprint = 'bad' WHERE task_id = $1",
                &task_id,
            )
            .await;
        }
        if spec["leased"].as_bool() == Some(true) {
            execute(
                &pool,
                "UPDATE transferpending SET lease_owner = 'other', lease_token = 'other-token', \
                 lease_expires_at = '2026-08-27 11:00:00.000000' WHERE task_id = $1",
                &task_id,
            )
            .await;
        }
        by_task.insert(task_id, spec.clone());
    }

    manual.set(at(100.0));
    let leases = TransferLeases::new(admissions, "replay-owner");
    let sink = RecordingSink {
        leases: leases.clone(),
        root: root.clone(),
        specs: by_task,
        events: Mutex::new(Vec::new()),
    };
    let replayer = TransferReplayer::new(leases.clone(), sink, specs.len() - 1);
    let queued = replayer.replay_pending(&AtomicBool::new(false)).await;

    let mut events = replayer.sink().events.lock().unwrap().clone();
    let mut expected = document["events"].as_array().unwrap().clone();
    assert_eq!(events.len(), expected.len(), "事件数");
    for (index, (actual, expected)) in events.iter_mut().zip(&mut expected).enumerate() {
        strip_null_explicit(actual);
        strip_null_explicit(expected);
        assert_json_eq(actual, expected, &format!("第 {index} 个事件"));
    }
    assert_eq!(
        queued,
        document["owned_leases"].as_array().unwrap().len(),
        "入队数"
    );
    assert_eq!(json!(leases.owned_task_ids()), document["owned_leases"]);
    assert_json_eq(
        &normalized_rows(&pool, &root).await,
        &document["rows"],
        "最终表行",
    );
    assert_eq!(
        json!(tokens.count()),
        document["tokens_used"],
        "令牌抽取次数"
    );
}
