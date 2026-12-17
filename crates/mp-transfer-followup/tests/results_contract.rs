//! 整理终态 `transfer.*` 结果事件契约回放（工单 #48）。
//!
//! `contracts/transfer_followup/results.json` 由 `scripts/export_transfer_followup_contract.py` 在 Python 版上
//! 导出：输入取自执行契约中每次已结算的执行回合（另有替换扩展名、去掉目标文件、目录源不是蓝光目录的变体），
//! 真实 `restore_planned_task`、`_durable_transfer_event`、`_transfer_result_payload`、`transfer_result_event_key`
//! 与 `snapshot_transfer_result` 给出主题、事件键与载荷。这里逐例比较，载荷按 JSON 文本（含键顺序）逐字节比较；
//! 另在一次性库上经 [`TransferResultEffects`] 暂存，核对 Outbox 行与重复事件键的唯一约束冲突。
//!
//! 数据库部分需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;

use std::path::PathBuf;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_history::HistoryClock;
use mp_history::transfer_history::TransferHistoryRow;
use mp_runtime::clock::ManualClock;
use mp_storage::FileItem;
use mp_transfer_exec::model::{SettlementResult, TerminalState};
use mp_transfer_exec::plan::PlanView;
use mp_transfer_exec::settlement::{
    SettlementCommand, SettlementEffects, SettlementEventContext, StagedSettlement,
};
use mp_transfer_exec::transferinfo::{TransferInfo, fileitem_from_json};
use mp_transfer_followup::results::{
    ResultExtensions, SettlementIdentity, TransferResultEffects, result_intent,
};
use serde_json::Value;

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_followup/results.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

fn extensions(doc: &Value) -> ResultExtensions {
    ResultExtensions {
        media: strings(&doc["extensions"]["media"]),
        subtitle: strings(&doc["extensions"]["subtitle"]),
        audio: strings(&doc["extensions"]["audio"]),
    }
}

fn context(case: &Value) -> SettlementEventContext {
    SettlementEventContext {
        plan: PlanView::parse(&case["checkpoint"]).unwrap(),
        fileitem: fileitem_from_json(&case["fileitem"]).unwrap(),
        transferinfo: TransferInfo::from_json(&case["transferinfo"]).unwrap(),
        overwrite_declined: case["overwrite_declined"].as_bool().unwrap(),
    }
}

fn identity(case: &Value) -> SettlementIdentity<'_> {
    SettlementIdentity {
        task_id: case["task_id"].as_str().unwrap(),
        history_id: i32::try_from(case["history_id"].as_i64().unwrap()).unwrap(),
        settlement_revision: i32::try_from(case["settlement_revision"].as_i64().unwrap()).unwrap(),
        outcome: case["outcome"].as_str().unwrap(),
    }
}

fn probe(case: &Value) -> impl Fn(&FileItem) -> bool {
    let bluray = case["bluray"].as_bool().unwrap();
    move |item: &FileItem| bluray && item.kind.as_deref() == Some("dir")
}

#[test]
fn result_events_match_python() {
    let doc = fixture();
    let exts = extensions(&doc);
    let cases = doc["cases"].as_array().unwrap();
    assert!(cases.len() >= 30, "用例数量异常");
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let event = context(case);
        let intent = result_intent(&event, identity(case), &exts, &probe(case)).unwrap();
        let expected = &case["expected"];
        match intent {
            None => assert!(
                expected["topic"].is_null(),
                "{name}: 应登记 {}",
                expected["topic"]
            ),
            Some(intent) => {
                assert_eq!(
                    Some(intent.topic.as_str()),
                    expected["topic"].as_str(),
                    "{name}"
                );
                assert_eq!(
                    Some(intent.event_key.as_str()),
                    expected["event_key"].as_str(),
                    "{name}"
                );
                let actual = serde_json::to_string(&Value::Object(intent.payload)).unwrap();
                let wanted = serde_json::to_string(&expected["payload"]).unwrap();
                assert_eq!(actual, wanted, "{name}: 载荷");
            }
        }
    }
}

fn staged(case: &Value) -> StagedSettlement {
    let id = identity(case);
    StagedSettlement {
        history: TransferHistoryRow {
            id: id.history_id,
            ..TransferHistoryRow::default()
        },
        command: SettlementCommand {
            task_id: id.task_id.to_owned(),
            lease_token: "lease".into(),
            execution_fingerprint: "0".repeat(64),
            outcome: if id.outcome == "failed" {
                TerminalState::Failed
            } else {
                TerminalState::Succeeded
            },
            error: None,
        },
        result: SettlementResult {
            history_id: id.history_id,
            settlement_revision: id.settlement_revision,
            pending_deleted: id.outcome != "failed",
            already_settled: false,
        },
        event: Some(context(case)),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effects_stage_outbox_in_settlement_transaction() {
    let doc = fixture();
    let case = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "movie_copy")
        .unwrap();
    let declined = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "overwrite_never_declined")
        .unwrap();
    let test_db = db::TestDb::create("followup_results").await;
    let pool = test_db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let now: Timestamp = "2026-08-27T01:30:00Z".parse().unwrap();
    let clock = HistoryClock::new(Arc::new(ManualClock::new(now)), TimeZone::UTC);
    let effects = TransferResultEffects::new(extensions(&doc), clock);

    let mut tx = pool.begin().await.unwrap();
    effects.stage(&mut tx, &staged(declined)).await.unwrap();
    effects.stage(&mut tx, &staged(case)).await.unwrap();
    tx.commit().await.unwrap();
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT event_key, topic, payload::text FROM outboxmessage ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 1, "覆盖裁定不覆盖不登记事件");
    let (key, topic, payload) = &rows[0];
    assert_eq!(key, case["expected"]["event_key"].as_str().unwrap());
    assert_eq!(topic, case["expected"]["topic"].as_str().unwrap());
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(&payload, &case["expected"]["payload"]);

    // 同一结算重复暂存是唯一约束冲突，交回结算按回执重放。
    let mut tx = pool.begin().await.unwrap();
    let error = effects.stage(&mut tx, &staged(case)).await.unwrap_err();
    assert!(error.is_unique_violation(), "{error}");
}
