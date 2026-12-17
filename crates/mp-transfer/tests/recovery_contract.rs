//! 失败任务恢复操作的契约回放（`contracts/transfer/recovery.json`）。
//!
//! 导出脚本在临时库上按固定时钟执行 Python `TransactionalTransferExecutionRepository` 的执行快照、
//! `ai_takeover_rejection`、人工身份授权与未记账异常隔离，中间穿插直接改表的 SQL 与快照（含步骤表）。
//! 这里在新临时库上以相同时钟与令牌重放，逐步比较返回值或错误、快照与最终表行。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{assert_json_eq, at, contract, error_json, fresh_db, manual_clock, query_rows};
use mp_transfer::admission::{AdmitRequest, TransferAdmissions};
use mp_transfer::error::TransferResult;
use mp_transfer::model::{TransferAdmission, TransferPlanningInput};
use mp_transfer::recovery::TransferRecoveryRepository;
use mp_transfer::tokens::SequentialTokens;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

const PENDING_SQL: &str = "SELECT id, task_id, storage, src_path, created_at, state, updated_at, \
     last_error, input_version, planning_input::text AS planning_input, input_fingerprint, \
     checkpoint_version, checkpoint_payload::text AS checkpoint_payload, planned_at, lease_owner, \
     lease_token, lease_expires_at, heartbeat_at, attempt_count, execution_state, retry_generation, \
     retry_count, retry_due_at, execution_version, execution_payload::text AS execution_payload, \
     execution_fingerprint, manual_identity_authorization::text AS manual_identity_authorization, \
     settlement_revision, terminal_history_id, manual_review_revision FROM transferpending ORDER BY id";
const STEP_SQL: &str = "SELECT id, task_id, operation_id, checkpoint_fingerprint, ordinal, phase, \
     kind, state, attempt_token, attempt_count, intent_version, intent_payload::text AS intent_payload, \
     result_version, result_payload::text AS result_payload, last_error, prepared_at, started_at, \
     completed_at, updated_at FROM transferexecutionstep ORDER BY id";

async fn rows(pool: &PgPool) -> Value {
    json!({"pending": query_rows(pool, PENDING_SQL).await, "steps": query_rows(pool, STEP_SQL).await})
}

fn text<'a>(op: &'a Value, key: &str) -> Option<&'a str> {
    op.get(key).and_then(Value::as_str)
}

fn int(op: &Value, key: &str) -> i32 {
    i32::try_from(op[key].as_i64().unwrap()).unwrap()
}

fn outcome<T>(result: TransferResult<T>, project: impl FnOnce(T) -> Value) -> Value {
    match result {
        Ok(value) => project(value),
        Err(error) => error_json(&error),
    }
}

#[tokio::test]
async fn recovery_operations_match_python() {
    let document = contract("recovery.json");
    let (_db, pool) = fresh_db("rec").await;
    let (manual, clock) = manual_clock();
    let tokens = Arc::new(SequentialTokens::new());
    let admissions = TransferAdmissions::with_tokens(pool.clone(), clock.clone(), tokens.clone());
    let repo = TransferRecoveryRepository::new(pool.clone(), clock);
    let ops = document["ops"].as_array().unwrap();
    let expected = document["results"].as_array().unwrap();
    assert_eq!(ops.len(), expected.len());

    let mut tasks: HashMap<String, String> = HashMap::new();
    let mut leases: HashMap<String, TransferAdmission> = HashMap::new();
    for (index, (op, expected)) in ops.iter().zip(expected).enumerate() {
        if let Some(seconds) = op.get("at").and_then(Value::as_f64) {
            manual.set(at(seconds));
        }
        let kind = text(op, "op").unwrap();
        let lease = text(op, "ref").and_then(|name| leases.get(name)).cloned();
        // `task_id` 可以显式为 null（旧历史没有关联任务）。
        let task_id: Option<String> = match (&lease, op.get("task_id")) {
            (Some(lease), _) => Some(lease.task_id.clone()),
            (None, Some(value)) => value.as_str().map(str::to_owned),
            (None, None) => text(op, "task").and_then(|name| tasks.get(name)).cloned(),
        };
        let token = text(op, "token")
            .map(str::to_owned)
            .or_else(|| lease.as_ref().and_then(|l| l.lease_token.clone()))
            .unwrap_or_default();
        let actual = match kind {
            "admit" => {
                let input = TransferPlanningInput::from_payload(&op["input"]).unwrap();
                let admission = admissions
                    .admit(AdmitRequest {
                        storage: text(op, "storage").unwrap(),
                        src_path: text(op, "src_path").unwrap(),
                        planning_input: &input,
                        replace_inactive: false,
                        legacy_storages: &[],
                    })
                    .await
                    .unwrap();
                tasks.insert(
                    text(op, "as").unwrap().to_owned(),
                    admission.task_id.clone(),
                );
                admission.to_json()
            }
            "claim_task" => {
                let admission = admissions
                    .claim_task(
                        task_id.as_deref().unwrap(),
                        text(op, "owner").unwrap(),
                        op["lease_seconds"].as_i64().unwrap(),
                    )
                    .await
                    .unwrap();
                if let Some(admission) = &admission {
                    leases.insert(text(op, "as").unwrap().to_owned(), admission.clone());
                }
                admission
                    .as_ref()
                    .map_or(Value::Null, TransferAdmission::to_json)
            }
            "get_snapshot" => outcome(
                repo.get_snapshot(task_id.as_deref().unwrap()).await,
                |snapshot| snapshot.map_or(Value::Null, |s| s.asdict()),
            ),
            "ai_takeover" => outcome(
                repo.ai_takeover_rejection(int(op, "history_id"), task_id.as_deref())
                    .await,
                |reason| reason.map_or(Value::Null, |r| Value::String(r.to_owned())),
            ),
            "grant" => {
                let task_id = task_id.unwrap();
                let target = if op["pad"].as_bool() == Some(true) {
                    format!("  {task_id}\t")
                } else {
                    task_id
                };
                outcome(
                    repo.grant_manual_identity_authorization(
                        int(op, "history_id"),
                        &target,
                        int(op, "settlement_revision"),
                    )
                    .await,
                    Value::Bool,
                )
            }
            "isolate" => outcome(
                admissions
                    .isolate_unhandled_failure(
                        task_id.as_deref().unwrap(),
                        &token,
                        text(op, "error").unwrap(),
                    )
                    .await,
                Value::Bool,
            ),
            "sql" => {
                let mut sql = text(op, "sql").unwrap().to_owned();
                for (name, id) in &tasks {
                    sql = sql.replace(&format!("{{task:{name}}}"), id);
                }
                let sql = sql.replace("{{}}", "{}");
                let done = sqlx::query(AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .unwrap();
                json!(done.rows_affected())
            }
            "snapshot" => rows(&pool).await,
            other => panic!("未知操作 {other}"),
        };
        assert_json_eq(&actual, expected, &format!("第 {index} 步 {kind}"));
    }
    assert_json_eq(&rows(&pool).await, &document["rows"], "最终表行");
    assert_eq!(
        json!(tokens.count()),
        document["tokens_used"],
        "令牌抽取次数"
    );
}
