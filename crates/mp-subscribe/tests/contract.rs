//! 订阅规则、仓储与写命令的契约回放（工单 #72）。
//!
//! `contracts/subscribe/` 由 `scripts/export_subscribe_contract.py` 在 Python 版上导出：
//!
//! - `rules.json`：洗版优先级与缺集规则、分类引用、公开视图、搜索到期、媒体类型与身份键，逐例比较。
//! - `repository.json`：每个场景清空四张表并写种子行，依次执行操作，逐步比较返回值、异常类型、发布的事件
//!   （含键顺序），最后比较四张表全部列的 `::text` 原文。
//!
//! 仓储部分需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines, clippy::float_cmp)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_classify::model::{Category, Policy};
use mp_classify::reference;
use mp_download::batch::{NoExists, NotExistMediaInfo};
use mp_download::submission::DownloadContext;
use mp_meta::{MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_runtime::clock::{Clock, format_local};
use mp_subscribe::activity::{self, ActivityQuery, ActivityScope, SubscriptionActivity};
use mp_subscribe::lookup::{BoxFuture, IdentityProjector, ProjectedIdentity};
use mp_subscribe::priority::{self, EpisodePriority};
use mp_subscribe::query::{SubscriptionQuery, subscription_search_due};
use mp_subscribe::repository::{self, SubscriptionFilter};
use mp_subscribe::service::{
    AfterCommit, ClassificationSnapshot, CreateRequest, UpdateOutcome, added_event_key,
    completion_event_key,
};
use mp_subscribe::{
    SubscribeError, SubscriptionActor, SubscriptionIdentity, SubscriptionPatch,
    SubscriptionService, SubscriptionSnapshot, history, meta, view,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::TestDb;

const TABLES: [&str; 4] = [
    "subscribe",
    "subscribehistory",
    "subscribeactivity",
    "outboxmessage",
];

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn fixed_now() -> Timestamp {
    "2026-12-10T08:00:00Z".parse().unwrap()
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        fixed_now()
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn cases<'a>(contract: &'a Value, name: &str) -> &'a Vec<Value> {
    contract[name].as_array().unwrap()
}

fn policy(raw: &Value) -> Policy {
    let mut policy = mp_classify::vocabulary::default_policy();
    policy.revision = raw["revision"].as_i64().unwrap();
    policy.categories = raw["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| serde_json::from_value::<Category>(c.clone()).unwrap())
        .collect();
    policy
}

// ---------------------------------------------------------------------------
// 规则
// ---------------------------------------------------------------------------

/// 样例快照：未给出的字段取空值，标识、名称与状态取导出脚本的缺省值。
fn snapshot(raw: &Value) -> SubscriptionSnapshot {
    let json_field = |name: &str| raw.get(name).filter(|v| !v.is_null()).cloned();
    SubscriptionSnapshot {
        id: raw["id"].as_i64().unwrap_or(1),
        name: text(&raw["name"]).unwrap_or_else(|| "名".into()),
        state: text(&raw["state"]).unwrap_or_else(|| "R".into()),
        year: text(&raw["year"]),
        media_type: text(&raw["type"]),
        media_source: text(&raw["media_source"]),
        media_id: text(&raw["media_id"]),
        season: raw["season"].as_i64(),
        total_episode: raw["total_episode"].as_i64(),
        start_episode: raw["start_episode"].as_i64(),
        lack_episode: raw["lack_episode"].as_i64(),
        note: json_field("note"),
        best_version: raw["best_version"].as_i64(),
        best_version_full: raw["best_version_full"].as_i64(),
        current_priority: raw["current_priority"].as_i64(),
        episode_priority: json_field("episode_priority"),
        last_search: text(&raw["last_search"]),
        date: text(&raw["date"]),
        search_interval: raw["search_interval"].as_i64(),
        ..SubscriptionSnapshot::default()
    }
}

fn no_exists(raw: &Value) -> Option<NoExists> {
    raw.as_object().map(|map| {
        map.iter()
            .map(|(key, seasons)| {
                let seasons = seasons
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|info| {
                        (
                            info["season"].as_i64().unwrap(),
                            NotExistMediaInfo {
                                season: info["season"].as_i64(),
                                episodes: ints(&info["episodes"]).unwrap(),
                                total_episode: info["total_episode"].as_i64(),
                                start_episode: info["start_episode"].as_i64(),
                                require_complete_coverage: false,
                            },
                        )
                    })
                    .collect::<IndexMap<_, _>>();
                (key.clone(), seasons)
            })
            .collect()
    })
}

fn plain_no_exists(value: Option<NoExists>) -> Value {
    value.map_or(Value::Null, |map| {
        map.into_iter()
            .map(|(key, seasons)| {
                let items: Vec<Value> = seasons
                    .values()
                    .map(|info| {
                        json!({"season": info.season, "episodes": info.episodes, "total_episode": info.total_episode,
                               "start_episode": info.start_episode, "require_complete_coverage": info.require_complete_coverage})
                    })
                    .collect();
                (key, Value::Array(items))
            })
            .collect::<Map<_, _>>()
            .into()
    })
}

fn ints(value: &Value) -> Option<Vec<i64>> {
    value
        .as_array()
        .map(|items| items.iter().map(|v| v.as_i64().unwrap()).collect())
}

fn context(titles: &[MetaInfo], title: &Value, selected: &Value) -> DownloadContext {
    DownloadContext {
        meta: Some(titles[usize::try_from(title.as_u64().unwrap()).unwrap()].clone()),
        selected_episodes: ints(selected),
        ..DownloadContext::default()
    }
}

fn priorities(value: &EpisodePriority) -> Value {
    json!(value)
}

#[test]
fn priority_rules() {
    let contract = load("rules.json");
    let options = ParseOptions::default();
    let metas: Vec<MetaInfo> = cases(&contract, "titles")
        .iter()
        .map(|t| parse_metainfo(t.as_str().unwrap(), None, None, &options))
        .collect();
    let missing: Vec<Option<NoExists>> = cases(&contract, "no_exists")
        .iter()
        .map(no_exists)
        .collect();
    let levels = ints(&contract["priorities"]).unwrap();
    let samples = cases(&contract, "priority");
    assert!(samples.len() >= 180);
    for case in samples {
        let sub = snapshot(&case["snapshot"]);
        let expected = &case["expected"];
        let totals: Vec<Option<i64>> = cases(case, "totals").iter().map(Value::as_i64).collect();
        let per_total = |f: &dyn Fn(Option<i64>) -> Vec<i64>| -> Value {
            totals.iter().map(|t| f(*t)).collect()
        };
        let two = json!({"1": 100, "2": 50});
        let every: Value = (1..13)
            .map(|e: i64| (e.to_string(), json!(100)))
            .collect::<Map<_, _>>()
            .into();
        let keyed = |f: &dyn Fn(&str, Option<&NoExists>) -> Value| -> Value {
            missing
                .iter()
                .flat_map(|n| ["tmdb:100", "100"].map(|key| f(key, n.as_ref())))
                .collect()
        };
        let mut actual = json!({
            "full_enabled": priority::is_full_best_version_enabled(&sub),
            "episode_priority": priorities(&priority::get_episode_priority(&sub, None)),
            "targets": per_total(&|t| priority::get_best_version_target_episodes(&sub, t)),
            "downloaded": per_total(&|t| priority::get_downloaded_best_version_episodes(&sub, t)),
            "pending": per_total(&|t| priority::get_pending_best_version_episodes(&sub, None, t)),
            "pending_with": priority::get_pending_best_version_episodes(&sub, Some(&two), None),
            "lack": missing.iter().map(|n| priority::compute_lack_episode(&sub, n.as_ref())).collect::<Vec<_>>(),
            "current": priority::get_best_version_current_priority(&sub, None),
            "current_with": priority::get_best_version_current_priority(&sub, Some(&json!({"1": 80, "2": 90}))),
            "progress": priority::prepare_subscribe_progress_fields(&sub, None, None),
            "progress_touch": priority::prepare_subscribe_progress_fields(&sub, missing[2].as_ref(), Some(fixed_now())),
            "expansion": priority::prepare_best_version_total_expansion_fields(&sub, 14),
            "total_change": Vec::from([(14, 12), (2, 6), (5, 5), (0, 3)].map(|(new, old)| priority::prepare_total_episode_change_fields(&sub, new, old))),
            "complete": priority::is_best_version_complete(&sub, None),
            "complete_with": [
                priority::is_best_version_complete(&sub, None),
                priority::is_best_version_complete(&sub, Some(&every)),
                priority::is_best_version_complete(&sub, Some(&json!({"1": 100}))),
            ],
            "completed_episodes": priority::get_best_version_completed_episodes(&sub),
            "full_season": metas.iter().map(|m| priority::is_full_season_resource(m, &sub)).collect::<Vec<_>>(),
            "full_season_best": metas.iter().map(|m| priority::is_full_season_best_version_resource(m, &sub)).collect::<Vec<_>>(),
            "prefer_full_episode": levels.iter().map(|p| priority::should_prefer_full_pack_for_episode_best_version(&sub, *p)).collect::<Vec<_>>(),
            "prefer_full_initial": keyed(&|key, n| json!(priority::should_prefer_full_pack_for_initial_download(&sub, key, n))),
            "full_pack_first": keyed(&|key, n| plain_no_exists(priority::build_full_pack_first_no_exists(&sub, key, n))),
            "media_keys": priority::subscribe_media_keys(&sub),
            "media_key": priority::subscribe_media_key(&sub),
        });
        let (mut interested, mut candidate, mut annotate) = (Vec::new(), Vec::new(), Vec::new());
        for item in cases(case, "contexts") {
            let mut ctx = context(&metas, &item[0], &item[1]);
            let level = item[2].as_i64().unwrap();
            interested.push(json!(priority::get_best_version_interested_episodes(
                &sub, &ctx, level
            )));
            let accepted = priority::prepare_best_version_tv_candidate(&sub, &mut ctx, level);
            candidate.push(json!([accepted, ctx.allowed_episodes]));
            priority::annotate_subscription_download(&sub, &mut ctx);
            annotate.push(ctx.subscription_download.map_or(Value::Null, Value::Object));
        }
        actual["interested"] = json!(interested);
        actual["candidate"] = json!(candidate);
        actual["annotate"] = json!(annotate);
        for (name, want) in expected.as_object().unwrap() {
            let mut want = want.clone();
            if name == "progress_touch" && want.get("last_update").is_some() {
                want["last_update"] = json!(format_local(fixed_now()));
            }
            if name == "full_pack_first" && sub.season.is_none() {
                // 有意差异：Python 以 `None` 为季号构造缺集字典，Rust 的季号必须存在
                for item in want.as_array_mut().unwrap() {
                    if item.as_object().is_some_and(|m| {
                        m.values()
                            .flat_map(|s| s.as_array().unwrap())
                            .any(|s| s["season"].is_null())
                    }) {
                        *item = Value::Null;
                    }
                }
            }
            assert_eq!(
                actual[name], want,
                "{name} {}\n期望 {}",
                case["snapshot"], want
            );
        }
        assert_eq!(
            actual.as_object().unwrap().len(),
            expected.as_object().unwrap().len()
        );
    }
    // 与导出脚本 `child_rules` 的 `downloads` 相同
    let groups = json!([[[0, null], [1, null]], [[1, [9]], [2, null]], [[5, []]]]);
    let downloaded: Vec<Vec<i64>> = groups
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            let contexts: Vec<DownloadContext> = group
                .as_array()
                .unwrap()
                .iter()
                .map(|item| context(&metas, &item[0], &item[1]))
                .collect();
            priority::get_downloaded_episodes(&contexts)
        })
        .collect();
    assert_eq!(json!(downloaded), contract["downloaded_episodes"]);
}

#[test]
fn classification_references() {
    let contract = load("rules.json");
    let policy = policy(&contract["policy"]);
    for case in cases(&contract, "references") {
        let kind = Some(&case["type"]).filter(|t| !t.is_null());
        let actual = reference::resolve_category_reference(
            Some(&policy),
            Some(&case["id"]),
            Some(&case["path"]),
            kind,
        );
        let actual = json!({
            "category_id": actual.category_id, "path": actual.path, "state": actual.state.as_str(),
            "policy_revision": actual.policy_revision, "message": actual.message,
            "requested": actual.requested(), "stable": actual.stable(),
        });
        assert_eq!(actual, case["expected"], "{case}");
    }
    let missing =
        reference::resolve_category_reference(None, Some(&json!("x")), Some(&json!("a/b")), None);
    let expected = &contract["reference_unavailable"];
    assert_eq!(
        json!({"state": missing.state.as_str(), "message": missing.message, "path": missing.path}),
        *expected
    );
    for case in cases(&contract, "reference_payloads") {
        let payload = case["payload"].as_object().unwrap();
        let actual = match reference::normalize_reference_payload(
            Some(&policy),
            payload,
            Some(&case["type"]),
        ) {
            Ok(map) => json!({"value": map}),
            Err(message) => json!({"error": "ValueError", "message": message}),
        };
        let mut expected = case["expected"].clone();
        if let Some(raw) = expected["value"].as_str() {
            expected = json!({"value": serde_json::from_str::<Value>(raw).unwrap()});
        }
        assert_eq!(actual.to_string(), expected.to_string(), "{case}");
    }
}

#[test]
fn views_and_schedules() {
    let contract = load("rules.json");
    for case in cases(&contract, "views") {
        let actual = view::public_view(case["info"].as_object().unwrap());
        match case["expected"]["value"].as_str() {
            Some(raw) => {
                let expected: Value = serde_json::from_str(raw).unwrap();
                assert_eq!(
                    Value::Object(actual.unwrap()).to_string(),
                    expected.to_string(),
                    "{}",
                    case["info"]
                );
            }
            None => assert!(actual.is_err(), "{} => {actual:?}", case["info"]),
        }
    }
    let zone = TimeZone::get("Asia/Shanghai").unwrap();
    for case in cases(&contract, "search_due") {
        let actual = subscription_search_due(
            &snapshot(case),
            case["default"].as_i64().unwrap(),
            fixed_now(),
            &zone,
        );
        assert_eq!(json!(actual), case["expected"], "{case}");
    }
    for case in cases(&contract, "media_types") {
        let actual = meta::resolve_subscribe_media_type(case["input"].as_str());
        assert_eq!(
            json!(actual.map(mp_meta::MediaType::as_str)),
            case["expected"],
            "{case}"
        );
    }
    for case in cases(&contract, "metas") {
        let actual = match meta::build_subscribe_meta(
            &snapshot(&case["snapshot"]),
            &ParseOptions::default(),
        ) {
            Ok(meta) => json!({"value": {
                "name": meta.name(), "year": meta.year, "begin_season": meta.begin_season,
                "type": meta.media_type.as_str(), "media_source": meta.media_source.map(mp_meta::MediaSource::as_str),
                "media_id": meta.media_id,
            }}),
            Err(error) => json!({"error": "ValueError", "message": error.to_string()}),
        };
        assert_eq!(actual, case["expected"], "{case}");
    }
    for case in cases(&contract, "identity_keys") {
        let actual = repository::identity_key(case["values"].as_object().unwrap());
        assert_eq!(json!(actual), case["expected"], "{case}");
    }
    for case in cases(&contract, "event_keys") {
        let info = case["info"].as_object().unwrap();
        assert_eq!(
            json!(added_event_key(7, info, "occ")),
            case["added"],
            "{case}"
        );
        assert_eq!(
            json!(completion_event_key(7, info, "occ")),
            case["completed"],
            "{case}"
        );
    }
}

// ---------------------------------------------------------------------------
// 仓储与命令
// ---------------------------------------------------------------------------

struct TableProjector(HashMap<String, Value>);

impl IdentityProjector for TableProjector {
    fn project<'a>(
        &'a self,
        identity: &'a SubscriptionIdentity,
    ) -> BoxFuture<'a, Result<Option<ProjectedIdentity>, String>> {
        Box::pin(async move {
            if identity.media_id == "bad" {
                return Err("投影失败".into());
            }
            let key = format!("{}:{}", identity.media_source, identity.media_id);
            Ok(self
                .0
                .get(&key)
                .filter(|v| !v.is_null())
                .map(|v| ProjectedIdentity {
                    media_id: v["id"]
                        .as_str()
                        .map_or_else(|| v["id"].to_string(), str::to_owned),
                    season: v["season"].as_i64(),
                }))
        })
    }
}

type Events = Arc<Mutex<Vec<(String, String)>>>;

struct World {
    pool: PgPool,
    service: SubscriptionService,
    projector: Arc<TableProjector>,
    events: Events,
    failing: Arc<AtomicBool>,
}

fn world(pool: &PgPool, contract: &Value) -> World {
    let events: Events = Arc::default();
    let failing = Arc::new(AtomicBool::new(false));
    let policy = policy(&contract["policy"]);
    let (sink, fail) = (events.clone(), failing.clone());
    World {
        pool: pool.clone(),
        service: SubscriptionService::new(
            pool.clone(),
            Arc::new(FixedClock),
            Arc::new(move |kind, payload| {
                if fail.load(Ordering::SeqCst) {
                    return Err("事件总线故障".into());
                }
                let data = Value::Object(payload.clone()).to_string();
                sink.lock().unwrap().push((kind.value().to_owned(), data));
                Ok(())
            }),
            Arc::new(move || Some(policy.clone())),
        ),
        projector: Arc::new(TableProjector(
            contract["projections"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )),
        events,
        failing,
    }
}

fn identity(raw: &Value) -> SubscriptionIdentity {
    SubscriptionIdentity {
        media_source: text(&raw["media_source"]).unwrap(),
        media_id: text(&raw["media_id"]).unwrap(),
        media_type: text(&raw["type"]),
        season: raw["season"].as_i64(),
        episode_group: text(&raw["episode_group"]),
    }
}

fn actor(args: &Value) -> SubscriptionActor {
    let name = text(&args["user"]).unwrap();
    SubscriptionActor {
        is_superuser: name == "admin",
        name,
    }
}

fn dumps(items: &[SubscriptionSnapshot]) -> Value {
    items.iter().map(|s| Value::Object(s.to_dict())).collect()
}

fn dump(item: Option<&SubscriptionSnapshot>) -> Value {
    item.map_or(Value::Null, |s| Value::Object(s.to_dict()))
}

fn activity_value(event: &SubscriptionActivity) -> Value {
    json!({
        "activity_key": event.activity_key, "event_id": event.event_id, "kind": event.kind, "source": event.source,
        "status": event.status, "started_at": event.started_at, "finished_at": event.finished_at,
        "counts": event.counts, "details": event.details, "tracking": event.tracking,
    })
}

fn optional_activity(event: Option<&SubscriptionActivity>) -> Value {
    event.map_or(Value::Null, activity_value)
}

fn activity_from(raw: &Value) -> SubscriptionActivity {
    let field = |name: &str| text(&raw[name]).unwrap();
    let object = |name: &str| raw[name].as_object().unwrap().clone();
    SubscriptionActivity {
        activity_key: field("activity_key"),
        event_id: field("event_id"),
        kind: field("kind"),
        source: field("source"),
        status: field("status"),
        started_at: field("started_at"),
        finished_at: text(&raw["finished_at"]),
        counts: object("counts"),
        details: object("details"),
        tracking: object("tracking"),
    }
}

fn after_commit(kind: &Value, events: &Events) -> Option<AfterCommit<'static>> {
    let events = events.clone();
    match kind.as_str().unwrap() {
        "none" => None,
        "fail" => Some(Box::new(|_| {
            Box::pin(async { Err("提交后编排失败".to_owned()) })
        })),
        _ => Some(Box::new(move |id| {
            Box::pin(async move {
                events
                    .lock()
                    .unwrap()
                    .push(("after_commit".into(), id.to_string()));
                Ok(())
            })
        })),
    }
}

/// 异常名同 Python；数据库错误与 Rust 在写入前拒绝的非法值都只比较「失败」。
fn error_value(error: &SubscribeError) -> Value {
    let name = match error {
        SubscribeError::Db(_) => return json!({"error": "DatabaseError"}),
        SubscribeError::IdentityConflict => "SubscriptionIdentityConflictError",
        SubscribeError::CompletionConflict(_) => "SubscriptionCompletionConflictError",
        SubscribeError::Invalid(_) => "ValueError",
        _ => "RuntimeError",
    };
    json!({"error": name, "message": error.to_string()})
}

async fn execute(world: &World, op: &str, args: &Value) -> Result<Value, SubscribeError> {
    let pool = &world.pool;
    let mut conn = pool.acquire().await?;
    let conn = &mut *conn;
    let s = |name: &str| args[name].as_str().unwrap();
    let opt = |name: &str| args[name].as_str();
    let id = || args["id"].as_i64().unwrap();
    let (page, count) = (args["page"].as_i64(), args["count"].as_i64());
    let query = || SubscriptionQuery::new(pool.clone(), world.projector.clone());
    let views = |items: Vec<Map<String, Value>>| -> Value {
        items.into_iter().map(Value::Object).collect()
    };
    let filter = SubscriptionFilter {
        state: opt("state"),
        username: opt("username"),
        media_type: opt("mtype"),
    };
    let history_values = |items: Vec<mp_subscribe::SubscriptionHistorySnapshot>| -> Value {
        items.iter().map(|h| Value::Object(h.to_dict())).collect()
    };
    Ok(match op {
        "get" => dump(repository::get(conn, id()).await?.as_ref()),
        "list" => dumps(&repository::list(conn, &filter, page, count).await?),
        "list_by_username" => dumps(
            &repository::list_by_username(
                conn,
                s("username"),
                opt("state"),
                opt("mtype"),
                page,
                count,
            )
            .await?,
        ),
        "count" => json!(repository::count(conn, &filter).await?),
        "list_by_media_identity" => {
            dumps(&repository::list_by_media_identity(conn, s("source"), s("id")).await?)
        }
        "list_by_title" => {
            dumps(&repository::list_by_title(conn, s("title"), args["season"].as_i64()).await?)
        }
        "list_by_type" => dumps(
            &repository::list_by_type(
                conn,
                s("mtype"),
                args["days"].as_i64().unwrap(),
                fixed_now(),
            )
            .await?,
        ),
        "get_by" => dump(
            repository::get_by(conn, &identity(&args["identity"]))
                .await?
                .as_ref(),
        ),
        "exists" => json!(repository::exists(conn, &identity(&args["identity"])).await?),
        "search_ids" => json!(
            repository::list_search_ids(conn, opt("username"), s("state"), opt("mtype")).await?
        ),
        "reference_rewrite" => dumps(&repository::list_for_reference_rewrite(conn).await?),
        "history_get" => history::get(conn, id())
            .await?
            .map_or(Value::Null, |h| Value::Object(h.to_dict())),
        "history_list" => history_values(
            history::list(
                conn,
                s("mtype"),
                opt("username"),
                page.unwrap_or(1),
                count.unwrap_or(30),
            )
            .await?,
        ),
        "history_count" => json!(history::count(conn, s("mtype"), opt("username")).await?),
        "history_exists" => json!(history::exists(conn, &identity(&args["identity"])).await?),
        "activity_get" => {
            optional_activity(activity::get(conn, s("key"), s("event")).await?.as_ref())
        }
        "activity_event" => {
            optional_activity(activity::get_event(conn, s("event")).await?.as_ref())
        }
        "activity_page" => activity::page(
            conn,
            s("key"),
            &ActivityQuery {
                kind: opt("kind"),
                since: opt("since"),
                until: opt("until"),
                before: opt("before"),
            },
            args["limit"].as_i64().unwrap(),
        )
        .await?
        .iter()
        .map(activity_value)
        .collect(),
        "activity_list" | "activity_one" => {
            let scope = ActivityScope {
                subscription_id: id(),
                history: args["history"].as_bool().unwrap_or(false),
                username: s("user"),
                is_superuser: s("user") == "admin",
            };
            if op == "activity_one" {
                optional_activity(
                    activity::get_accessible(conn, &scope, s("event"))
                        .await?
                        .as_ref(),
                )
            } else {
                let limit = usize::try_from(args["limit"].as_u64().unwrap()).unwrap();
                let filter = ActivityQuery {
                    kind: opt("kind"),
                    before: opt("before"),
                    ..ActivityQuery::default()
                };
                activity::list_accessible(conn, &scope, &filter, limit)
                    .await?
                    .map_or(Value::Null, |(items, cursor)| {
                        json!([items.iter().map(activity_value).collect::<Vec<_>>(), cursor])
                    })
            }
        }
        "activity_save" => {
            activity::save(conn, &activity_from(&args["event"])).await?;
            Value::Null
        }
        "reclaim_orphans" => {
            json!(activity::reclaim_orphans(conn, args["limit"].as_i64().unwrap()).await?)
        }
        "public_list" => views(query().list_public(opt("username"), page, count).await?),
        "public_count" => json!(query().count_public(opt("username")).await?),
        "public_get" => query()
            .get_public(id())
            .await?
            .map_or(Value::Null, Value::Object),
        "public_by_identity" => views(query().list_by_media_identity(s("source"), s("id")).await?),
        "projected" => views(
            query()
                .list_by_projected_identity(&identity(&args["identity"]), opt("username"))
                .await?,
        ),
        "by_metadata" => views(
            query()
                .list_by_video_metadata(
                    s("title"),
                    opt("year"),
                    meta::media_type_from_value(s("mtype")).unwrap(),
                    args["season"].as_i64(),
                )
                .await?,
        ),
        "public_history" => views(
            query()
                .list_history(
                    s("mtype"),
                    opt("username"),
                    page.unwrap_or(1),
                    count.unwrap_or(30),
                )
                .await?,
        ),
        "public_history_count" => json!(query().count_history(s("mtype"), opt("username")).await?),
        "media_exists" => {
            let media = MediaInfo::from_dict(args["media"].as_object().unwrap()).unwrap();
            let meta = args["season"].as_i64().map(|season| {
                let mut meta = parse_metainfo("占位", None, None, &ParseOptions::default());
                meta.begin_season = Some(season);
                meta
            });
            json!(query().exists(&media, meta.as_ref()).await?)
        }
        "by_source" => match args["keyword"].as_object() {
            None => Value::Null,
            Some(keyword) => dump(query().get_by_source(keyword).await?.as_ref()),
        },
        "add" => {
            let request = CreateRequest {
                identity: identity(&args["identity"]),
                patch: SubscriptionPatch::new(args["payload"].as_object().unwrap().clone())?,
                username: text(&args["username"]),
                notification: args["notification"].as_object().cloned(),
                occurrence_id: text(&args["occurrence"]),
                after_commit: after_commit(&args["effect"], &world.events),
            };
            json!(world.service.create(request).await?)
        }
        "add_media" => {
            let media = MediaInfo::from_dict(args["media"].as_object().unwrap()).unwrap();
            let settings = args["settings"].as_object().unwrap().clone();
            match world.service.translate(&media, settings)? {
                Some(request) => json!(world.service.create(request).await?),
                None => json!(mp_subscribe::service::INCOMPLETE_IDENTITY),
            }
        }
        "update" | "status" | "reset" => {
            let who = actor(args);
            let mutation = match op {
                "update" => {
                    let payload = args["payload"].as_object().unwrap().clone();
                    let outcome = world
                        .service
                        .update(id(), &who, opt("scene").unwrap_or("update"), |_| {
                            Ok::<_, std::convert::Infallible>(payload)
                        })
                        .await?;
                    match outcome {
                        UpdateOutcome::Updated(mutation) => Some(*mutation),
                        _ => None,
                    }
                }
                "status" => world.service.update_status(id(), s("state"), &who).await?,
                _ => world.service.reset(id(), &who).await?,
            };
            mutation.map_or(Value::Null, |m| {
                json!({"snapshot": m.snapshot.to_dict(), "old": m.old, "new": m.new,
                       "event_published": m.event_published, "pending_effects": m.pending_effects})
            })
        }
        "delete" => json!(world.service.delete(id(), &actor(args)).await?.as_str()),
        "delete_history" => json!(
            world
                .service
                .delete_history(id(), &actor(args))
                .await?
                .as_str()
        ),
        "delete_identity" => json!(
            world
                .service
                .delete_by_identity(s("source"), s("id"), args["season"].as_i64(), &actor(args))
                .await?
        ),
        "complete" => {
            let mut info = match args["snapshot"].as_object() {
                Some(info) => info.clone(),
                None => repository::get(conn, id()).await?.unwrap().to_dict(),
            };
            if let Some(extra) = args["override"].as_object() {
                info.extend(extra.clone());
            }
            let raw = &args["classification"];
            let classification = raw.is_object().then(|| ClassificationSnapshot {
                category_id: text(&raw["category_id"]),
                path: Some(
                    raw["category_path"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p.as_str().unwrap())
                        .collect::<Vec<_>>()
                        .join("/"),
                ),
                rule_id: text(&raw["rule_id"]),
                policy_revision: raw["policy_revision"].as_i64(),
                source: text(&raw["source"]),
            });
            let fail = opt("notify") == Some("fail");
            let events = world.events.clone();
            world
                .service
                .complete(
                    id(),
                    &info,
                    args["media"].as_object().unwrap(),
                    args["notification"].as_object(),
                    classification.as_ref(),
                    || async move {
                        if fail {
                            return Err("通知失败".into());
                        }
                        events
                            .lock()
                            .unwrap()
                            .push(("notify".into(), String::new()));
                        Ok(())
                    },
                )
                .await?;
            Value::Null
        }
        other => panic!("未知操作 {other}"),
    })
}

async fn tables(pool: &PgPool) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name::text FROM information_schema.columns WHERE table_name = $1 ORDER BY ordinal_position",
        )
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap();
        let select = columns
            .iter()
            .map(|c| format!("{c}::text"))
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
                (0..columns.len())
                    .map(|i| json!(row.get::<Option<String>, _>(i)))
                    .collect()
            })
            .collect();
        out.insert(table.to_owned(), json!({"columns": columns, "rows": rows}));
    }
    Value::Object(out)
}

/// 文本里的 32 位十六进制标识。
fn hex_tokens(text: &str) -> Vec<(usize, &str)> {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let bytes = text.as_bytes();
    let (mut out, mut start) = (Vec::new(), 0);
    while start < bytes.len() {
        let end = (start..bytes.len())
            .find(|i| !hex(bytes[*i]))
            .unwrap_or(bytes.len());
        if end - start == 32 {
            out.push((start, &text[start..end]));
        }
        start = end + 1;
    }
    out
}

fn walk(value: &Value, order: &HashMap<String, String>) -> Value {
    match value {
        Value::String(text) => {
            let mut out = text.clone();
            for (start, token) in hex_tokens(text).into_iter().rev() {
                let to = order.get(token).map_or("<hex>", String::as_str);
                out.replace_range(start..start + 32, to);
            }
            Value::String(out)
        }
        Value::Array(items) => items.iter().map(|v| walk(v, order)).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.clone(), walk(v, order)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// 与导出脚本相同：随机标识按在各表中首次出现的次序编号，不在表里的写成 `<hex>`。
fn mask(tables: &Value) -> impl Fn(&Value) -> Value + use<> {
    let mut order: HashMap<String, String> = HashMap::new();
    for table in TABLES {
        for cell in tables[table]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
        {
            for (_, token) in hex_tokens(cell.as_str().unwrap_or("")) {
                let next = format!("<hex:{}>", order.len() + 1);
                order.entry(token.to_owned()).or_insert(next);
            }
        }
    }
    move |value| walk(value, &order)
}

/// 本地时刻列按进程时区写入；契约在 `Asia/Shanghai` 下导出，换成本进程的写法再比较。
fn localize(value: &Value) -> Value {
    let text = value
        .to_string()
        .replace("2026-12-10 16:00:00", &format_local(fixed_now()));
    serde_json::from_str(&text).unwrap()
}

async fn reset(pool: &PgPool, scenario: &Value) {
    for table in TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "TRUNCATE {table} RESTART IDENTITY"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
    for statement in scenario["seed"].as_array().unwrap() {
        sqlx::query(sqlx::AssertSqlSafe(statement.as_str().unwrap().to_owned()))
            .execute(pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn repository_scenarios() {
    let contract = load("repository.json");
    let db = TestDb::create("subscribe_repository").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let world = world(&pool, &contract);
    let mut names = BTreeSet::new();
    for scenario in cases(&contract, "scenarios") {
        let name = scenario["name"].as_str().unwrap();
        names.insert(name);
        reset(&pool, scenario).await;
        let mut results = Vec::new();
        for step in cases(scenario, "steps") {
            let (op, args) = (step["op"].as_str().unwrap(), &step["args"]);
            world.events.lock().unwrap().clear();
            world
                .failing
                .store(args["publish"] == "fail", Ordering::SeqCst);
            let result = match execute(&world, op, args).await {
                Ok(value) => json!({"value": value}),
                Err(error) => error_value(&error),
            };
            results.push((result, world.events.lock().unwrap().clone()));
        }
        let actual_tables = tables(&pool).await;
        let masked = mask(&actual_tables);
        for (index, (step, (result, events))) in
            cases(scenario, "steps").iter().zip(&results).enumerate()
        {
            let label = format!("{name} 第 {index} 步 {} {}", step["op"], step["args"]);
            assert_eq!(masked(result), localize(&step["result"]), "{label}");
            let events: Vec<Value> = events
                .iter()
                .map(|(event, data)| {
                    let data: Value = serde_json::from_str(data).unwrap_or(json!(data));
                    masked(&json!({"event": event, "data": data}))
                })
                .collect();
            let expected: Vec<Value> = cases(step, "events")
                .iter()
                .map(|e| {
                    let raw = e["data"].as_str().unwrap();
                    let data = serde_json::from_str(raw).unwrap_or(json!(raw));
                    localize(&json!({"event": e["event"], "data": data}))
                })
                .collect();
            assert_eq!(
                json!(events).to_string(),
                json!(expected).to_string(),
                "{label} 事件"
            );
        }
        let (actual, expected) = (masked(&actual_tables), localize(&scenario["tables"]));
        for table in TABLES {
            assert_eq!(actual[table]["columns"], expected[table]["columns"]);
            let (a, b) = (
                cases(&actual[table], "rows"),
                cases(&expected[table], "rows"),
            );
            assert_eq!(a.len(), b.len(), "{name} {table} 行数");
            for (x, y) in a.iter().zip(b) {
                for (i, column) in cases(&expected[table], "columns").iter().enumerate() {
                    assert_eq!(x[i], y[i], "{name} {table}[id={}].{column}", y[0]);
                }
            }
        }
    }
    assert_eq!(names.len(), 11);
}
