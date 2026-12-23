//! 判定完成期间订阅被修改、删除或由其他流程完成：不用旧快照覆盖，也不丢订阅与历史。

use std::sync::{Arc, Mutex};

use mp_db::prepare_database;
use mp_download::existence::{ExistenceSource, ExistingMedia, ItemQuery, MediaServerQueryError};
use mp_download::submission::{DownloadMessenger, NotificationContext, NotificationMessage};
use mp_meta::{MediaType, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_runtime::event::{ChainEventType, EventHandler};
use mp_subscribe::SubscribeError;
use mp_subscribe::chain::SubscribeChain;
use mp_subscribe::completion::CompletionCheck;
use mp_subscribe::lookup::BoxFuture;
use mp_transfer::snapshot::{media_to_dict, meta_to_dict};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tracing_subscriber::layer::SubscriberExt as _;

use crate::chain_support::{Fakes, Port};
use crate::support::{Downloads, SHOW, chain, contract};
use crate::test_db::TestDb;
use crate::{Bench, begin};

const SEED: &str = "INSERT INTO subscribe (id, name, year, type, media_source, media_id, season, state, \
    username, total_episode, start_episode, lack_episode, note) OVERRIDING SYSTEM VALUE VALUES \
    (1, '剧甲', '2023', '电视剧', 'themoviedb', '100', 1, 'R', 'admin', 4, 0, 1, '[1, 2, 3]')";

/// 订阅的集数、缺失数、状态与记录，历史条数，以及各主题的 Outbox 条数。
async fn state(pool: &PgPool) -> Value {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT json_build_array(total_episode, lack_episode, state, note)::text FROM subscribe",
    )
    .fetch_optional(pool)
    .await
    .unwrap();
    let count: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM subscribehistory), \
         (SELECT count(*) FROM outboxmessage WHERE topic LIKE 'subscribe.complete%')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let row = row.map(|(text,)| serde_json::from_str::<Value>(&text).unwrap());
    json!([row, count.0, count.1])
}

/// 查询媒体库的同时执行一条语句。
struct Interfering {
    port: Port,
    pool: PgPool,
    statement: &'static str,
}

impl ExistenceSource for Interfering {
    fn server_names(&self) -> Vec<String> {
        self.port.server_names()
    }

    fn get_item_id<'a>(
        &'a self,
        query: &'a ItemQuery,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        self.port.get_item_id(query)
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        itemid: Option<&'a str>,
        server: Option<&'a str>,
        raise_on_query_failure: bool,
    ) -> BoxFuture<'a, Result<Option<ExistingMedia>, MediaServerQueryError>> {
        Box::pin(async move {
            sqlx::query(self.statement)
                .execute(&self.pool)
                .await
                .unwrap();
            self.port
                .media_exists(media, itemid, server, raise_on_query_failure)
                .await
        })
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        self.port
            .recognize_media(mtype, media_source, media_id, episode_group)
    }
}

struct Stage {
    _db: TestDb,
    pool: PgPool,
    fakes: Arc<Fakes>,
    downloads: Arc<Downloads>,
    chain: SubscribeChain,
}

impl Stage {
    async fn new(name: &str) -> Self {
        let contract = contract();
        let db = TestDb::create(name).await;
        let pool = db.pool().await;
        prepare_database(&pool).await.unwrap();
        let fakes = Fakes::new(&contract);
        let downloads = Downloads::new(&fakes, &contract);
        let chain = chain(&pool, &fakes, &downloads, &contract);
        Self {
            _db: db,
            pool,
            fakes,
            downloads,
            chain,
        }
    }

    /// 重置为一条订阅；`library` 为媒体库里第 1 季的集号，`"fail"` 为查询失败。
    async fn begin(&self, library: Value) {
        let library = if library.is_array() {
            json!({"1": library})
        } else {
            library
        };
        let scenario = json!({"seed": [SEED], "library": {SHOW: library}});
        begin(&self.pool, &self.fakes, &self.downloads, &scenario).await;
    }

    fn bench(&self) -> Bench<'_> {
        Bench {
            chain: &self.chain,
            downloads: &self.downloads,
            pool: &self.pool,
        }
    }

    /// 下载第 4 集后没有剩余缺集。
    async fn finish(&self) -> Result<bool, SubscribeError> {
        let (subscribe, meta, media) = self.bench().target(&json!({"id": 1})).await;
        let download = json!({"title": "剧甲 S01E04", "media": SHOW, "pri": 80});
        let download = self.downloads.context(&download);
        self.chain
            .finish_subscribe_or_not(CompletionCheck {
                subscribe: &subscribe,
                meta: &meta,
                media: &media,
                downloads: std::slice::from_ref(&download),
                lefts: Some(&mp_download::batch::NoExists::new()),
                force: false,
            })
            .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_after_the_decision_keep_the_subscription() {
    // 否决事件在写入下载记录之后、删除之前执行；此时修改订阅。末项为订阅、历史数与完成意图数
    let cases: [(&str, Value); 8] = [
        ("SELECT 1", json!([null, 1, 2])),
        (
            "UPDATE subscribe SET total_episode = 40, lack_episode = 36",
            json!([[40, 36, "R", [1, 2, 3, 4]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET state = 'S'",
            json!([[4, 0, "S", [1, 2, 3, 4]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET note = '[]', lack_episode = 4",
            json!([[4, 4, "R", []], 0, 0]),
        ),
        (
            "UPDATE subscribe SET activity_key = 'reset'",
            json!([[4, 0, "R", [1, 2, 3, 4]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET best_version = 1",
            json!([[4, 0, "R", [1, 2, 3, 4]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET media_id = '201'",
            json!([[4, 0, "R", [1, 2, 3, 4]], 0, 0]),
        ),
        ("DELETE FROM subscribe", json!([null, 0, 0])),
    ];
    let mut stage = Stage::new("completion_race").await;
    for (statement, want) in cases {
        let bus = stage.fakes.bus();
        let pool = stage.pool.clone();
        let handler = EventHandler::asynchronous("test.interfere", move |_| {
            let pool = pool.clone();
            Box::pin(async move {
                sqlx::query(statement).execute(&pool).await.unwrap();
                Ok(())
            })
        });
        bus.add_listener(ChainEventType::SubscribeCompletionCheck, handler, None);
        stage.chain.bus = Some(bus);
        stage.begin(json!([1, 2, 3, 4])).await;
        let done = Box::pin(stage.finish()).await;
        assert_eq!(state(&stage.pool).await, want, "{statement}");
        match done {
            Ok(done) => assert_eq!(done, want[1] == 1, "{statement}"),
            Err(SubscribeError::CompletionConflict(1)) => assert!(statement.starts_with("DELETE")),
            Err(error) => panic!("{statement}：{error}"),
        }
        let notified = stage.fakes.take();
        let notified = notified.iter().any(|call| call[0] == "message");
        assert_eq!(notified, want[1] == 1, "{statement}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_records_the_latest_row() {
    let mut stage = Stage::new("completion_latest").await;
    let bus = stage.fakes.bus();
    let pool = stage.pool.clone();
    let handler = EventHandler::asynchronous("test.rename", move |_| {
        let pool = pool.clone();
        Box::pin(async move {
            let statement = "UPDATE subscribe SET username = '新用户', save_path = '/新目录'";
            sqlx::query(statement).execute(&pool).await.unwrap();
            Ok(())
        })
    });
    bus.add_listener(ChainEventType::SubscribeCompletionCheck, handler, None);
    stage.chain.bus = Some(bus);
    stage.begin(json!([1, 2, 3, 4])).await;
    assert!(Box::pin(stage.finish()).await.unwrap());
    let kept: (String, String) = sqlx::query_as("SELECT username, save_path FROM subscribehistory")
        .fetch_one(&stage.pool)
        .await
        .unwrap();
    assert_eq!(kept, ("新用户".into(), "/新目录".into()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_completions_take_effect_once() {
    let stage = Arc::new(Stage::new("completion_concurrent").await);
    for _ in 0..5 {
        stage.begin(json!([1, 2, 3, 4])).await;
        let (subscribe, meta, media) = stage.bench().target(&json!({"id": 1})).await;
        let runs = (0..6).map(|_| {
            let stage = Arc::clone(&stage);
            let (subscribe, meta, media) = (subscribe.clone(), meta.clone(), media.clone());
            tokio::spawn(async move {
                stage
                    .chain
                    .finish_subscribe_or_not(CompletionCheck {
                        subscribe: &subscribe,
                        meta: &meta,
                        media: &media,
                        downloads: &[],
                        lefts: None,
                        force: true,
                    })
                    .await
            })
        });
        let mut completed = 0;
        for run in runs.collect::<Vec<_>>() {
            match run.await.unwrap() {
                Ok(done) => completed += usize::from(done),
                Err(SubscribeError::CompletionConflict(1)) => {}
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(completed, 1);
        assert_eq!(state(&stage.pool).await, json!([null, 1, 2]));
        let calls = stage.fakes.take();
        let count = |name| calls.iter().filter(|call| call[0] == name).count();
        assert_eq!(count("message"), 1);
        let events = calls.iter().filter(|call| call[1] == "subscribe.complete");
        assert_eq!(events.count(), 1);
    }
}

/// 冻结通知时把渲染用的变量写进标题，并记录发出的内容。
#[derive(Default)]
struct Rendering(Mutex<Vec<Map<String, Value>>>);

impl DownloadMessenger for Rendering {
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(message.model_dump());
        Box::pin(async {})
    }

    fn snapshot(
        &self,
        mut message: NotificationMessage,
        context: NotificationContext,
    ) -> BoxFuture<'_, Map<String, Value>> {
        let title = context.media.and_then(|media| media.title().cloned());
        assert!(context.meta.is_some());
        message.title = Some(json!([title, context.extra]).to_string());
        Box::pin(async move { message.model_dump() })
    }

    fn system_message<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// 完成通知在提交前渲染：即时发送的与 Outbox 里保存的是同一份。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_notice_is_rendered_before_commit() {
    let mut stage = Stage::new("completion_notice").await;
    let messenger = Arc::new(Rendering::default());
    stage.chain.messenger = Arc::clone(&messenger) as _;
    stage.begin(json!([1, 2, 3, 4])).await;
    sqlx::query("UPDATE subscribe SET username = '用户甲'")
        .execute(&stage.pool)
        .await
        .unwrap();
    assert!(Box::pin(stage.finish()).await.unwrap());
    let sent = messenger.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let want = json!(["剧甲", {"msgstr": "订阅", "username": "用户甲"}]).to_string();
    assert_eq!(sent[0]["title"], json!(want));
    assert_eq!(sent[0]["ctype"], "subscribeComplete");
    let payload: Value = sqlx::query_scalar(
        "SELECT payload::jsonb FROM outboxmessage WHERE topic = 'subscribe.complete.notification'",
    )
    .fetch_one(&stage.pool)
    .await
    .unwrap();
    assert!(
        payload.to_string().contains(&json!(want).to_string()),
        "{payload}"
    );
}

/// 历史、删除与 Outbox 意图在同一事务：任一写入失败时订阅原样保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_writes_roll_back_together() {
    let stage = Stage::new("completion_rollback").await;
    for table in ["subscribehistory", "outboxmessage"] {
        stage.begin(json!([1, 2, 3, 4])).await;
        // 只拦下完成阶段的写入，进度写入同样使用 outboxmessage
        let guard = if table == "outboxmessage" {
            "ALTER TABLE outboxmessage ADD CONSTRAINT refuse CHECK (topic NOT LIKE 'subscribe.complete%')"
        } else {
            "ALTER TABLE subscribehistory ADD CONSTRAINT refuse CHECK (name IS NULL)"
        };
        sqlx::query(guard).execute(&stage.pool).await.unwrap();
        let failed = Box::pin(stage.finish()).await;
        assert!(failed.is_err(), "{table}");
        let want = json!([[4, 0, "R", [1, 2, 3, 4]], 0, 0]);
        assert_eq!(state(&stage.pool).await, want, "{table}");
        let calls = stage.fakes.take();
        assert!(calls.iter().all(|call| call[0] != "message"), "{table}");
        let restore = AssertSqlSafe(format!("ALTER TABLE {table} DROP CONSTRAINT refuse"));
        sqlx::query(restore).execute(&stage.pool).await.unwrap();
    }
}

/// 查询媒体库期间的修改：结果按旧范围算出，不写进新的行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_during_the_library_query_are_kept() {
    let all = json!([1, 2, 3, 4]);
    let cases: [(&'static str, Value, Value); 7] = [
        ("SELECT 1", all.clone(), json!([null, 1, 2])),
        // 媒体库缺第 4 集：同步缺集
        (
            "SELECT 1",
            json!([1, 2, 3]),
            json!([[4, 1, "R", [1, 2, 3]], 0, 0]),
        ),
        // 查询失败：不完成，也不改缺集
        (
            "SELECT 1",
            json!("fail"),
            json!([[4, 1, "R", [1, 2, 3]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET total_episode = 12, lack_episode = 9, manual_total_episode = 1",
            all.clone(),
            json!([[12, 9, "R", [1, 2, 3]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET total_episode = 12, lack_episode = 9, manual_total_episode = 1",
            json!([1, 2]),
            json!([[12, 9, "R", [1, 2, 3]], 0, 0]),
        ),
        (
            "UPDATE subscribe SET season = 2, note = '[]', lack_episode = 4",
            all.clone(),
            json!([[4, 4, "R", []], 0, 0]),
        ),
        ("DELETE FROM subscribe", all, json!([null, 0, 0])),
    ];
    let mut stage = Stage::new("completion_library_race").await;
    for (statement, library, want) in cases {
        stage.chain.existence = Some(Arc::new(Interfering {
            port: Port(Arc::clone(&stage.fakes)),
            pool: stage.pool.clone(),
            statement,
        }));
        stage.begin(library.clone()).await;
        let bench = stage.bench();
        let (subscribe, meta, mut media) = bench.target(&json!({"id": 1})).await;
        media.set("seasons", json!({"1": [1, 2, 3, 4]}));
        let key = mp_subscribe::priority::subscribe_media_key(&subscribe);
        let checked = Box::pin(stage.chain.check_and_handle_existing_media(
            &subscribe,
            &meta,
            &media,
            key.as_deref(),
        ))
        .await;
        assert_eq!(state(&stage.pool).await, want, "{statement} {library}");
        match checked {
            Ok(checked) => assert_eq!(checked.satisfied, library == json!([1, 2, 3, 4])),
            Err(error) if library == "fail" => assert!(error.is_unknown(), "{error}"),
            Err(mp_subscribe::missing::MissingError::Subscribe(
                SubscribeError::CompletionConflict(1),
            )) => assert!(statement.starts_with("DELETE")),
            Err(error) => panic!("{statement}：{error}"),
        }
    }
}

/// 同一入库事件重复送达、同一待确认任务重复结算都只生效一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_deliveries_are_idempotent() {
    let stage = Stage::new("completion_repeat").await;
    stage.begin(json!([1, 2, 3])).await;
    let meta = parse_metainfo("剧甲 S01E04", None, None, &ParseOptions::default());
    let media = stage.downloads.media(SHOW);
    let data = json!({"mediainfo": media_to_dict(&media), "meta": meta_to_dict(&meta)});
    stage.chain.sync_library_progress(&data).await;
    let first = state(&stage.pool).await;
    assert_eq!(first[0][3], json!([1, 2, 3, 4]));
    let events = stage.fakes.take();
    assert!(!events.is_empty());
    stage.chain.sync_library_progress(&data).await;
    assert_eq!(state(&stage.pool).await, first);
    assert_eq!(stage.fakes.take(), Vec::<Value>::new());

    // 媒体也只有 4 集，与订阅的总集数一致
    let mut four = contract()["media"][SHOW].clone();
    four["seasons"] = json!({"1": [1, 2, 3, 4]});
    let scenario = json!({
        "seed": [SEED],
        "media": {SHOW: four},
        "library": {SHOW: {"1": [1, 2, 3]}},
        "confirmed": [{
            "record": {"subscription_id": 1, "media_type": "电视剧", "season": 1, "episodes": [4]},
            "context": {"title": "剧甲 S01E04", "media": SHOW, "pri": 80},
            "downloader": "qb",
            "download_hash": "h1",
        }],
    });
    begin(&stage.pool, &stage.fakes, &stage.downloads, &scenario).await;
    let confirmed = stage.downloads.confirmed();
    for settled in [1, 0] {
        let done = Box::pin(stage.chain.settle_confirmed_pending_downloads(&confirmed)).await;
        assert_eq!(done.unwrap(), settled);
        assert_eq!(state(&stage.pool).await, json!([null, 1, 2]));
    }
}

/// 媒体信息没有目标季、没有分集、类型或标识不符：缺集未知，不完成也不改缺集。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_missing_episodes_never_complete() {
    let stage = Stage::new("completion_unknown").await;
    let mut other_season = stage.downloads.media(SHOW);
    other_season.set("seasons", json!({"2": [1, 2]}));
    let mut without_seasons = stage.downloads.media(SHOW);
    without_seasons.set("seasons", json!({}));
    let cases = [
        ("其他季", other_season),
        ("没有分集", without_seasons),
        ("电影", stage.downloads.media("themoviedb:200")),
        ("其他作品", stage.downloads.media("themoviedb:110")),
    ];
    for (name, media) in cases {
        // 分集缺失时会重新识别，这里同样识别不到
        let scenario = json!({
            "seed": [SEED],
            "media": {SHOW: null},
            "library": {SHOW: {"1": [1, 2, 3, 4]}, "themoviedb:110": {"1": [1, 2, 3, 4]}},
        });
        begin(&stage.pool, &stage.fakes, &stage.downloads, &scenario).await;
        let mut conn = stage.pool.acquire().await.unwrap();
        let subscribe = mp_subscribe::repository::get(&mut conn, 1).await;
        let subscribe = subscribe.unwrap().unwrap();
        drop(conn);
        let meta =
            mp_subscribe::meta::build_subscribe_meta(&subscribe, &ParseOptions::default()).unwrap();
        let chain = &stage.chain;
        let checked =
            Box::pin(chain.check_and_handle_existing_media(&subscribe, &meta, &media, None)).await;
        assert!(checked.unwrap_err().is_unknown(), "{name}");
        let reconciled =
            Box::pin(chain.reconcile_subscription_completion(&subscribe, &meta, &media)).await;
        assert!(!reconciled.unwrap(), "{name}");
        let progress = Box::pin(chain.refresh_subscribe_progress(&subscribe, "test")).await;
        assert!(progress.unwrap().fields.is_empty(), "{name}");
        let want = json!([[4, 1, "R", [1, 2, 3]], 0, 0]);
        assert_eq!(state(&stage.pool).await, want, "{name}");
    }
}

/// 定时检查按生产的装配以订阅链自身对账：已齐的完成，媒体库查询失败的保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_check_completes_satisfied_subscriptions() {
    let mut stage = Stage::new("completion_check").await;
    stage.chain.completion = Arc::new(stage.chain.clone());
    let host = Port(Arc::clone(&stage.fakes));
    let twelve: Vec<i64> = (1..=12).collect();
    for (library, done) in [
        (json!({"1": twelve}), true),
        (json!({"1": [1, 2, 3, 4]}), false),
        (json!("fail"), false),
    ] {
        stage.begin(library.clone()).await;
        let checked = Box::pin(stage.chain.check(&host, true, None)).await;
        checked.unwrap();
        // 媒体有 12 集：总集数先更新为 12，再以它判断是否已齐
        let want = match library.as_object() {
            _ if done => json!([null, 1, 2]),
            Some(_) => json!([[12, 8, "R", [1, 2, 3]], 0, 0]),
            None => json!([[12, 9, "R", [1, 2, 3]], 0, 0]),
        };
        assert_eq!(state(&stage.pool).await, want, "{library}");
    }
}

/// 完成判定的日志归集到该订阅的日志文件。
#[tokio::test]
async fn completion_is_logged_for_the_subscription() {
    let dir = std::env::temp_dir().join(format!("mp-completion-log-{}", std::process::id()));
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
    let stage = Stage::new("completion_log").await;
    stage.begin(json!([1, 2, 3, 4])).await;
    {
        // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        assert!(Box::pin(stage.finish()).await.unwrap());
    }
    assert!(handle.flush(std::time::Duration::from_secs(5)));
    let text = std::fs::read_to_string(dir.join("subscriptions/1.log")).unwrap_or_default();
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(text.contains("记录下载事实"), "{text}");
    assert!(text.contains("完成订阅"), "{text}");
}
