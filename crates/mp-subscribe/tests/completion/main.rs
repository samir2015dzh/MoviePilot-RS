//! 订阅完成判定、下载结算、进度、引用清理与候选提交的契约回放（工单 #80）。
//!
//! `contracts/subscribe_completion/completion.json` 由 `scripts/export_subscribe_completion_contract.py` 在 Python 版
//! 真实的 `SubscribeChain` 上导出。每个场景清空四张表、写种子行，依次执行操作：逐步比较返回值或异常类型，以及按次序
//! 记录的边界调用（媒体库、下载链、否决事件、通知、广播事件；载荷含键顺序），最后比较四张表全部列的 `::text` 原文。
//!
//! 唯一的换算：Python 的完成事件与历史取进度写入前的快照，Rust 取删除前的当前行。期望值按同一步里最后一次
//! `SubscribeModified` 的当前行改写后再严格比较，且只允许 `lack_episode` 与 `current_priority` 不同。
//!
//! 带 `deviation` 的场景是有意不照搬的行为，在 `deviations_keep_subscriptions` 里逐个断言。并发用例见 `races.rs`。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../chain_support/mod.rs"]
mod chain_support;
mod races;
#[path = "../scenario/mod.rs"]
mod scenario;
mod support;
#[path = "../../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::sync::Arc;

use chain_support::{Fakes, compare_tables, configure};
use mp_meta::{MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_subscribe::chain::SubscribeChain;
use mp_subscribe::completion::CompletionCheck;
use mp_subscribe::meta::build_subscribe_meta;
use mp_subscribe::missing::MissingError;
use mp_subscribe::policy::{
    CandidateRequest, parse_source_keyword, source_keyword, states_for_search,
};
use mp_subscribe::priority::subscribe_media_key;
use mp_subscribe::{SubscribeError, SubscriptionSnapshot, repository};
use mp_transfer::snapshot::{media_to_dict, meta_to_dict};
use scenario::{localize, mask, reset, tables};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::{
    Downloads, SHOW, chain, contract, ordered, scope, scope_view, title, with_current_rows,
};
use test_db::TestDb;

const CONFIG_KEYS: [&str; 7] = [
    "RssSites",
    "UserFilterRuleGroups",
    "SearchFilterRuleGroups",
    "SubscribeFilterRuleGroups",
    "BestVersionFilterRuleGroups",
    "DefaultMovieSubscribeConfig",
    "DefaultTvSubscribeConfig",
];

/// Python 异常类型；端口的错误在契约里都是 `RuntimeError`。
fn failure(error: &MissingError) -> Value {
    let name = match error {
        MissingError::Subscribe(SubscribeError::Effect(_) | SubscribeError::Download(_)) => {
            "RuntimeError"
        }
        MissingError::Existence(_) => "MediaServerQueryError",
        _ => return json!({"error": error.to_string()}),
    };
    json!({"error": name})
}

struct Bench<'a> {
    chain: &'a SubscribeChain,
    downloads: &'a Downloads,
    pool: &'a PgPool,
}

impl Bench<'_> {
    async fn load(&self, id: &Value) -> SubscriptionSnapshot {
        let mut conn = self.pool.acquire().await.unwrap();
        let found = repository::get(&mut conn, id.as_i64().unwrap()).await;
        found.unwrap().unwrap()
    }

    /// 当前订阅、按它构造的元数据与媒体。
    async fn target(&self, args: &Value) -> (SubscriptionSnapshot, MetaInfo, MediaInfo) {
        let subscribe = self.load(&args["id"]).await;
        let meta = build_subscribe_meta(&subscribe, &ParseOptions::default()).unwrap();
        let identity = subscribe
            .media_source
            .as_ref()
            .zip(subscribe.media_id.as_ref());
        let key = identity.map_or_else(|| SHOW.to_owned(), |(source, id)| format!("{source}:{id}"));
        let media = self.downloads.media(&key);
        (subscribe, meta, media)
    }

    async fn configs(&self) -> Value {
        let found: Vec<(String, String)> = sqlx::query_as(
            "SELECT key, value::text FROM systemconfig WHERE key = ANY($1) ORDER BY key",
        )
        .bind(CONFIG_KEYS.map(str::to_owned).to_vec())
        .fetch_all(self.pool)
        .await
        .unwrap();
        let found = found.into_iter();
        let found = found.map(|(key, value)| (key, serde_json::from_str(&value).unwrap()));
        Value::Object(found.collect::<Map<_, _>>())
    }

    /// 引用清理后的配置；被拒绝时带原因。
    async fn references(&self, changed: Result<Vec<i64>, SubscribeError>) -> Value {
        match changed {
            Ok(_) => self.configs().await,
            Err(SubscribeError::Invalid(reason)) => {
                json!({"rejected": reason, "configs": self.configs().await})
            }
            Err(error) => panic!("{error}"),
        }
    }

    async fn submit(&self, args: &Value) -> Result<Value, MissingError> {
        let mut subscribe = self.load(&args["id"]).await;
        let key = subscribe_media_key(&subscribe).unwrap_or_default();
        for (name, value) in args["prepared"].as_object().into_iter().flatten() {
            let text = value.as_str().map(str::to_owned);
            match name.as_str() {
                "id" => subscribe.id = value.as_i64().unwrap(),
                "keyword" => subscribe.keyword = text,
                "media_id" => subscribe.media_id = text,
                "sites" => subscribe.sites = Some(value.clone()),
                other => panic!("未知字段 {other}"),
            }
        }
        let targets = args["targets"].as_array();
        let targets = targets.map(|targets| {
            let targets = targets.iter();
            targets.map(|t| t.as_str().unwrap().to_owned()).collect()
        });
        let contexts = args["contexts"].as_array().unwrap().iter();
        let outcome = self
            .chain
            .submit_candidates(CandidateRequest {
                subscribe: &subscribe,
                contexts: contexts.map(|spec| self.downloads.context(spec)).collect(),
                no_exists: scope(&args["no_exists"]).unwrap(),
                media_key: &key,
                allow_paused: args["allow_paused"] == true,
                eligible_targets: targets.as_ref(),
                observer: None,
            })
            .await?;
        let titles: Vec<Value> = outcome.downloads.iter().map(title).collect();
        Ok(json!([titles, scope_view(&outcome.no_exists)]))
    }

    async fn execute(&self, step: &Value) -> Result<Value, MissingError> {
        let args = &step["args"];
        let chain = self.chain;
        Ok(match step["op"].as_str().unwrap() {
            "finish" => {
                let (subscribe, meta, media) = self.target(args).await;
                let downloads = args["downloads"].as_array().unwrap().iter();
                let downloads: Vec<_> = downloads.map(|d| self.downloads.context(d)).collect();
                let lefts = scope(&args["lefts"]);
                let check = CompletionCheck {
                    subscribe: &subscribe,
                    meta: &meta,
                    media: &media,
                    downloads: &downloads,
                    lefts: lefts.as_ref(),
                    force: args["force"] == true,
                };
                chain.finish_subscribe_or_not(check).await?;
                Value::Null
            }
            "existing" => {
                let (subscribe, meta, media) = self.target(args).await;
                let key = subscribe_media_key(&subscribe);
                let checked = chain
                    .check_and_handle_existing_media(&subscribe, &meta, &media, key.as_deref())
                    .await?;
                json!([checked.satisfied, scope_view(&checked.no_exists)])
            }
            "reconcile" => {
                let (subscribe, meta, media) = self.target(args).await;
                let done = chain.reconcile_subscription_completion(&subscribe, &meta, &media);
                json!(done.await?)
            }
            "reconcile_pending" => {
                let keys = args["target_keys"].as_array().map(|keys| {
                    let keys = keys.iter().map(|key| key.as_str().unwrap().to_owned());
                    keys.collect::<Vec<_>>()
                });
                let id = args["subscription_id"].as_i64();
                let result = chain
                    .reconcile_pending_downloads(keys.as_deref(), id)
                    .await?;
                json!(result.confirmed.len())
            }
            "settle" => {
                let confirmed = self.downloads.confirmed();
                json!(chain.settle_confirmed_pending_downloads(&confirmed).await?)
            }
            "transfer" => {
                let title = args["title"].as_str().unwrap();
                let meta = parse_metainfo(title, None, None, &ParseOptions::default());
                let media = self.downloads.media(args["media"].as_str().unwrap());
                let data = json!({"mediainfo": media_to_dict(&media), "meta": meta_to_dict(&meta)});
                chain.sync_library_progress(&data).await;
                Value::Null
            }
            "progress" => {
                let subscribe = self.load(&args["id"]).await;
                let scene = args["scene"].as_str().unwrap();
                let refreshed = chain.refresh_subscribe_progress(&subscribe, scene).await?;
                json!([refreshed.fields, refreshed.reason])
            }
            // 空编号与其他配置键由事件监听过滤
            "remove_site" => {
                let site = &args["site_id"];
                if site.is_null() || *site == 0 {
                    return Ok(self.configs().await);
                }
                self.references(chain.service.remove_site_references(site).await)
                    .await
            }
            "rule_groups" => {
                if args.get("key").is_some() {
                    return Ok(self.configs().await);
                }
                self.references(chain.service.reconcile_rule_groups(&args["value"]).await)
                    .await
            }
            "submit" => self.submit(args).await?,
            "keyword" => json!(source_keyword(&self.load(&args["id"]).await)),
            "parse_keyword" => json!(parse_source_keyword(args["text"].as_str().unwrap())),
            "states" => json!(states_for_search(args["state"].as_str().unwrap())),
            other => panic!("未知操作 {other}"),
        })
    }
}

async fn begin(pool: &PgPool, fakes: &Arc<Fakes>, downloads: &Downloads, scenario: &Value) {
    let mut scenario = scenario.clone();
    if scenario["seed"].is_null() {
        scenario["seed"] = json!([]);
    }
    configure(pool, &json!({})).await;
    reset(pool, &scenario).await;
    fakes.begin(&scenario);
    downloads.begin();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_matches_python_contract() {
    let contract = contract();
    let db = TestDb::create("subscribe_completion").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let fakes = Fakes::new(&contract);
    let downloads = Downloads::new(&fakes, &contract);
    let chain = chain(&pool, &fakes, &downloads, &contract);
    let bench = Bench {
        chain: &chain,
        downloads: &downloads,
        pool: &pool,
    };
    let mut failures = Vec::new();
    let scenarios = contract["scenarios"].as_array().unwrap().iter();
    // `words` 是整理侧的识别词反查，由 `mp-transfer-flow` 回放
    let scenarios = scenarios.filter(|s| s["deviation"].is_null() && s["name"] != "words");
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        begin(&pool, &fakes, &downloads, scenario).await;
        let (steps, want_tables) = with_current_rows(scenario);
        let mut actual = Vec::new();
        for step in &steps {
            let result = Box::pin(bench.execute(step)).await;
            let result = result.map_or_else(|error| failure(&error), |v| json!({"result": v}));
            actual.push((result, Value::Array(fakes.take())));
        }
        let batches = scenario["batches"].as_array().map_or(0, Vec::len);
        if downloads.used() != batches {
            failures.push(format!("{name} 用了 {} 次批量下载", downloads.used()));
        }
        let rows = tables(&pool).await;
        let masked = mask(&rows);
        for (index, (step, (got, calls))) in steps.iter().zip(actual).enumerate() {
            let mut want = localize(&step["outcome"]);
            if let Some(error) = want.get("error").cloned() {
                want = json!({"error": error});
            }
            if step["op"] == "parse_keyword" && want["result"].is_array() {
                // 内容不是对象的来源关键字视为无效；Python 原样返回，调用方取字段时出错
                want = json!({"result": null});
            }
            let at = format!("{name}#{index} {} {}", step["op"], step["args"]);
            if want != got {
                failures.push(format!("{at}\n  期望 {want}\n  实际 {got}"));
            }
            let want = ordered(&localize(&step["calls"]));
            let got = ordered(&masked(&calls));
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
        let (want, got) = (localize(&want_tables), masked(&rows));
        compare_tables(name, &want, &got, &mut failures);
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 有意不照搬的场景：结果未知或对不上目标时，订阅保留、缺集不变，也没有完成记录。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deviations_keep_subscriptions() {
    // 场景、记录的集号与缺失集数
    let cases: [(&str, Value, i64); 5] = [
        ("finish_other_media_lefts", json!([1]), 4),
        ("finish_unknown_lefts", json!([1]), 4),
        ("pending_library_failure", json!([1]), 12),
        ("pending_other_season", Value::Null, 8),
        ("transfer_unknown_season", Value::Null, 8),
    ];
    let contract = contract();
    let db = TestDb::create("subscribe_deviation").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let fakes = Fakes::new(&contract);
    let downloads = Downloads::new(&fakes, &contract);
    let chain = chain(&pool, &fakes, &downloads, &contract);
    let bench = Bench {
        chain: &chain,
        downloads: &downloads,
        pool: &pool,
    };
    let scenarios = contract["scenarios"].as_array().unwrap().iter();
    let deviations: Vec<_> = scenarios.filter(|s| !s["deviation"].is_null()).collect();
    assert_eq!(deviations.len(), cases.len() + 1, "有意差异的场景有增减");
    for scenario in deviations {
        let name = scenario["name"].as_str().unwrap();
        begin(&pool, &fakes, &downloads, scenario).await;
        for step in scenario["steps"].as_array().unwrap() {
            Box::pin(bench.execute(step)).await.unwrap();
        }
        let calls = fakes.take();
        if name == "submit_total_changed" {
            let submission = calls.iter().find(|call| call[0] == "submission").unwrap();
            let episodes: Vec<i64> = (1..=12).collect();
            assert_eq!(submission[2]["initial_episodes"], json!(episodes));
            continue;
        }
        let (_, note, lack) = cases.iter().find(|(case, ..)| *case == name).expect(name);
        let row = bench.load(&json!(1)).await;
        assert_eq!(row.note.unwrap_or_default(), *note, "{name}");
        assert_eq!(row.lack_episode, Some(*lack), "{name}");
        let completed: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM subscribehistory) + \
             (SELECT count(*) FROM outboxmessage WHERE topic <> 'subscribe.modified')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(completed, 0, "{name}");
        assert!(calls.iter().all(|call| call[0] != "message"), "{name}");
    }
}
