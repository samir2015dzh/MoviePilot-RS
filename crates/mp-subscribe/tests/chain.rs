//! 新增订阅与元数据检查的契约回放（工单 #79）。
//!
//! `contracts/subscribe_create/chain.json` 由 `scripts/export_subscribe_create_contract.py` 在 Python 版真实的
//! `SubscribeChain` 上导出。每个场景清空四张表、写种子行，依次执行操作：逐步比较返回值或异常类型，以及按次序记录的
//! 边界调用（识别、身份转换、补图、媒体库、总集数推算事件、通知、广播事件、自动搜索、完成对账、进度；载荷含键顺序），
//! 最后比较四张表全部列的 `::text` 原文。
//!
//! 另有不能由契约表达的并发用例：检查期间用户修改或删除订阅。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

mod chain_support;
mod scenario;

use std::path::PathBuf;
use std::sync::Arc;

use chain_support::{Fakes, Port, comparable, compare_tables, configure, media_info};
use mp_classify::model::{Category, Policy};
use mp_download::batch::NoExists;
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_subscribe::chain::{MediaRequest, SubscribeChain, SubscribeSettings, SubscriptionMedia};
use mp_subscribe::create::AddRequest;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::meta::build_subscribe_meta;
use mp_subscribe::metadata::SilentHost;
use mp_subscribe::missing::{MissingError, NO_SEASON};
use mp_subscribe::repository;
use mp_subscribe::{SubscribeError, SubscriptionService, SubscriptionSnapshot};
use scenario::{FixedClock, localize, mask, reset, tables};
use serde_json::{Value, json};
use sqlx::PgPool;
use test_db::TestDb;
use tracing_subscriber::layer::SubscriberExt as _;

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_create/chain.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn policy(raw: &Value) -> Policy {
    let mut policy = mp_classify::vocabulary::default_policy();
    policy.revision = raw["revision"].as_i64().unwrap();
    let categories = raw["categories"].as_array().unwrap().iter();
    policy.categories = categories
        .map(|c| serde_json::from_value::<Category>(c.clone()).unwrap())
        .collect();
    policy
}

fn chain(pool: &PgPool, fakes: &Arc<Fakes>, contract: &Value) -> SubscribeChain {
    let policy = policy(&contract["policy"]);
    let page = |page: &str| {
        let domain = contract["app_domain"].as_str().unwrap();
        Some(format!("http://{domain}/#/subscribe/{page}?tab=mysub"))
    };
    let port = Arc::new(Port(Arc::clone(fakes)));
    SubscribeChain {
        service: SubscriptionService::new(
            pool.clone(),
            Arc::new(FixedClock),
            fakes.publisher(),
            Arc::new(move || Some(policy.clone())),
        ),
        media: port.clone(),
        projector: port.clone(),
        settings: SubscribeSettings {
            tmdb_recognize_source: true,
            movie_url: page("movie"),
            tv_url: page("tv"),
        },
        bus: Some(fakes.bus()),
        messenger: port.clone(),
        new_search: port.clone(),
        completion: port.clone(),
        existence: Some(port),
        downloads: None,
    }
}

fn add_request(args: &Value) -> AddRequest {
    let text = |name: &str| args[name].as_str().map(str::to_owned);
    AddRequest {
        year: text("year"),
        mtype: args["mtype"].as_str().and_then(MediaType::from_zh),
        episode_group: text("episode_group"),
        season: args["season"].as_i64(),
        channel: text("channel"),
        source: text("source"),
        userid: args["userid"].clone(),
        username: text("username"),
        message: args["message"].as_bool().unwrap_or(true),
        exist_ok: args["exist_ok"].as_bool().unwrap_or(false),
        media_source: text("media_source"),
        media_id: text("media_id"),
        options: args["options"].as_object().cloned().unwrap_or_default(),
        ..AddRequest::new(args["title"].as_str().unwrap())
    }
}

/// Python 异常类型；识别与发布端口的错误在契约里都是 `RuntimeError`。
fn error_name(error: &SubscribeError) -> &'static str {
    match error {
        SubscribeError::Recognize(_) | SubscribeError::Effect(_) => "RuntimeError",
        SubscribeError::IdentityConflict => "SubscriptionIdentityConflictError",
        SubscribeError::Invalid(_) => "ValueError",
        _ => "其他",
    }
}

fn outcome(result: Result<Value, SubscribeError>) -> Value {
    match result {
        Ok(result) => json!({"result": result}),
        Err(error) => json!({"error": error_name(&error)}),
    }
}

fn missing_view(satisfied: bool, no_exists: &NoExists) -> Value {
    let seasons = no_exists.iter().map(|(key, seasons)| {
        let items: Vec<Value> = seasons
            .iter()
            .map(|(season, info)| {
                let mut episodes = info.episodes.clone();
                episodes.sort_unstable();
                json!([
                    (*season != NO_SEASON).then_some(season),
                    {
                        "episodes": episodes,
                        "require_complete_coverage": info.require_complete_coverage,
                        "season": info.season,
                        "start_episode": info.start_episode,
                        "total_episode": info.total_episode,
                    }
                ])
            })
            .collect();
        json!([key, items])
    });
    json!([satisfied, seasons.collect::<Vec<_>>()])
}

async fn load(pool: &PgPool, id: i64) -> SubscriptionSnapshot {
    let mut conn = pool.acquire().await.unwrap();
    repository::get(&mut conn, id).await.unwrap().unwrap()
}

/// 当前订阅、按它构造的元数据与指定的媒体。
async fn target(
    chain: &SubscribeChain,
    contract: &Value,
    pool: &PgPool,
    args: &Value,
) -> (SubscriptionSnapshot, MetaInfo, MediaInfo) {
    let subscribe = load(pool, args["id"].as_i64().unwrap()).await;
    let meta = build_subscribe_meta(&subscribe, &chain.media.parse_options()).unwrap();
    let own = subscribe
        .media_source
        .as_ref()
        .zip(subscribe.media_id.as_ref())
        .map(|(source, id)| format!("{source}:{id}"));
    let key = args["media"].as_str().map(str::to_owned).or(own);
    let key = key.unwrap_or_else(|| "themoviedb:100".into());
    let media = media_info(contract["media"].get(&key)).unwrap().unwrap();
    (subscribe, meta, media)
}

async fn execute(
    chain: &SubscribeChain,
    contract: &Value,
    host: &Port,
    pool: &PgPool,
    step: &Value,
) -> Value {
    let args = &step["args"];
    match step["op"].as_str().unwrap() {
        "add" => outcome(chain.add(add_request(args)).await.map(|added| json!(added))),
        "check" => {
            let reconcile = args["reconcile"].as_bool().unwrap();
            let checked = chain.check(host, reconcile, args["mtype"].as_str()).await;
            outcome(checked.map(|()| Value::Null))
        }
        "precheck" => {
            let (subscribe, meta, media) = target(chain, contract, pool, args).await;
            let updated = chain
                .refresh_total_before_completion(subscribe, &meta, &media, None)
                .await;
            outcome(updated.map(|s| Value::Object(s.to_dict())))
        }
        "missing" => {
            let (subscribe, meta, media) = target(chain, contract, pool, args).await;
            let accept = args["accept"].as_bool().unwrap_or(false);
            let found = chain
                .resolve_subscribe_missing(&subscribe, &meta, &media, None, accept)
                .await;
            match found {
                Ok((satisfied, no_exists)) => {
                    json!({"result": missing_view(satisfied, &no_exists)})
                }
                Err(MissingError::Existence(_)) => json!({"error": "MediaServerQueryError"}),
                Err(error) => json!({"error": error.to_string()}),
            }
        }
        other => panic!("未知操作 {other}"),
    }
}

/// 去掉进度。官方版的音乐订阅（种子里的「坏类型」）不更新，Python 会把它算进进度（工单 #120）。
fn without_progress(calls: &[String]) -> Vec<&String> {
    let other = |call: &&String| !call.starts_with("[\"progress\"");
    calls.iter().filter(other).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_chain_matches_python_contract() {
    let contract = contract();
    let db = TestDb::create("subscribe_chain").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let fakes = Fakes::new(&contract);
    let host = Port(Arc::clone(&fakes));
    let mut chain = chain(&pool, &fakes, &contract);
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let mut scenario = scenario.clone();
        if scenario["seed"].is_null() {
            scenario["seed"] = json!([]);
        }
        reset(&pool, &scenario).await;
        configure(&pool, &scenario).await;
        fakes.begin(&scenario);
        chain.settings.tmdb_recognize_source = scenario["recognize_source"].is_null();
        let steps = scenario["steps"].as_array().unwrap();
        let mut actual = Vec::new();
        for step in steps {
            let result = execute(&chain, &contract, &host, &pool, step).await;
            actual.push((result, Value::Array(fakes.take())));
        }
        let rows = tables(&pool).await;
        let masked = mask(&rows);
        for (index, (step, (result, calls))) in steps.iter().zip(actual).enumerate() {
            let mut want = localize(&step["outcome"]);
            if let Some(error) = want.get("error").cloned() {
                want = json!({"error": error});
            }
            let got = masked(&result);
            let at = format!("{name}#{index} {}", step["args"]);
            if name == "missing_scope" && step["args"] == json!({"id": 8}) {
                // 从第 20 集订起而资料里只有 12 集：Python 当作已经下完并删除订阅，这里继续等第 20 集。
                assert_eq!(want["result"], json!([true, []]), "{at}");
                let range = &got["result"][1][0][1][0][1];
                assert_eq!(got["result"][0], json!(false), "{at}");
                assert_eq!(range["episodes"], json!([20]), "{at}");
                continue;
            }
            if want != got {
                failures.push(format!("{at}\n  期望 {want}\n  实际 {got}"));
            }
            let want = comparable(&localize(&step["calls"]));
            let got = comparable(&masked(&calls));
            if name == "check_update" && matches!(index, 0 | 3) {
                assert_eq!(without_progress(&got), without_progress(&want), "{at}");
                assert!(!json!(got).to_string().contains("坏类型"), "{at}");
                continue;
            }
            if want != got {
                let first = want.iter().zip(&got).position(|(want, got)| want != got);
                let first = first.unwrap_or_else(|| want.len().min(got.len()));
                failures.push(format!(
                    "{at} 第 {first} 次调用（共 {} / {}）\n  期望 {:?}\n  实际 {:?}",
                    want.len(),
                    got.len(),
                    want.get(first),
                    got.get(first)
                ));
            }
        }
        let (want, got) = (localize(&scenario["tables"]), masked(&rows));
        compare_tables(name, &want, &got, &mut failures);
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 识别期间执行一次 SQL 的媒体替身：模拟用户在检查途中保存修改。
struct Interfering {
    port: Port,
    pool: PgPool,
    statement: &'static str,
}

impl SubscriptionMedia for Interfering {
    fn parse_options(&self) -> Arc<mp_meta::ParseOptions> {
        self.port.parse_options()
    }

    fn recognize<'a>(
        &'a self,
        meta: Option<&'a mut MetaInfo>,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            sqlx::query(self.statement)
                .execute(&self.pool)
                .await
                .unwrap();
            self.port.recognize(meta, request).await
        })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: Option<&'a str>,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.port
            .recognize_by_meta(meta, media_source, episode_group)
    }

    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        self.port.obtain_images(media)
    }
}

/// 预期的名称、总集数与缺失集数；`None` 表示订阅已删除。
type Expected = Option<(&'static str, i64, i64)>;

/// 检查期间的并发修改不会被开始时读到的快照覆盖。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_does_not_overwrite_concurrent_changes() {
    const SEED: &str = "INSERT INTO subscribe (name, year, type, media_source, media_id, season, state, \
        total_episode, lack_episode, username) \
        VALUES ('旧名', '2020', '电视剧', 'themoviedb', '100', 1, 'R', 10, 10, 'admin')";
    let contract = contract();
    let db = TestDb::create("subscribe_chain_race").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let fakes = Fakes::new(&contract);
    let cases: [(&str, Expected); 5] = [
        ("SELECT 1", Some(("剧甲", 12, 12))),
        (
            "UPDATE subscribe SET total_episode = 40, lack_episode = 40, manual_total_episode = 1",
            Some(("剧甲", 40, 40)),
        ),
        (
            "UPDATE subscribe SET total_episode = 8, lack_episode = 3",
            Some(("剧甲", 8, 3)),
        ),
        (
            "UPDATE subscribe SET media_id = '350', name = '换剧'",
            Some(("换剧", 10, 10)),
        ),
        ("DELETE FROM subscribe", None),
    ];
    for (statement, expected) in cases {
        reset(&pool, &json!({"seed": [SEED]})).await;
        fakes.begin(&json!({}));
        let mut chain = chain(&pool, &fakes, &contract);
        chain.media = Arc::new(Interfering {
            port: Port(Arc::clone(&fakes)),
            pool: pool.clone(),
            statement,
        });
        chain.check(&SilentHost, true, None).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let found = repository::get(&mut conn, 1).await.unwrap();
        let view = found.as_ref().map(|s| {
            let total = s.total_episode.unwrap();
            (s.name.as_str(), total, s.lack_episode.unwrap())
        });
        assert_eq!(view, expected, "{statement}");
    }
}

/// 没有接入媒体库时总集数回落采用新值，不因缺少端口中断检查。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_works_without_a_library() {
    let contract = contract();
    let db = TestDb::create("subscribe_chain_no_library").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let scenarios = contract["scenarios"].as_array().unwrap();
    let scenario = scenarios
        .iter()
        .find(|s| s["name"] == "check_decrease_satisfied")
        .unwrap();
    reset(&pool, scenario).await;
    let fakes = Fakes::new(&contract);
    fakes.begin(scenario);
    let mut chain = chain(&pool, &fakes, &contract);
    chain.existence = None;
    chain.bus = None;
    chain.check(&SilentHost, false, None).await.unwrap();
    assert_eq!(load(&pool, 1).await.total_episode, Some(8));
}

/// 检查的日志归集到该订阅自己的日志文件（#78 的作用域）。
#[tokio::test]
async fn check_is_logged_for_the_subscription() {
    let dir = std::env::temp_dir().join(format!("mp-subscribe-check-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (layer, handle) = mp_log::LogBuilder::new().console(std::io::sink()).build();
    handle.configure(&mp_log::LogConfig {
        debug: false,
        log_level: "INFO".into(),
        max_file_size_bytes: 5 * 1024 * 1024,
        backup_count: 3,
        console_format: mp_log::DEFAULT_CONSOLE_FORMAT.into(),
        file_format: mp_log::DEFAULT_FILE_FORMAT.into(),
        queue_size: 1000,
        log_path: dir.clone(),
    });
    let contract = contract();
    let db = TestDb::create("subscribe_chain_log").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let seed = "INSERT INTO subscribe (name, year, type, media_source, media_id, season, state, \
        total_episode, lack_episode, username) \
        VALUES ('旧名', '2020', '电视剧', 'themoviedb', '100', 1, 'R', 10, 10, 'admin')";
    reset(&pool, &json!({"seed": [seed]})).await;
    let fakes = Fakes::new(&contract);
    fakes.begin(&json!({}));
    let chain = chain(&pool, &fakes, &contract);
    {
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        chain.check(&SilentHost, true, None).await.unwrap();
    }
    assert!(handle.flush(std::time::Duration::from_secs(5)));
    let text = std::fs::read_to_string(dir.join("subscriptions/1.log")).unwrap_or_default();
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(text.contains("开始更新订阅元数据：旧名"), "{text}");
    assert!(text.contains("订阅元数据更新完成"), "{text}");
}
