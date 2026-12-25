//! 待确认与失败记录规则、下载历史成功结算契约回放（工单 #54）。
//!
//! `contracts/download_records/rules.json` 与 `outbox.json` 由 `scripts/export_download_records_contract.py`
//! 在 Python 版上导出：
//!
//! - `rules.json`：待确认目标键与唯一键、季集对应关系序列化、阻塞判断、限流冷却、资源键、已有任务拒绝原因、
//!   冷却时长、失败与退避指纹、台账写入值、未确认提交的待确认写入值与快照恢复，逐例比较输出。
//! - `outbox.json`：在临时库上调用 Python `TransactionalChainDurableEventWriter.download_added`，记录发布的事件、
//!   结果（含提交后副作用未完成的报告）与三张表全部列的 `::text` 原文；这里用相同的固定时刻与随机片段调用
//!   [`commit_download_added`] 逐项比较。
//!
//! 结算部分需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_download::records::failure::{
    self, ExistingTaskRejection, FailureContext, FailureRecord, FailureRecordInput,
};
use mp_download::records::pending::{
    self, MissingSeason, PendingPayloadInput, UnconfirmedDownload,
};
use mp_download::records::settlement::{
    DownloadAddedEvent, DownloadAddedSettlement, commit_download_added,
};
use mp_download::records::{EpisodeSelection, RecordMedia, RecordMeta, RecordTorrent};
use mp_history::download_failure::DownloadFailureWrite;
use mp_history::download_history::{DownloadFileWrite, DownloadHistoryWrite};
use mp_history::download_pending::{DownloadPendingSnapshot, DownloadPendingWrite};
use mp_meta::{MediaType, ParseOptions};
use mp_outbox::{EffectResult, OutboxStore};
use mp_runtime::clock::ManualClock;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::TestDb;

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_records")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

// ---------------------------------------------------------------------------
// 输入转换（与导出脚本 mk_media、mk_meta、mk_torrent、mk_selection、mk_snapshot 相同）
// ---------------------------------------------------------------------------

fn opt_text(raw: &Value, key: &str) -> Option<String> {
    raw.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn opt_str<'a>(raw: &'a Value, key: &str) -> Option<&'a str> {
    raw.get(key).and_then(Value::as_str)
}

fn ints(raw: &Value) -> Vec<i64> {
    raw.as_array()
        .map(|items| items.iter().map(|v| v.as_i64().unwrap()).collect())
        .unwrap_or_default()
}

fn opt_ints(raw: &Value) -> Option<Vec<i64>> {
    raw.as_array().map(|_| ints(raw))
}

fn strings(raw: &Value) -> Vec<String> {
    raw.as_array()
        .map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn media_type(raw: &Value) -> Option<MediaType> {
    raw.as_str()
        .filter(|text| !text.is_empty())
        .map(|text| MediaType::from_zh(text).unwrap())
}

fn mk_media(raw: &Value) -> Option<RecordMedia> {
    if raw.is_null() {
        return None;
    }
    Some(RecordMedia {
        media_type: media_type(&raw["type"]),
        title: opt_text(raw, "title"),
        year: opt_text(raw, "year"),
        media_source: opt_text(raw, "media_source"),
        media_id: opt_text(raw, "media_id"),
        season: raw["season"].as_i64(),
    })
}

fn mk_meta(raw: &Value) -> Option<RecordMeta> {
    if raw.is_null() {
        return None;
    }
    Some(RecordMeta {
        org_string: opt_text(raw, "org_string"),
        season: opt_text(raw, "season").unwrap_or_default(),
        episode: opt_text(raw, "episode").unwrap_or_default(),
        season_list: ints(&raw["season_list"]),
        episode_list: ints(&raw["episode_list"]),
    })
}

fn mk_torrent(raw: &Value) -> Option<RecordTorrent> {
    if raw.is_null() {
        return None;
    }
    Some(RecordTorrent {
        site: raw["site"].as_i64(),
        site_name: opt_text(raw, "site_name"),
        site_downloader: opt_text(raw, "site_downloader"),
        title: opt_text(raw, "title"),
        description: opt_text(raw, "description"),
        size: raw["size"].clone(),
        pri_order: raw["pri_order"].clone(),
        page_url: opt_text(raw, "page_url"),
        enclosure: opt_text(raw, "enclosure"),
    })
}

fn mk_selection(raw: &Value) -> Option<EpisodeSelection> {
    if raw.is_null() {
        return None;
    }
    Some(EpisodeSelection {
        season: raw["season"].as_i64().unwrap(),
        source_season: raw["source_season"].as_i64(),
        episode_map: raw["episode_map"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| (pair[0].as_i64().unwrap(), pair[1].as_i64().unwrap()))
            .collect(),
    })
}

fn mk_snapshot(raw: &Value) -> DownloadPendingSnapshot {
    DownloadPendingSnapshot {
        pending_key: opt_text(raw, "pending_key").unwrap(),
        target_key: opt_text(raw, "target_key").unwrap(),
        submitted_at: opt_text(raw, "submitted_at").unwrap(),
        expires_at: opt_text(raw, "expires_at").unwrap(),
        media_type: opt_text(raw, "media_type"),
        title: opt_text(raw, "title"),
        year: opt_text(raw, "year"),
        media_source: opt_text(raw, "media_source"),
        media_id: opt_text(raw, "media_id"),
        season: raw["season"].as_i64(),
        episodes: opt_ints(&raw["episodes"]),
        downloader: opt_text(raw, "downloader"),
        hashes: strings(&raw["hashes"]),
        torrent_name: opt_text(raw, "torrent_name"),
        source: opt_text(raw, "source"),
        subscription_id: raw["subscription_id"].as_i64(),
        payload: raw["payload"].as_object().cloned(),
        last_checked_at: opt_text(raw, "last_checked_at"),
    }
}

/// 一组上下文（媒体、元数据、种子）的持有者，供 [`FailureContext`] 借用。
struct Context {
    media: Option<RecordMedia>,
    meta: Option<RecordMeta>,
    torrent: Option<RecordTorrent>,
}

impl Context {
    fn new(raw: &Value) -> Self {
        Self {
            media: mk_media(&raw["media"]),
            meta: mk_meta(&raw["meta"]),
            torrent: mk_torrent(&raw["torrent"]),
        }
    }

    fn borrow(&self) -> FailureContext<'_> {
        FailureContext {
            media: self.media.as_ref(),
            meta: self.meta.as_ref(),
            torrent: self.torrent.as_ref(),
        }
    }
}

// ---------------------------------------------------------------------------
// 输出投影（与导出脚本 _dataclass_dict 的字段相同）
// ---------------------------------------------------------------------------

fn failure_write_json(write: &DownloadFailureWrite) -> Value {
    json!({
        "fingerprint": write.fingerprint,
        "failed_at": write.failed_at,
        "next_retry_at": write.next_retry_at,
        "media_type": write.media_type,
        "title": write.title,
        "year": write.year,
        "media_source": write.media_source,
        "media_id": write.media_id,
        "seasons": write.seasons,
        "episodes": write.episodes,
        "site": write.site,
        "site_name": write.site_name,
        "torrent_id": write.torrent_id,
        "torrent_name": write.torrent_name,
        "torrent_size": write.torrent_size,
        "downloader": write.downloader,
        "source": write.source,
        "error_message": write.error_message,
    })
}

fn failure_record_json(record: Option<&FailureRecord>) -> Value {
    record.map_or_else(
        || json!({"fingerprint": null, "write": null}),
        |record| json!({"fingerprint": record.fingerprint, "write": failure_write_json(&record.write)}),
    )
}

fn pending_write_json(write: &DownloadPendingWrite) -> Value {
    json!({
        "pending_key": write.pending_key,
        "target_key": write.target_key,
        "submitted_at": write.submitted_at,
        "expires_at": write.expires_at,
        "media_type": write.media_type,
        "title": write.title,
        "year": write.year,
        "media_source": write.media_source,
        "media_id": write.media_id,
        "season": write.season,
        "episodes": write.episodes,
        "downloader": write.downloader,
        "hashes": write.hashes,
        "torrent_name": write.torrent_name,
        "source": write.source,
        "subscription_id": write.subscription_id,
        "payload": write.payload,
        "last_checked_at": write.last_checked_at,
    })
}

// ---------------------------------------------------------------------------
// 规则
// ---------------------------------------------------------------------------

/// Python `urlparse` 遇到方括号不配对的主机名抛错；Rust 跳过该地址改用下一个来源（有意差异）。
const MALFORMED_NETLOC_KEY: &str = "y.org:id=2";

fn evaluate(fn_name: &str, input: &Value, now: Timestamp, tz: &TimeZone) -> Value {
    let records: Vec<DownloadPendingSnapshot> = input
        .get("records")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(mk_snapshot).collect())
        .unwrap_or_default();
    match fn_name {
        "parse_subscription_id" => json!(pending::parse_subscription_id(opt_str(input, "source"))),
        "pending_target_key" => json!(pending::build_pending_target_key(
            mk_media(&input["media"]).as_ref()
        )),
        "pending_key" => json!(pending::build_pending_key(
            opt_str(input, "target_key").unwrap(),
            input["season"].as_i64(),
            opt_ints(&input["episodes"]).as_deref(),
            &strings(&input["hashes"]),
            opt_str(input, "resource").unwrap(),
        )),
        "selection" => pending::serialize_episode_selection(
            pending::deserialize_episode_selection(&input["raw"]).as_ref(),
        ),
        "pending_scope" => {
            let (whole, episodes) = pending::pending_blocked_tv_scope(
                &records,
                opt_str(input, "target_key").unwrap(),
                input["season"].as_i64().unwrap(),
            );
            json!({"whole": whole, "episodes": episodes.into_iter().collect::<Vec<_>>()})
        }
        "pending_blocks" => {
            let target = opt_str(input, "target_key").unwrap();
            json!({
                "movie": pending::pending_blocks_movie(&records, target).map(|hit| hit.pending_key.clone()),
                "tv": pending::pending_blocks_tv_seasons(&records, target, &ints(&input["seasons"])),
            })
        }
        "pending_scan" => {
            let missing: Vec<(i64, MissingSeason)> = input["missing"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pair| {
                    let info = &pair[1];
                    (
                        pair[0].as_i64().unwrap(),
                        MissingSeason {
                            episodes: ints(&info["episodes"]),
                            total_episode: info["total_episode"].as_i64().unwrap(),
                            start_episode: info["start_episode"].as_i64(),
                        },
                    )
                })
                .collect();
            json!(
                pending::pending_targets_for_scan(
                    &records,
                    opt_str(input, "target_key").unwrap(),
                    media_type(&input["media_type"]),
                    &missing,
                )
                .into_iter()
                .collect::<Vec<_>>()
            )
        }
        "rate_limit_cooldown" => json!(failure::rate_limit_cooldown(opt_str(input, "message"))),
        "resource_key" => json!({"key": failure::torrent_resource_key(
            mk_torrent(&input["torrent"]).as_ref()
        )}),
        "rejection" => ExistingTaskRejection::from_message(opt_str(input, "message")).map_or(
            Value::Null,
            |found| {
                json!({
                    "value": found.value(),
                    "resource_level": found.is_resource_level(),
                    "target_specific": found.is_target_specific(),
                })
            },
        ),
        "failure_ttl" => json!(failure::download_failure_ttl(
            opt_str(input, "message"),
            input["episode_probe"].as_bool().unwrap()
        )),
        "failure_fingerprint" => {
            let context = Context::new(&input["context"]);
            json!(failure::build_download_failure_fingerprint(
                context.borrow(),
                input["resource_backoff"].as_bool().unwrap(),
                opt_str(input, "source"),
                opt_str(input, "downloader_scope").unwrap_or_default(),
            ))
        }
        "existing_fingerprint" => {
            let context = Context::new(&input["context"]);
            let selection = mk_selection(&input["selection"]);
            json!(failure::build_existing_task_fingerprint(
                context.borrow(),
                opt_str(input, "downloader_scope").unwrap_or_default(),
                opt_ints(&input["episodes"]).as_deref(),
                input["target_specific"].as_bool().unwrap(),
                selection.as_ref(),
            ))
        }
        "record_failure" => {
            let context = Context::new(&input["context"]);
            let selection = mk_selection(&input["selection"]);
            let episodes = opt_ints(&input["episodes"]);
            let record = failure::build_failure_record(
                &FailureRecordInput {
                    context: context.borrow(),
                    error_msg: opt_str(input, "error_msg"),
                    downloader: opt_str(input, "downloader"),
                    source: opt_str(input, "source"),
                    episodes: episodes.as_deref(),
                    ttl_seconds: input["ttl_seconds"].as_i64(),
                    resource_backoff: input["resource_backoff"].as_bool().unwrap(),
                    downloader_scope: opt_str(input, "downloader_scope"),
                    selection: selection.as_ref(),
                },
                now,
                tz,
            );
            failure_record_json(record.as_ref())
        }
        "duplicate_backoff" => {
            let context = Context::new(&input["context"]);
            let episodes = opt_ints(&input["episodes"]);
            let record = failure::build_duplicate_backoff(
                context.borrow(),
                opt_str(input, "downloader"),
                opt_str(input, "source"),
                episodes.as_deref(),
                opt_str(input, "downloader_scope").unwrap_or_default(),
                now,
                tz,
            );
            failure_record_json(record.as_ref())
        }
        "unconfirmed" => unconfirmed(input, now, tz),
        "restore" => restore(&mk_snapshot(&input["record"])),
        other => panic!("未知规则 {other}"),
    }
}

fn unconfirmed(input: &Value, now: Timestamp, tz: &TimeZone) -> Value {
    let raw_context = &input["context"];
    let raw_media = &raw_context["media"];
    let context = Context::new(raw_context);
    let prepared = &input["prepared"];
    let selection = mk_selection(&input["selection"]);
    let episodes = opt_ints(&input["episodes"]);
    let file_list = strings(&prepared["file_list"]);
    let media_extensions = strings(&input["media_extensions"]);
    let selected_episodes = ints(&raw_context["selected_episodes"]);
    let payload = pending::serialize_pending_payload(&PendingPayloadInput {
        media: context.media.as_ref(),
        category: opt_str(raw_media, "category"),
        episode_group: opt_str(raw_media, "episode_group"),
        backdrop_path: opt_str(raw_media, "backdrop_path"),
        poster_path: opt_str(raw_media, "poster_path"),
        meta: context.meta.as_ref(),
        torrent: context.torrent.as_ref(),
        download_dir: opt_str(prepared, "download_dir").unwrap(),
        folder_name: opt_str(prepared, "folder_name"),
        file_list: &file_list,
        media_extensions: &media_extensions,
        download_episodes: opt_str(prepared, "download_episodes"),
        episodes: episodes.as_deref(),
        selection: selection.as_ref(),
        custom_words: opt_str(input, "custom_words"),
        username: opt_str(input, "username"),
        userid: input["userid"].clone(),
        channel: opt_str(input, "channel"),
        subscription_download: raw_context
            .get("subscription_download")
            .and_then(Value::as_object),
        origin_media: raw_context.get("origin_media").and_then(Value::as_object),
        downloader: opt_str(input, "downloader"),
        user_specified: input["user_specified"].as_bool().unwrap(),
        confirmed_full_coverage: raw_context
            .get("confirmed_full_coverage")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        selected_episodes: &selected_episodes,
    });
    let hashes = strings(&input["hashes"]);
    let media = context.media.clone().unwrap_or_default();
    let meta = context.meta.clone().unwrap_or_default();
    let torrent = context.torrent.clone().unwrap_or_default();
    pending::build_pending_write(
        UnconfirmedDownload {
            media: &media,
            meta: &meta,
            torrent: &torrent,
            episodes: episodes.as_deref(),
            task_hashes: &hashes,
            source: opt_str(input, "source"),
            downloader: opt_str(input, "downloader"),
            actual_downloader: opt_str(input, "actual_downloader"),
            site_downloader: opt_str(prepared, "site_downloader"),
            payload,
        },
        now,
        tz,
    )
    .as_ref()
    .map_or(Value::Null, pending_write_json)
}

fn restore(record: &DownloadPendingSnapshot) -> Value {
    let media = pending::restore_media(record);
    let meta = pending::restore_meta(record, media.media_type, &ParseOptions::empty());
    let torrent = pending::restore_torrent(record);
    json!({
        "media": {
            "type": media.media_type.as_str(),
            "title": media.title,
            "year": media.year,
            "media_source": media.media_source,
            "media_id": media.media_id,
            "category": media.category,
            "episode_group": media.episode_group,
            "poster_path": media.poster_path,
            "backdrop_path": media.backdrop_path,
        },
        "meta": {
            "type": meta.media_type.as_str(),
            "org_string": meta.org_string,
            "begin_season": meta.begin_season,
            "end_season": meta.end_season,
            "season": meta.season(),
            "episode": meta.episode(),
            "season_list": meta.season_list(),
            "episode_list": meta.episode_list(),
        },
        "torrent": {
            "site": torrent.site,
            "site_name": torrent.site_name,
            "title": torrent.title,
            "description": torrent.description,
            "size": torrent.size,
            "pri_order": torrent.pri_order,
        },
    })
}

#[test]
fn rules_match_python_contract() {
    let contract = load("rules.json");
    let now: Timestamp = contract["now"].as_str().unwrap().parse().unwrap();
    let tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    let cases = contract["cases"].as_array().unwrap();
    for (index, case) in cases.iter().enumerate() {
        let fn_name = case["fn"].as_str().unwrap();
        let actual = evaluate(fn_name, &case["input"], now, &tz);
        let mut expected = if case["output"].get("error").is_some() {
            json!({"key": MALFORMED_NETLOC_KEY})
        } else {
            case["output"].clone()
        };
        // Python 原样写入种子体积（整数 0 或浮点），列是浮点；Rust 写入值统一为 f64。
        if let Some(size) = expected
            .pointer_mut("/write/torrent_size")
            .filter(|size| size.is_number())
        {
            *size = json!(size.as_f64().unwrap());
        }
        if actual != expected {
            failures.push(format!(
                "第 {index} 例 {fn_name} {}：\n  期望 {expected}\n  实际 {actual}",
                case["input"].get("name").unwrap_or(&Value::Null)
            ));
        }
    }
    assert!(cases.len() >= 170, "规则样例数不足：{}", cases.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------
// 成功结算
// ---------------------------------------------------------------------------

const TABLES: [&str; 3] = ["downloadhistory", "downloadfiles", "outboxmessage"];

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

async fn reset(pool: &PgPool, seed: Option<&Map<String, Value>>) {
    for table in TABLES.iter().rev() {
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
    let Some(row) = seed else {
        return;
    };
    let types: Map<String, Value> = columns(pool, "outboxmessage")
        .await
        .into_iter()
        .map(|(name, kind)| (name, Value::String(kind)))
        .collect();
    let names: Vec<&String> = row.keys().collect();
    let values: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, name)| format!("CAST(${} AS {})", i + 1, types[*name].as_str().unwrap()))
        .collect();
    let sql = format!(
        "INSERT INTO outboxmessage ({}) VALUES ({})",
        names
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        values.join(", ")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for name in &names {
        let text = match &row[*name] {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            Value::Bool(flag) => Some(flag.to_string()),
            Value::Number(number) => Some(number.to_string()),
            other => Some(mp_core::pyjson::dumps_default(other)),
        };
        query = query.bind(text);
    }
    query.execute(pool).await.unwrap();
    sqlx::query(
        "SELECT setval(pg_get_serial_sequence('outboxmessage', 'id'), (SELECT max(id) FROM outboxmessage))",
    )
    .execute(pool)
    .await
    .unwrap();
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

fn history_write(raw: &Value) -> DownloadHistoryWrite {
    DownloadHistoryWrite {
        path: opt_text(raw, "path").unwrap(),
        media_type: opt_text(raw, "type").unwrap(),
        title: opt_text(raw, "title").unwrap(),
        year: opt_text(raw, "year"),
        media_source: opt_text(raw, "media_source"),
        media_id: opt_text(raw, "media_id"),
        seasons: opt_text(raw, "seasons"),
        episodes: opt_text(raw, "episodes"),
        image: opt_text(raw, "image"),
        poster: opt_text(raw, "poster"),
        downloader: opt_text(raw, "downloader"),
        download_hash: opt_text(raw, "download_hash"),
        torrent_name: opt_text(raw, "torrent_name"),
        torrent_description: opt_text(raw, "torrent_description"),
        torrent_site: opt_text(raw, "torrent_site"),
        userid: opt_text(raw, "userid"),
        username: opt_text(raw, "username"),
        channel: opt_text(raw, "channel"),
        date: opt_text(raw, "date"),
        note: Some(raw["note"].clone()).filter(|value| !value.is_null()),
        media_category_id: opt_text(raw, "media_category_id"),
        media_category: opt_text(raw, "media_category"),
        classification_rule_id: opt_text(raw, "classification_rule_id"),
        classification_policy_revision: raw["classification_policy_revision"]
            .as_i64()
            .map(|value| i32::try_from(value).unwrap()),
        classification_source: opt_text(raw, "classification_source"),
        episode_group: opt_text(raw, "episode_group"),
        custom_words: opt_text(raw, "custom_words"),
    }
}

fn file_write(raw: &Value) -> DownloadFileWrite {
    DownloadFileWrite {
        downloader: opt_text(raw, "downloader"),
        download_hash: opt_text(raw, "download_hash"),
        fullpath: opt_text(raw, "fullpath"),
        savepath: opt_text(raw, "savepath"),
        filepath: opt_text(raw, "filepath"),
        torrentname: opt_text(raw, "torrentname"),
        state: i32::try_from(raw["state"].as_i64().unwrap()).unwrap(),
    }
}

fn settlement(scenario: &Value) -> DownloadAddedSettlement {
    let event = &scenario["event"];
    DownloadAddedSettlement {
        history: history_write(&scenario["history"]),
        files: scenario["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(file_write)
            .collect(),
        event: DownloadAddedEvent {
            hash: opt_text(event, "hash"),
            context: event["context"].clone(),
            username: opt_text(event, "username"),
            downloader: opt_text(event, "downloader"),
            episodes: ints(&event["episodes"]),
            source: opt_text(event, "source"),
            task_action: opt_text(event, "task_action").unwrap(),
        },
        notification: scenario["notification"].as_object().cloned(),
        processing: scenario["processing"].as_object().unwrap().clone(),
    }
}

#[tokio::test]
async fn settlement_matches_python_contract() {
    let contract = load("outbox.json");
    let now: Timestamp = contract["now"].as_str().unwrap().parse().unwrap();
    let occurrence = contract["occurrence"].as_str().unwrap().to_owned();
    let db = TestDb::create("download_settlement").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let store = OutboxStore::new(pool.clone());
    let clock = ManualClock::new(now);
    let fixed = move || occurrence.clone();

    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        // 预置的 Outbox 行就是期望表里的那一行（导出脚本里的常量，回滚后原样保留）。
        let seed = scenario
            .get("seed_outbox")
            .and_then(Value::as_bool)
            .filter(|flag| *flag)
            .and_then(|_| scenario["tables"]["outboxmessage"][0].as_object());
        reset(&pool, seed).await;
        let published = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&published);
        let mode = scenario["publish"].as_str().unwrap().to_owned();
        let publish = move |event: Map<String, Value>| {
            sink.lock().unwrap().push(Value::Object(event));
            let result: EffectResult = match mode.as_str() {
                "raise" => Err("插件处理失败".to_owned()),
                "false" => Ok(false),
                _ => Ok(true),
            };
            async move { result }
        };
        let result = commit_download_added(
            &pool,
            &store,
            &clock,
            &fixed,
            &settlement(scenario),
            publish,
        )
        .await;
        let actual = match result {
            Ok(report) if report.errors.is_empty() => json!({"ok": true}),
            Ok(report) => json!({"post_commit": {
                "completed": report.completed,
                "pending": report.pending,
                "errors": report.errors,
            }}),
            Err(error) => {
                let text = error.to_string();
                if text.contains("duplicate key") || text.contains("唯一") {
                    json!({"error": "IntegrityError"})
                } else {
                    json!({"error": text})
                }
            }
        };
        if actual != scenario["result"] {
            failures.push(format!(
                "{name} 结果：\n  期望 {}\n  实际 {actual}",
                scenario["result"]
            ));
        }
        let published = Value::Array(published.lock().unwrap().clone());
        if published != scenario["published"] {
            failures.push(format!(
                "{name} 发布：\n  期望 {}\n  实际 {published}",
                scenario["published"]
            ));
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
