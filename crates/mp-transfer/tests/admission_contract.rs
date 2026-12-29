//! 持久准入仓储的契约回放（`contracts/transfer/admission.json`）。
//!
//! 导出脚本在临时库上按固定时钟与按序令牌（第 n 次 `uuid4()` 为 `UUID(int=n)`）执行 Python
//! `TransactionalTransferAdmissionRepository` 的一串操作：准入、claim、续租、释放、检查点、规划
//! 失败、注销、批量恢复、显式重做与旧类型别名，中间穿插直接改表的 SQL 与整表快照。这里在
//! 新临时库上以相同时钟与令牌重放，逐步比较返回值或错误、快照与最终表行，以及令牌抽取次数。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{assert_json_eq, at, contract, error_json, fresh_db, manual_clock, pending_rows};
use mp_transfer::admission::{AdmitRequest, TransferAdmissions};
use mp_transfer::error::TransferResult;
use mp_transfer::model::{TransferAdmission, TransferPlanCheckpoint, TransferPlanningInput};
use mp_transfer::tokens::SequentialTokens;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;

fn admission_json(admission: Option<&TransferAdmission>) -> Value {
    admission.map_or(Value::Null, TransferAdmission::to_json)
}

fn text<'a>(op: &'a Value, key: &str) -> Option<&'a str> {
    op.get(key).and_then(Value::as_str)
}

fn outcome<T>(result: TransferResult<T>, project: impl FnOnce(T) -> Value) -> Value {
    match result {
        Ok(value) => project(value),
        Err(error) => error_json(&error),
    }
}

#[tokio::test]
async fn admission_repository_matches_python() {
    let document = contract("admission.json");
    let (_db, pool) = fresh_db("adm").await;
    let (manual, clock) = manual_clock();
    let tokens = Arc::new(SequentialTokens::new());
    let repo = TransferAdmissions::with_tokens(pool.clone(), clock, tokens.clone());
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
        let task_id = lease.as_ref().map_or_else(
            || {
                text(op, "task_id").map_or_else(
                    || {
                        text(op, "task")
                            .and_then(|name| tasks.get(name))
                            .cloned()
                            .unwrap_or_default()
                    },
                    str::to_owned,
                )
            },
            |lease| lease.task_id.clone(),
        );
        let token = text(op, "token")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .or_else(|| lease.as_ref().and_then(|l| l.lease_token.clone()))
            .unwrap_or_default();
        let lease_seconds = op.get("lease_seconds").and_then(Value::as_i64).unwrap_or(0);
        let actual = match kind {
            "admit" => {
                if let Some(source) = text(op, "task_id_from") {
                    tokens.push_forced(tasks[source].clone());
                }
                let input = TransferPlanningInput::from_payload(&op["input"]).unwrap();
                let legacy: Vec<String> = op
                    .get("legacy_storages")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let result = repo
                    .admit(AdmitRequest {
                        storage: text(op, "storage").unwrap(),
                        src_path: text(op, "src_path").unwrap(),
                        planning_input: &input,
                        replace_inactive: op
                            .get("replace_inactive")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        legacy_storages: &legacy,
                    })
                    .await;
                if let (Ok(admission), Some(name)) = (&result, text(op, "as")) {
                    tasks.insert(name.to_owned(), admission.task_id.clone());
                }
                outcome(result, |a| a.to_json())
            }
            "get_task_id" => outcome(
                repo.get_task_id_by_identity(
                    text(op, "storage").unwrap(),
                    text(op, "src_path").unwrap(),
                )
                .await,
                |id| id.map_or(Value::Null, Value::String),
            ),
            "claim_task" => {
                let result = repo
                    .claim_task(&task_id, text(op, "owner").unwrap(), lease_seconds)
                    .await;
                if let (Ok(Some(admission)), Some(name)) = (&result, text(op, "as")) {
                    leases.insert(name.to_owned(), admission.clone());
                }
                outcome(result, |a| admission_json(a.as_ref()))
            }
            "claim_recoverable" => {
                let limit = usize::try_from(op["limit"].as_i64().unwrap()).unwrap();
                let result = repo
                    .claim_recoverable(text(op, "owner").unwrap(), limit, lease_seconds, &[])
                    .await;
                if let Ok(claimed) = &result {
                    for (i, admission) in claimed.iter().enumerate() {
                        let name = format!("{}.{i}", text(op, "as").unwrap_or_default());
                        leases.insert(name, admission.clone());
                    }
                }
                outcome(result, |claimed| {
                    Value::Array(claimed.iter().map(TransferAdmission::to_json).collect())
                })
            }
            "heartbeat" => outcome(repo.heartbeat(&task_id, &token, lease_seconds).await, |a| {
                admission_json(a.as_ref())
            }),
            "release_claim" => outcome(
                repo.release_claim(&task_id, &token, text(op, "error"))
                    .await,
                Value::Bool,
            ),
            "record_enqueue_failure" => outcome(
                repo.record_enqueue_failure(&task_id, text(op, "error").unwrap())
                    .await,
                |()| Value::Null,
            ),
            "checkpoint_plan" => {
                let checkpoint = TransferPlanCheckpoint::from_payload(&op["checkpoint"]).unwrap();
                let fingerprint = TransferPlanningInput::from_payload(&op["fingerprint_of"])
                    .unwrap()
                    .fingerprint();
                outcome(
                    repo.checkpoint_plan(&task_id, &token, &fingerprint, &checkpoint)
                        .await,
                    |a| a.to_json(),
                )
            }
            "record_planning_failure" => outcome(
                repo.record_planning_failure(&task_id, &token, text(op, "error").unwrap())
                    .await,
                |()| Value::Null,
            ),
            "abandon_unstarted" => {
                outcome(repo.abandon_unstarted(&task_id, &token).await, |n| json!(n))
            }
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
            "snapshot" => Value::Array(pending_rows(&pool).await),
            other => panic!("未知操作 {other}"),
        };
        assert_json_eq(&actual, expected, &format!("第 {index} 步 {kind}"));
    }
    assert_json_eq(
        &Value::Array(pending_rows(&pool).await),
        &document["rows"],
        "最终表行",
    );
    assert_eq!(
        json!(tokens.count()),
        document["tokens_used"],
        "令牌抽取次数"
    );
}
