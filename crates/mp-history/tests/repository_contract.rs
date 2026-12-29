//! 仓储层契约回放（工单 #45）。
//!
//! `contracts/history/repository.json` 由 `scripts/export_history_contract.py` 在 Python 版上导出：每个场景先清空
//! 七张整理相关表并写入种子行，再依次调用真实的 `SQLAlchemy` 模型类方法、`*Oper` 与事务适配器，记录每步结果
//! （记录以主键表示，异常记为类别与文案），最后记录七张表全部列的 `::text` 原文。这里在临时库上做同样的
//! 准备，按操作名调用 `mp-history` 的对应函数，逐步比较结果，再逐行逐列比较表内容。
//!
//! 另含纯函数样例（失败阶段识别、清理状态投影）、租约 CAS 并发竞争测试与重新规划的有意差异。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_history::aiqueue::{AiQueueItem, AiQueueRepository, Settlement};
use mp_history::feedback::{classify_transfer_failure, cleanup_update_fields};
use mp_history::pending::{Admission, ClaimRequest};
use mp_history::receipt::ReceiptAppend;
use mp_history::recovery::{self, ReplanRequest};
use mp_history::transfer_history::TransferHistoryWrite;
use mp_history::{
    HistoryClock, HistoryError, TransferRecovery, download_history, pending, query, receipt, step,
    transfer_history,
};
use mp_runtime::clock::ManualClock;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};
use support::TestDb;

const TABLES: [&str; 7] = [
    "transferhistory",
    "downloadhistory",
    "downloadfiles",
    "transferpending",
    "transferexecutionstep",
    "transfersettlementreceipt",
    "transferaiqueue",
];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/history/repository.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn clock(contract: &Value) -> HistoryClock {
    let now: Timestamp = contract["now"].as_str().unwrap().parse().unwrap();
    let tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
    HistoryClock::new(Arc::new(ManualClock::new(now)), tz)
}

// ---------------------------------------------------------------------------
// 种子与快照（与导出脚本 `_reset`、`_snapshot` 相同）
// ---------------------------------------------------------------------------

/// 契约里有的列及其类型，按名称排序。
async fn columns(pool: &PgPool, table: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT column_name::text, data_type::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 AND column_name = ANY($2) ORDER BY column_name",
    )
    .bind(table)
    .bind(support::contract_columns(pool, table).await)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// 种子值统一按文本写入：布尔为 `true`/`false`，JSON 按 Python `json.dumps` 默认格式。
fn seed_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(flag) => Some(flag.to_string()),
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(_) | Value::Object(_) => Some(mp_core::pyjson::dumps_default(value)),
    }
}

async fn reset(pool: &PgPool, seed: &Value) {
    for table in TABLES.iter().rev() {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
    }
    for table in TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
    for table in TABLES {
        let Some(rows) = seed.get(table).and_then(Value::as_array) else {
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let types: Map<String, Value> = columns(pool, table)
            .await
            .into_iter()
            .map(|(name, kind)| (name, Value::String(kind)))
            .collect();
        for row in rows {
            let row = row.as_object().unwrap();
            let names: Vec<&String> = row.keys().collect();
            let values: Vec<String> = names
                .iter()
                .enumerate()
                .map(|(i, name)| format!("CAST(${} AS {})", i + 1, types[*name].as_str().unwrap()))
                .collect();
            let sql = format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                names
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                values.join(", ")
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for name in &names {
                query = query.bind(seed_text(&row[*name]));
            }
            query.execute(pool).await.unwrap();
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn snapshot(pool: &PgPool) -> Map<String, Value> {
    let mut out = Map::new();
    for table in TABLES {
        let names: Vec<String> = columns(pool, table)
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let select = names
            .iter()
            .map(|n| format!("\"{n}\"::text"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {select} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        let rows: Vec<Value> = rows
            .iter()
            .map(|row| {
                let mut object = Map::new();
                for (i, name) in names.iter().enumerate() {
                    let value: Option<String> = row.try_get(i).unwrap();
                    object.insert(name.clone(), value.map_or(Value::Null, Value::String));
                }
                Value::Object(object)
            })
            .collect();
        out.insert(table.to_owned(), Value::Array(rows));
    }
    out
}

// ---------------------------------------------------------------------------
// 参数读取
// ---------------------------------------------------------------------------

fn s<'a>(args: &'a Value, key: &str) -> &'a str {
    args[key]
        .as_str()
        .unwrap_or_else(|| panic!("参数 {key} 不是字符串"))
}

fn opt_s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn int(args: &Value, key: &str) -> i64 {
    args[key]
        .as_i64()
        .unwrap_or_else(|| panic!("参数 {key} 不是整数"))
}

fn i32_(args: &Value, key: &str) -> i32 {
    i32::try_from(int(args, key)).unwrap()
}

fn strings(args: &Value, key: &str) -> Vec<String> {
    args[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

fn opt_string(values: &Map<String, Value>, key: &str) -> Option<String> {
    values.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn json_or(values: &Map<String, Value>, key: &str, default: Value) -> Value {
    values.get(key).cloned().unwrap_or(default)
}

/// 契约操作的关键字参数对应的完整写入值。
///
/// 生产调用方（`TransferHistoryWrite.to_payload()`）总是给出全部列；契约样例省略的列按 ORM 列缺省补齐：
/// 两个文件快照缺省 `{}`、`files` 缺省 `[]`、`status` 缺省真、`auto_paused` 缺省假，其余为 `NULL`。
fn history_write(values: &Map<String, Value>) -> TransferHistoryWrite {
    let mut write = TransferHistoryWrite::new(values["src"].as_str().unwrap());
    write.src_storage = opt_string(values, "src_storage");
    write.src_fileitem = Some(json_or(values, "src_fileitem", json!({})));
    write.dest = opt_string(values, "dest");
    write.dest_storage = opt_string(values, "dest_storage");
    write.dest_fileitem = Some(json_or(values, "dest_fileitem", json!({})));
    write.mode = opt_string(values, "mode");
    write.media_type = opt_string(values, "type");
    write.media_category_id = opt_string(values, "media_category_id");
    write.category = opt_string(values, "category");
    write.classification_rule_id = opt_string(values, "classification_rule_id");
    write.classification_policy_revision = values
        .get("classification_policy_revision")
        .and_then(Value::as_i64)
        .map(|v| i32::try_from(v).unwrap());
    write.classification_source = opt_string(values, "classification_source");
    write.title = opt_string(values, "title");
    write.year = opt_string(values, "year");
    write.media_source = opt_string(values, "media_source");
    write.media_id = opt_string(values, "media_id");
    write.seasons = opt_string(values, "seasons");
    write.episodes = opt_string(values, "episodes");
    write.image = opt_string(values, "image");
    write.downloader = opt_string(values, "downloader");
    write.download_hash = opt_string(values, "download_hash");
    write.status = values
        .get("status")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    write.errmsg = opt_string(values, "errmsg");
    write.failure_stage = opt_string(values, "failure_stage");
    write.recovery_action = opt_string(values, "recovery_action");
    write.retry_count = values
        .get("retry_count")
        .and_then(Value::as_i64)
        .map(|v| i32::try_from(v).unwrap());
    write.auto_paused = values
        .get("auto_paused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    write.cleanup_status = opt_string(values, "cleanup_status");
    write.cleanup_error = opt_string(values, "cleanup_error");
    write.files = Some(json_or(values, "files", json!([])));
    write.episode_group = opt_string(values, "episode_group");
    write
}

fn ids<T>(rows: &[T], id: impl Fn(&T) -> i32) -> Value {
    Value::Array(rows.iter().map(|row| json!(id(row))).collect())
}

fn item_json(item: &AiQueueItem) -> Value {
    json!({
        "id": item.id,
        "history_id": item.history_id,
        "task_id": item.task_id,
        "settlement_revision": item.settlement_revision,
        "status": item.status,
        "origin": item.origin,
        "attempts": item.attempts,
        "claim_owner": item.claim_owner,
        "claim_expires_at": item.claim_expires_at,
        "last_action": item.last_action,
        "last_message": item.last_message,
        "created_at": item.created_at,
        "updated_at": item.updated_at,
    })
}

fn error_json(error: HistoryError) -> Value {
    match error {
        HistoryError::Db(_) => json!({"error": "db"}),
        HistoryError::Invalid(message) => json!({"error": "invalid", "message": message}),
        HistoryError::Conflict(message) => json!({"error": "conflict", "message": message}),
        HistoryError::NotFound(message) => json!({"error": "not_found", "message": message}),
    }
}

// ---------------------------------------------------------------------------
// 操作分派
// ---------------------------------------------------------------------------

/// 在一个事务内执行同步仓储操作（与 Python 每步一个 Session 并提交相同）。
async fn run(
    conn: &mut PgConnection,
    clock: &HistoryClock,
    name: &str,
    a: &Value,
) -> Result<Value, HistoryError> {
    Ok(match name {
        "transfer_history.get" => json!(
            transfer_history::get(conn, i32_(a, "id"))
                .await?
                .map(|r| r.id)
        ),
        "transfer_history.get_by_src" => json!(
            transfer_history::get_by_src(conn, s(a, "src"), opt_s(a, "storage"))
                .await?
                .map(|r| r.id)
        ),
        "transfer_history.get_success_by_src" => json!(
            transfer_history::get_success_by_src(conn, s(a, "src"), opt_s(a, "storage"))
                .await?
                .map(|r| r.id)
        ),
        "transfer_history.get_by_dest" => json!(
            transfer_history::get_by_dest(conn, s(a, "dest"), opt_s(a, "storage"))
                .await?
                .map(|r| r.id)
        ),
        "transfer_history.get_by_transfer_task_id" => json!(
            transfer_history::get_by_transfer_task_id(conn, s(a, "task_id"))
                .await?
                .map(|r| r.id)
        ),
        "transfer_history.get_by_media_identity" => json!(
            transfer_history::get_by_media_identity(
                conn,
                s(a, "media_source"),
                s(a, "media_id"),
                opt_s(a, "media_type"),
            )
            .await?
            .map(|r| r.id)
        ),
        "transfer_history.list_success_by_src" => ids(
            &transfer_history::list_success_by_src(
                conn,
                s(a, "src"),
                opt_s(a, "storage"),
                a["recursive"].as_bool().unwrap(),
            )
            .await?,
            |r| r.id,
        ),
        "transfer_history.list_success_move_by_dest" => ids(
            &transfer_history::list_success_move_by_dest(
                conn,
                s(a, "dest"),
                opt_s(a, "storage"),
                a["recursive"].as_bool().unwrap(),
            )
            .await?,
            |r| r.id,
        ),
        "transfer_history.list_by_hash" => ids(
            &transfer_history::list_by_hash(conn, s(a, "download_hash")).await?,
            |r| r.id,
        ),
        "transfer_history.list_by_date" => ids(
            &transfer_history::list_by_date(conn, s(a, "date")).await?,
            |r| r.id,
        ),
        "query.statistic" => json!(query::statistic(conn, clock, int(a, "days")).await?),
        "query.monthly_media_statistics" => {
            let stats = query::monthly_media_statistics(conn, clock).await?;
            json!([stats.movies, stats.tv_shows, stats.episodes])
        }
        "transfer_history.delete_before" => {
            json!(transfer_history::delete_before(conn, s(a, "before"), a["limit"].as_i64()).await?)
        }
        "transfer_history.replace_by_src" => {
            let write = history_write(a["values"].as_object().unwrap());
            json!(
                transfer_history::replace_by_src(conn, &write, &clock.local_text())
                    .await?
                    .id
            )
        }
        "transfer_history.upsert_by_transfer_task_id" => {
            let write = history_write(a["values"].as_object().unwrap());
            json!(
                transfer_history::upsert_by_transfer_task_id(
                    conn,
                    s(a, "task_id"),
                    i32_(a, "settlement_revision"),
                    a["retain_task_mapping"].as_bool().unwrap(),
                    &write,
                    &clock.local_text(),
                )
                .await?
                .id
            )
        }
        "transfer_history.bind_settlement" => json!(
            transfer_history::bind_settlement(conn, s(a, "src"), opt_s(a, "storage"))
                .await?
                .map(|r| r.id)
        ),
        "transfer_history.update_download_hash" => {
            transfer_history::update_download_hash(conn, i32_(a, "id"), opt_s(a, "download_hash"))
                .await?;
            Value::Null
        }
        "transfer_history.update_cleanup_status" => {
            let update = cleanup_update_fields(s(a, "cleanup_status"), opt_s(a, "cleanup_error"));
            transfer_history::update_cleanup_status(conn, i32_(a, "id"), &update).await?;
            Value::Null
        }
        "transfer_history.detach_failed_transfer_task" => json!(
            transfer_history::detach_failed_transfer_task(
                conn,
                i32_(a, "history_id"),
                s(a, "task_id"),
                i32_(a, "settlement_revision"),
            )
            .await?
        ),
        "transfer_history.delete_non_durable" => {
            transfer_history::delete_non_durable(conn, i32_(a, "id")).await?;
            Value::Null
        }
        "transfer_history.truncate_non_durable" => {
            transfer_history::truncate_non_durable(conn).await?;
            Value::Null
        }
        "download_history.get_by_hash" => json!(
            download_history::get_by_hash(conn, s(a, "download_hash"))
                .await?
                .map(|r| r.id)
        ),
        "download_history.get_by_hashes" => {
            let rows = download_history::get_by_hashes(
                conn,
                &strings(a, "download_hashes"),
                opt_s(a, "downloader"),
            )
            .await?;
            Value::Array(
                rows.iter()
                    .map(|r| json!([r.download_hash, r.id]))
                    .collect(),
            )
        }
        "download_history.get_by_path" => json!(
            download_history::get_by_path(conn, s(a, "path"))
                .await?
                .map(|r| r.id)
        ),
        "download_history.get_by_media_identity" => ids(
            &download_history::get_by_media_identity(conn, s(a, "media_source"), s(a, "media_id"))
                .await?,
            |r| r.id,
        ),
        "download_history.count" => {
            json!(download_history::count(conn, opt_s(a, "username")).await?)
        }
        "download_history.list_by_page" => ids(
            &download_history::list_by_page(
                conn,
                int(a, "page"),
                int(a, "count"),
                opt_s(a, "username"),
            )
            .await?,
            |r| r.id,
        ),
        "download_history.get_files_by_hash" => ids(
            &download_history::get_files_by_hash(
                conn,
                s(a, "download_hash"),
                a["state"].as_i64().map(|v| i32::try_from(v).unwrap()),
            )
            .await?,
            |r| r.id,
        ),
        "download_history.get_file_by_fullpath" => json!(
            download_history::get_file_by_fullpath(conn, s(a, "fullpath"))
                .await?
                .map(|r| r.id)
        ),
        "download_history.get_files_by_fullpath" => ids(
            &download_history::get_files_by_fullpath(conn, s(a, "fullpath")).await?,
            |r| r.id,
        ),
        "download_history.get_files_by_savepath" => ids(
            &download_history::get_files_by_savepath(conn, s(a, "savepath")).await?,
            |r| r.id,
        ),
        "download_history.mark_file_deleted" => {
            download_history::mark_file_deleted(conn, s(a, "fullpath")).await?;
            Value::Null
        }
        "download_history.delete_history" => {
            download_history::delete_history(conn, int(a, "id")).await?;
            Value::Null
        }
        "pending.stage_admit" => {
            let admission = Admission {
                task_id: s(a, "task_id").to_owned(),
                storage: s(a, "storage").to_owned(),
                src_path: s(a, "src_path").to_owned(),
                state: s(a, "state").to_owned(),
                now_time: s(a, "now_time").to_owned(),
                input_version: i32_(a, "input_version"),
                planning_input: a["planning_input"].clone(),
                input_fingerprint: s(a, "input_fingerprint").to_owned(),
            };
            json!(pending::stage_admit(conn, &admission).await?.map(|r| r.id))
        }
        "pending.get_by_task_id" => json!(
            pending::get_by_task_id(conn, s(a, "task_id"))
                .await?
                .map(|r| r.id)
        ),
        "pending.get_by_identity" => json!(
            pending::get_by_identity(conn, s(a, "storage"), s(a, "src_path"))
                .await?
                .map(|r| r.id)
        ),
        "pending.get_task_id_by_identity" => {
            json!(pending::get_task_id_by_identity(conn, s(a, "storage"), s(a, "src_path")).await?)
        }
        "pending.list_claimable_candidates" => {
            let after = a["after"].as_array().map(|cursor| {
                (
                    cursor[0].as_str().unwrap().to_owned(),
                    i32::try_from(cursor[1].as_i64().unwrap()).unwrap(),
                )
            });
            let rows = pending::list_claimable_candidates(
                conn,
                &strings(a, "states"),
                s(a, "now_time"),
                int(a, "limit"),
                after.as_ref(),
                &[],
            )
            .await?;
            json!(rows)
        }
        "pending.claim_task" => {
            let request = ClaimRequest {
                task_id: s(a, "task_id").to_owned(),
                states: strings(a, "states"),
                owner_id: s(a, "owner_id").to_owned(),
                lease_token: s(a, "lease_token").to_owned(),
                now_time: s(a, "now_time").to_owned(),
                lease_expires_at: s(a, "lease_expires_at").to_owned(),
                updated_at: s(a, "updated_at").to_owned(),
            };
            json!(pending::claim_task(conn, &request).await?)
        }
        "pending.heartbeat" => json!(
            pending::heartbeat(
                conn,
                s(a, "task_id"),
                s(a, "lease_token"),
                s(a, "now_time"),
                s(a, "lease_expires_at"),
            )
            .await?
        ),
        "pending.release_claim" => json!(
            pending::release_claim(
                conn,
                s(a, "task_id"),
                s(a, "lease_token"),
                opt_s(a, "error"),
                s(a, "now_time"),
                s(a, "updated_at"),
            )
            .await?
        ),
        "pending.record_projection_failure" => json!(
            pending::record_projection_failure(
                conn,
                s(a, "task_id"),
                &strings(a, "states"),
                s(a, "error"),
                s(a, "now_time"),
                s(a, "updated_at"),
            )
            .await?
        ),
        "pending.clear_inactive_claim" => json!(
            pending::clear_inactive_claim(
                conn,
                s(a, "task_id"),
                s(a, "execution_state"),
                s(a, "now_utc"),
            )
            .await?
        ),
        "pending.delete_inactive_for_replacement" => json!(
            pending::delete_inactive_for_replacement(
                conn,
                s(a, "task_id"),
                s(a, "storage"),
                s(a, "src_path"),
                s(a, "now_time"),
            )
            .await?
        ),
        "pending.delete_terminal_failure" => json!(
            pending::delete_terminal_failure(
                conn,
                s(a, "task_id"),
                i32_(a, "history_id"),
                i32_(a, "settlement_revision"),
            )
            .await?
        ),
        "pending.delete_terminal_success" => json!(
            pending::delete_terminal_success(
                conn,
                s(a, "task_id"),
                s(a, "lease_token"),
                s(a, "execution_fingerprint"),
                i32_(a, "expected_revision"),
                s(a, "now_utc"),
            )
            .await?
        ),
        "step.get_by_operation_id" => json!(
            step::get_by_operation_id(conn, s(a, "operation_id"))
                .await?
                .map(|r| r.id)
        ),
        "step.list_by_task_id" => ids(&step::list_by_task_id(conn, s(a, "task_id")).await?, |r| {
            r.id
        }),
        "step.delete_by_task_id" => json!(step::delete_by_task_id(conn, s(a, "task_id")).await?),
        "receipt.get_latest_by_task_id" => json!(
            receipt::get_latest_by_task_id(conn, s(a, "task_id"))
                .await?
                .map(|r| r.id)
        ),
        "receipt.get_by_identity" => json!(
            receipt::get_by_identity(
                conn,
                s(a, "task_id"),
                s(a, "execution_fingerprint"),
                s(a, "lease_token"),
                s(a, "outcome"),
            )
            .await?
            .map(|r| r.id)
        ),
        "receipt.stage_append" => {
            let append = ReceiptAppend {
                task_id: s(a, "task_id").to_owned(),
                history_id: i32_(a, "history_id"),
                settlement_revision: i32_(a, "settlement_revision"),
                outcome: s(a, "outcome").to_owned(),
                execution_fingerprint: s(a, "execution_fingerprint").to_owned(),
                lease_token: s(a, "lease_token").to_owned(),
                history_status: a["history_status"].as_bool().unwrap(),
                src: opt_s(a, "src").map(str::to_owned),
                src_storage: opt_s(a, "src_storage").map(str::to_owned),
                pending_deleted: a["pending_deleted"].as_bool().unwrap(),
                error: opt_s(a, "error").map(str::to_owned),
                settled_at: s(a, "settled_at").to_owned(),
            };
            json!(receipt::stage_append(conn, &append).await?.id)
        }
        other => panic!("未知操作 {other}"),
    })
}

/// 自带事务的 AI 队列与恢复用例。
async fn run_service(
    pool: &PgPool,
    clock: &HistoryClock,
    tokens: &mut u32,
    name: &str,
    a: &Value,
) -> Result<Value, HistoryError> {
    let queue = AiQueueRepository::new(pool.clone());
    let recovery = TransferRecovery::new(pool.clone(), clock.clone());
    Ok(match name {
        "aiqueue.enqueue" => {
            let (item, activated) = queue
                .enqueue(
                    i32_(a, "history_id"),
                    opt_s(a, "task_id"),
                    a["settlement_revision"]
                        .as_i64()
                        .map(|v| i32::try_from(v).unwrap()),
                    s(a, "origin"),
                    s(a, "now"),
                )
                .await?;
            json!({"item": item_json(&item), "activated": activated})
        }
        "aiqueue.claim" => {
            let now: Timestamp = s(a, "now").parse().unwrap();
            let expires = mp_history::clock::add_seconds(now, int(a, "lease_seconds"));
            let mut next = || {
                *tokens += 1;
                format!("tok-{tokens}")
            };
            let outcome = queue
                .claim(
                    a["item_id"].as_i64().map(|v| i32::try_from(v).unwrap()),
                    int(a, "limit"),
                    opt_s(a, "owner"),
                    &mp_history::clock::queue_text_at(now),
                    &mp_history::clock::queue_text_at(expires),
                    i32_(a, "max_attempts"),
                    &mut next,
                )
                .await?;
            json!({
                "claimed": outcome.claimed.iter().map(|(item, token)| json!([item_json(item), token])).collect::<Vec<_>>(),
                "escalated": outcome.escalated.iter().map(item_json).collect::<Vec<_>>(),
            })
        }
        "aiqueue.settle" => {
            let settlement = Settlement {
                status: s(a, "status").to_owned(),
                attempts_increment: i32_(a, "attempts_increment"),
                action: s(a, "action").to_owned(),
                message: opt_s(a, "message").map(str::to_owned),
            };
            let result = queue
                .settle(
                    i32_(a, "item_id"),
                    s(a, "claim_token"),
                    s(a, "idempotency_key"),
                    &settlement,
                    |item| {
                        let mut map = Map::new();
                        map.insert("item_id".into(), json!(item.id));
                        map.insert("status".into(), json!(item.status));
                        map.insert("attempts".into(), json!(item.attempts));
                        map.insert("message".into(), json!("完成"));
                        map
                    },
                    s(a, "now"),
                )
                .await?;
            Value::Object(result)
        }
        "aiqueue.replay" => json!(
            queue
                .replay(i32_(a, "item_id"), s(a, "idempotency_key"))
                .await?
        ),
        "aiqueue.list_items" => {
            let items = queue
                .list_items(
                    &strings(a, "statuses"),
                    a["since"].as_i64().map(|v| i32::try_from(v).unwrap()),
                    int(a, "limit"),
                )
                .await?;
            Value::Array(items.iter().map(item_json).collect())
        }
        "aiqueue.get" => json!(queue.get(i32_(a, "item_id")).await?.as_ref().map(item_json)),
        "aiqueue.get_by_history" => json!(
            queue
                .get_by_history(i32_(a, "history_id"))
                .await?
                .as_ref()
                .map(item_json)
        ),
        "recovery.discard_failed" | "recovery.discard_corrupt_by_history" => {
            let result = if name == "recovery.discard_failed" {
                recovery
                    .discard_failed(
                        s(a, "task_id"),
                        i32_(a, "history_id"),
                        i32_(a, "settlement_revision"),
                    )
                    .await?
            } else {
                recovery
                    .discard_corrupt_by_history(s(a, "task_id"), i32_(a, "history_id"))
                    .await?
            };
            json!({"discarded": result.discarded, "state": result.state, "message": result.message})
        }
        other => panic!("未知操作 {other}"),
    })
}

#[tokio::test]
async fn repository_matches_python_contract() {
    let contract = contract();
    let clock = clock(&contract);
    let db = TestDb::create("history_repository").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();

    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        reset(&pool, &scenario["seed"]).await;
        let mut tokens = 0;
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let op = step["op"].as_str().unwrap();
            let args = &step["args"];
            let result = if op.starts_with("aiqueue.") || op.starts_with("recovery.") {
                run_service(&pool, &clock, &mut tokens, op, args).await
            } else {
                let mut tx = pool.begin().await.unwrap();
                let result = run(&mut tx, &clock, op, args).await;
                if result.is_ok() {
                    tx.commit().await.unwrap();
                } else {
                    tx.rollback().await.unwrap();
                }
                result
            };
            let actual = match result {
                Ok(value) => json!({"ok": value}),
                Err(error) => error_json(error),
            };
            if actual != step["result"] {
                failures.push(format!(
                    "{name}#{index} {op} {args}\n  期望 {}\n  实际 {actual}",
                    step["result"]
                ));
            }
        }
        let tables = snapshot(&pool).await;
        for table in TABLES {
            let expected = scenario["tables"][table].as_array().unwrap();
            let actual = tables[table].as_array().unwrap();
            if expected.len() != actual.len() {
                failures.push(format!(
                    "{name} 表 {table} 行数：期望 {}，实际 {}\n  期望 {}\n  实际 {}",
                    expected.len(),
                    actual.len(),
                    Value::Array(expected.clone()),
                    Value::Array(actual.clone())
                ));
                continue;
            }
            for (want, got) in expected.iter().zip(actual) {
                for (column, value) in want.as_object().unwrap() {
                    if got.get(column) != Some(value) {
                        failures.push(format!(
                            "{name} 表 {table} id={} 列 {column}：期望 {value}，实际 {}",
                            want["id"],
                            got.get(column).unwrap_or(&Value::Null)
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn feedback_matches_python_contract() {
    let contract = contract();
    for case in contract["feedback"]["classify"].as_array().unwrap() {
        let result = classify_transfer_failure(
            case["error"].as_str(),
            case["overwrite_skipped"].as_bool().unwrap(),
        );
        assert_eq!(result.stage.as_str(), case["stage"], "{case}");
        assert_eq!(result.action, case["action"], "{case}");
        assert_eq!(result.retryable, case["retryable"], "{case}");
    }
    for case in contract["feedback"]["cleanup"].as_array().unwrap() {
        let update = cleanup_update_fields(
            case["cleanup_status"].as_str().unwrap(),
            case["cleanup_error"].as_str(),
        );
        let mut fields = Map::new();
        fields.insert("cleanup_status".into(), json!(update.cleanup_status));
        fields.insert("cleanup_error".into(), json!(update.cleanup_error));
        if let Some((stage, action)) = update.stage_action {
            fields.insert("failure_stage".into(), json!(stage));
            fields.insert("recovery_action".into(), json!(action));
        }
        assert_eq!(Value::Object(fields), case["fields"], "{case}");
    }
}

// ---------------------------------------------------------------------------
// 租约与 CAS 并发竞争
// ---------------------------------------------------------------------------

async fn seed_pending(pool: &PgPool, task_id: &str, lease: Option<(&str, &str)>) {
    let row = json!({
        "task_id": task_id, "storage": "local", "src_path": format!("/dl/{task_id}.mkv"),
        "state": "accepted", "created_at": "2026-12-10 07:00:00.000000",
        "updated_at": "2026-12-10 15:00:00", "input_version": 1, "planning_input": {"a": 1},
        "input_fingerprint": "fp", "attempt_count": 0, "execution_state": "not_started",
        "retry_generation": 0, "retry_count": 0, "settlement_revision": 0, "manual_review_revision": 0,
        "lease_token": lease.map(|l| l.0), "lease_expires_at": lease.map(|l| l.1),
    });
    let types: Map<String, Value> = columns(pool, "transferpending")
        .await
        .into_iter()
        .map(|(name, kind)| (name, Value::String(kind)))
        .collect();
    let row = row.as_object().unwrap();
    let names: Vec<&String> = row.keys().collect();
    let sql = format!(
        "INSERT INTO transferpending ({}) VALUES ({})",
        names
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        names
            .iter()
            .enumerate()
            .map(|(i, n)| format!("CAST(${} AS {})", i + 1, types[*n].as_str().unwrap()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for name in &names {
        query = query.bind(seed_text(&row[*name]));
    }
    query.execute(pool).await.unwrap();
}

fn claim(task_id: &str, token: &str, now: &str) -> ClaimRequest {
    ClaimRequest {
        task_id: task_id.to_owned(),
        states: vec!["accepted".to_owned()],
        owner_id: format!("owner-{token}"),
        lease_token: token.to_owned(),
        now_time: now.to_owned(),
        lease_expires_at: "2026-12-10 08:10:00.000000".to_owned(),
        updated_at: "2026-12-10 16:00:00".to_owned(),
    }
}

/// 多个连接同时以 CAS 争抢同一条未租用（或租约已过期）的任务：恰好一个赢得租约，其余受影响行数为 0；
/// 赢家令牌写入后，未过期的租约不能再被抢走。
#[tokio::test]
async fn concurrent_claims_have_single_winner() {
    let db = TestDb::create("history_claim_race").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    seed_pending(&pool, "race-free", None).await;
    seed_pending(
        &pool,
        "race-expired",
        Some(("stale", "2026-12-10 07:00:00.000000")),
    )
    .await;
    seed_pending(
        &pool,
        "race-held",
        Some(("holder", "2026-12-10 09:00:00.000000")),
    )
    .await;

    for task_id in ["race-free", "race-expired", "race-held"] {
        let mut handles = Vec::new();
        for n in 0..8 {
            let pool = pool.clone();
            let task_id = task_id.to_owned();
            handles.push(tokio::spawn(async move {
                let mut tx = pool.begin().await.unwrap();
                let token = format!("tok-{n}");
                let changed = pending::claim_task(
                    &mut tx,
                    &claim(&task_id, &token, "2026-12-10 08:00:00.000000"),
                )
                .await
                .unwrap();
                tx.commit().await.unwrap();
                (token, changed)
            }));
        }
        let mut winners = Vec::new();
        for handle in handles {
            let (token, changed) = handle.await.unwrap();
            assert!(changed <= 1);
            if changed == 1 {
                winners.push(token);
            }
        }
        let mut conn = pool.acquire().await.unwrap();
        let row = pending::get_by_task_id(&mut conn, task_id)
            .await
            .unwrap()
            .unwrap();
        if task_id == "race-held" {
            assert!(winners.is_empty(), "{task_id}: 有效租约被抢走 {winners:?}");
            assert_eq!(row.lease_token.as_deref(), Some("holder"));
            assert_eq!(row.attempt_count, 0);
        } else {
            assert_eq!(winners.len(), 1, "{task_id}: 赢家 {winners:?}");
            assert_eq!(row.lease_token.as_deref(), Some(winners[0].as_str()));
            assert_eq!(row.attempt_count, 1);
            // 赢家之后再抢：租约未过期，失败；心跳只认赢家令牌。
            let again = pending::claim_task(
                &mut conn,
                &claim(task_id, "late", "2026-12-10 08:05:00.000000"),
            )
            .await
            .unwrap();
            assert_eq!(again, 0);
            let wrong = pending::heartbeat(
                &mut conn,
                task_id,
                "late",
                "2026-12-10 08:05:00.000000",
                "2026-12-10 08:15:00.000000",
            )
            .await
            .unwrap();
            assert_eq!(wrong, 0);
            let right = pending::heartbeat(
                &mut conn,
                task_id,
                &winners[0],
                "2026-12-10 08:05:00.000000",
                "2026-12-10 08:15:00.000000",
            )
            .await
            .unwrap();
            assert_eq!(right, 1);
        }
    }
}

/// AI 队列：多个认领者同时认领同一批待处理条目，每个条目只被一个认领者拿到。
#[tokio::test]
async fn concurrent_queue_claims_do_not_double_claim() {
    let db = TestDb::create("history_queue_race").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let queue = AiQueueRepository::new(pool.clone());
    for history_id in 1..=6 {
        queue
            .enqueue(
                history_id,
                None,
                None,
                "auto",
                "2026-12-10T08:00:00.000000+00:00",
            )
            .await
            .unwrap();
    }
    let mut handles = Vec::new();
    for n in 0..6 {
        let queue = queue.clone();
        handles.push(tokio::spawn(async move {
            let mut counter = 0;
            let mut next = || {
                counter += 1;
                format!("w{n}-{counter}")
            };
            loop {
                match queue
                    .claim(
                        None,
                        3,
                        Some(&format!("worker-{n}")),
                        "2026-12-10T08:01:00.000000+00:00",
                        "2026-12-10T08:11:00.000000+00:00",
                        5,
                        &mut next,
                    )
                    .await
                {
                    Ok(outcome) => {
                        break outcome
                            .claimed
                            .into_iter()
                            .map(|(item, _)| item.id)
                            .collect::<Vec<_>>();
                    }
                    // 并发事务的序列化冲突按数据库错误返回，重试即可。
                    Err(HistoryError::Db(_)) => {}
                    Err(error) => panic!("{error}"),
                }
            }
        }));
    }
    let mut claimed = Vec::new();
    for handle in handles {
        claimed.extend(handle.await.unwrap());
    }
    claimed.sort_unstable();
    let unique: std::collections::BTreeSet<_> = claimed.iter().copied().collect();
    assert_eq!(unique.len(), claimed.len(), "重复认领：{claimed:?}");
    assert_eq!(claimed, (1..=6).collect::<Vec<_>>());
}

// ---------------------------------------------------------------------------
// 重新规划（有意差异）
// ---------------------------------------------------------------------------

/// 重新规划通过前置校验后，冻结计划解析尚未移植（#46），返回 [`recovery::REPLAN_UNAVAILABLE`]；
/// 校验期间清理过期租约的写入随事务回滚，库内不留痕迹。契约只覆盖被拒绝的分支，这条差异单独测试。
#[tokio::test]
async fn replan_after_checks_reports_unavailable_and_rolls_back() {
    let db = TestDb::create("history_replan").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    seed_pending(
        &pool,
        "replan-task",
        Some(("stale", "2026-12-10 07:00:00.000000")),
    )
    .await;
    sqlx::query(
        "UPDATE transferpending SET state = 'planned', checkpoint_version = 1, \
         checkpoint_payload = '{\"plan\": 1}', planned_at = '2026-12-10 07:30:00.000000' \
         WHERE task_id = 'replan-task'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let history_id: i32 = sqlx::query_scalar(
        "INSERT INTO transferhistory (src, src_storage, status, date, transfer_task_id, \
         transfer_settlement_revision) VALUES ('/dl/replan-task.mkv', 'local', false, \
         '2026-12-10 15:30:00', 'replan-task', 2) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let before = snapshot(&pool).await;

    let contract = contract();
    let recovery = TransferRecovery::new(pool.clone(), clock(&contract));
    let mut request = ReplanRequest {
        history_id,
        task_id: "replan-task".to_owned(),
        settlement_revision: 2,
        media_source: "themoviedb".to_owned(),
        media_id: "100".to_owned(),
        media_type: "tv".to_owned(),
        season: Some(1),
        episode: Some(2),
        requested_by: "admin".to_owned(),
    };
    match recovery.request_replan(&request).await {
        Err(HistoryError::Conflict(message)) => assert_eq!(message, recovery::REPLAN_UNAVAILABLE),
        other => panic!("期望 REPLAN_UNAVAILABLE，得到 {other:?}"),
    }
    assert_eq!(snapshot(&pool).await, before, "前置校验的写入应随事务回滚");

    // 结算版本不符仍按 Python 文案拒绝。
    request.settlement_revision = 3;
    match recovery.request_replan(&request).await {
        Err(HistoryError::Conflict(message)) => {
            assert_eq!(message, "分析期间整理历史或结算版本已变化，请重新分析");
        }
        other => panic!("期望版本冲突，得到 {other:?}"),
    }
    assert_eq!(snapshot(&pool).await, before);
}
