//! 待确认与失败记录仓储契约回放（工单 #54）。
//!
//! `contracts/download_records/repository.json` 由 `scripts/export_download_records_contract.py` 在 Python 版上
//! 导出：每个场景先清空 `downloadpending`、`downloadfailure` 并写入种子行，再依次调用 Python 的事务适配器
//! `TransactionalDownloadPendingRepository`、`TransactionalDownloadFailureRepository`，记录每步结果，最后记录两张表
//! 全部列的 `::text` 原文。这里在临时库上做同样的准备，按操作名调用 `mp-history` 的对应函数，逐步比较结果，
//! 再逐行逐列比较表内容。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;

use mp_history::download_failure::{self, DownloadFailureSnapshot, DownloadFailureWrite};
use mp_history::download_pending::{self, DownloadPendingSnapshot, DownloadPendingWrite};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};
use support::TestDb;

const TABLES: [&str; 2] = ["downloadpending", "downloadfailure"];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_records/repository.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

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
    for table in TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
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
                    .map(|n| format!("\"{n}\""))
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
// 参数读取与结果投影（与导出脚本 dataclass 字段顺序相同）
// ---------------------------------------------------------------------------

fn opt_text(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn text(args: &Value, key: &str) -> String {
    opt_text(args, key).unwrap_or_else(|| panic!("参数 {key} 不是字符串"))
}

fn opt_i32(args: &Value, key: &str) -> Option<i32> {
    args.get(key)
        .and_then(Value::as_i64)
        .map(|v| i32::try_from(v).unwrap())
}

fn strings(args: &Value, key: &str) -> Vec<String> {
    args[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

fn pending_write(record: &Value) -> DownloadPendingWrite {
    DownloadPendingWrite {
        pending_key: text(record, "pending_key"),
        target_key: text(record, "target_key"),
        submitted_at: text(record, "submitted_at"),
        expires_at: text(record, "expires_at"),
        media_type: opt_text(record, "media_type"),
        title: opt_text(record, "title"),
        year: opt_text(record, "year"),
        media_source: opt_text(record, "media_source"),
        media_id: opt_text(record, "media_id"),
        season: opt_i32(record, "season"),
        episodes: record["episodes"]
            .as_array()
            .map(|items| items.iter().map(|v| v.as_i64().unwrap()).collect()),
        downloader: opt_text(record, "downloader"),
        hashes: strings(record, "hashes"),
        torrent_name: opt_text(record, "torrent_name"),
        source: opt_text(record, "source"),
        subscription_id: opt_i32(record, "subscription_id"),
        payload: record["payload"].as_object().cloned(),
        last_checked_at: opt_text(record, "last_checked_at"),
    }
}

fn failure_write(failure: &Value) -> DownloadFailureWrite {
    DownloadFailureWrite {
        fingerprint: text(failure, "fingerprint"),
        failed_at: text(failure, "failed_at"),
        next_retry_at: text(failure, "next_retry_at"),
        media_type: opt_text(failure, "media_type"),
        title: opt_text(failure, "title"),
        year: opt_text(failure, "year"),
        media_source: opt_text(failure, "media_source"),
        media_id: opt_text(failure, "media_id"),
        seasons: opt_text(failure, "seasons"),
        episodes: opt_text(failure, "episodes"),
        site: opt_i32(failure, "site"),
        site_name: opt_text(failure, "site_name"),
        torrent_id: opt_text(failure, "torrent_id"),
        torrent_name: opt_text(failure, "torrent_name"),
        torrent_size: failure["torrent_size"].as_f64(),
        downloader: opt_text(failure, "downloader"),
        source: opt_text(failure, "source"),
        error_message: opt_text(failure, "error_message"),
    }
}

fn pending_json(record: &DownloadPendingSnapshot) -> Value {
    json!({
        "pending_key": record.pending_key,
        "target_key": record.target_key,
        "submitted_at": record.submitted_at,
        "expires_at": record.expires_at,
        "media_type": record.media_type,
        "title": record.title,
        "year": record.year,
        "media_source": record.media_source,
        "media_id": record.media_id,
        "season": record.season,
        "episodes": record.episodes,
        "downloader": record.downloader,
        "hashes": record.hashes,
        "torrent_name": record.torrent_name,
        "source": record.source,
        "subscription_id": record.subscription_id,
        "payload": record.payload,
        "last_checked_at": record.last_checked_at,
    })
}

fn failure_json(record: &DownloadFailureSnapshot) -> Value {
    json!({
        "fingerprint": record.fingerprint,
        "error_message": record.error_message,
        "next_retry_at": record.next_retry_at,
    })
}

async fn run(conn: &mut PgConnection, step: &Value) -> Value {
    match step["op"].as_str().unwrap() {
        "list_all" => Value::Array(
            download_pending::list_all(conn)
                .await
                .unwrap()
                .iter()
                .map(pending_json)
                .collect(),
        ),
        "list_by_target_keys" => Value::Array(
            download_pending::list_by_target_keys(conn, &strings(step, "target_keys"))
                .await
                .unwrap()
                .iter()
                .map(pending_json)
                .collect(),
        ),
        "list_by_subscription_id" => Value::Array(
            download_pending::list_by_subscription_id(
                conn,
                step["subscription_id"].as_i64().unwrap(),
            )
            .await
            .unwrap()
            .iter()
            .map(pending_json)
            .collect(),
        ),
        "get_by_key" => download_pending::get_by_key(conn, &text(step, "pending_key"))
            .await
            .unwrap()
            .as_ref()
            .map_or(Value::Null, pending_json),
        "upsert" => {
            download_pending::upsert(conn, &pending_write(&step["record"]))
                .await
                .unwrap();
            Value::Null
        }
        "touch_checked" => {
            download_pending::touch_checked(
                conn,
                &text(step, "pending_key"),
                &text(step, "checked_at"),
            )
            .await
            .unwrap();
            Value::Null
        }
        "delete_by_key" => {
            json!(
                download_pending::delete_by_key(conn, &text(step, "pending_key"))
                    .await
                    .unwrap()
            )
        }
        "delete_by_target_key" => {
            json!(
                download_pending::delete_by_target_key(conn, &text(step, "target_key"))
                    .await
                    .unwrap()
            )
        }
        "get_active" => {
            let found = download_failure::get_active_by_fingerprints(
                conn,
                &strings(step, "fingerprints"),
                &text(step, "now_time"),
            )
            .await
            .unwrap();
            let mut keys: Vec<&String> = found.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), failure_json(&found[key])))
                    .collect(),
            )
        }
        "record_failure" => {
            download_failure::record_failure(conn, &failure_write(&step["failure"]))
                .await
                .unwrap();
            Value::Null
        }
        "delete_by_fingerprints" => json!(
            download_failure::delete_by_fingerprints(conn, &strings(step, "fingerprints"))
                .await
                .unwrap()
        ),
        "delete_expired" => json!(
            download_failure::delete_expired(
                conn,
                &text(step, "before_time"),
                step["limit"].as_i64().unwrap()
            )
            .await
            .unwrap()
        ),
        other => panic!("未知操作 {other}"),
    }
}

#[tokio::test]
async fn download_records_repository_matches_python_contract() {
    let contract = contract();
    let db = TestDb::create("download_records").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();

    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        reset(&pool, &scenario["seed"]).await;
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let mut tx = pool.begin().await.unwrap();
            let actual = run(&mut tx, step).await;
            tx.commit().await.unwrap();
            if actual != step["result"] {
                failures.push(format!(
                    "{name} 第 {index} 步 {}：\n  期望 {}\n  实际 {actual}",
                    step["op"], step["result"]
                ));
            }
        }
        let tables = snapshot(&pool).await;
        for table in TABLES {
            let expected = &scenario["tables"][table];
            let actual = &tables[table];
            if expected != actual {
                failures.push(format!(
                    "{name} 表 {table}：\n  期望 {expected}\n  实际 {actual}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
