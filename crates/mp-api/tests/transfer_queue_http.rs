//! 整理队列接口与整理工作流组合（工单 #50）：`GET /transfer/queue/page`、`DELETE /transfer/queue`，以及按
//! 应用状态组合的整理工作流（系统配置读取、识别端口、#48 结算钩子）在临时媒体库上完成后台整理：成功与
//! 失败各一次，检查 `transfer.*` 结果事件、失败自动入 AI 队列与失败通知。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use futures_util::FutureExt;
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_transfer_flow::jobs::JobTaskRef;
use mp_transfer_flow::workflow::TransferRequest;
use mp_transfer_followup::TransferMessenger;
use mp_transfer_followup::followup::SuccessDelivery;
use mp_transfer_followup::notifications::FailureMessage;
use serde_json::{Value, json};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mp-api-queue-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 按元数据名称返回固定电影。
#[derive(Debug)]
struct StubRecognizer {
    options: Arc<ParseOptions>,
}

impl MediaRecognizer for StubRecognizer {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(&self.options)
    }

    fn recognize_by_path<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async { Err("未使用".to_owned()) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = (meta.name() == "Movie").then(|| {
            let mut media = MediaInfo::new();
            media.set_type(Some(MediaType::Movie));
            for (key, value) in [
                ("title", json!("Movie")),
                ("year", json!("2026")),
                ("tmdb_id", json!(550)),
                ("media_source", json!("themoviedb")),
                ("media_id", json!("550")),
            ] {
                media.set(key, value);
            }
            media
        });
        Box::pin(async move { Ok(found) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: Option<i64>,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }
}

/// 记录整理通知（标题）。
#[derive(Debug, Default)]
struct RecordingMessenger {
    titles: Mutex<Vec<String>>,
}

impl TransferMessenger for RecordingMessenger {
    fn post_failure(&self, message: FailureMessage) -> mp_runtime::event::BoxFuture<'_, ()> {
        self.titles.lock().unwrap().push(message.title);
        Box::pin(async {})
    }

    fn post_success(&self, delivery: SuccessDelivery) -> mp_runtime::event::BoxFuture<'_, ()> {
        self.titles
            .lock()
            .unwrap()
            .push(format!("success:{}", delivery.message.file_count));
        Box::pin(async {})
    }
}

async fn scalar(pool: &sqlx::PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// 等待查询结果达到期望值（最多 30 秒）。
async fn wait_for(pool: &sqlx::PgPool, sql: &'static str, expected: i64) {
    for _ in 0..300 {
        if scalar(pool, sql).await == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{sql} 未达到 {expected}：{}", scalar(pool, sql).await);
}

/// `transfer.*` 结果事件（主题、事件键、载荷），按登记顺序。
async fn transfer_events(pool: &sqlx::PgPool) -> Vec<(String, String, Value)> {
    sqlx::query_as::<_, (String, String, sqlx::types::Json<Value>)>(
        "SELECT topic, event_key, payload FROM outboxmessage WHERE topic LIKE 'transfer.%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(topic, key, payload)| (topic, key, payload.0))
    .collect()
}

/// 等待记录的通知达到指定条数（最多 5 秒）。
async fn wait_titles(messenger: &RecordingMessenger, count: usize) {
    for _ in 0..100 {
        if messenger.titles.lock().unwrap().len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed(pool: &sqlx::PgPool, key: &str, value: &Value) {
    sqlx::query("DELETE FROM systemconfig WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
        .bind(key)
        .bind(value.to_string())
        .execute(pool)
        .await
        .unwrap();
}

fn delete_queue(token: &str, body: &Value) -> Request<Body> {
    Request::delete("/api/v1/transfer/queue")
        .header("authorization", token)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn get(token: &str, path: &str) -> Request<Body> {
    Request::get(path)
        .header("authorization", token)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_endpoints_and_composed_flow() {
    let db = TestDb::create("transfer_queue_http").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let sandbox = TempDir::new("sandbox");
    let root = sandbox.0.display().to_string();
    for dir in ["config", "secrets", "public", "downloads", "library"] {
        std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
    }
    let source = sandbox.0.join("downloads/Movie.2026.1080p.mkv");
    std::fs::write(&source, vec![0u8; 2 * 1024 * 1024]).unwrap();
    seed(
        &pool,
        "Directories",
        &json!([{
            "name": "默认", "storage": "local", "download_path": format!("{root}/downloads"),
            "priority": 0, "monitor_type": "downloader", "media_type": "", "media_category": "",
            "transfer_type": "copy", "overwrite_mode": "never",
            "library_path": format!("{root}/library"), "library_storage": "local",
            "renaming": true, "scraping": false, "notify": true,
            "library_type_folder": true, "library_category_folder": false}]),
    )
    .await;
    seed(
        &pool,
        "Storages",
        &json!([{"type": "local", "name": "本地存储"}]),
    )
    .await;
    let settings = Settings::load_with(
        Environment::new([
            ("CONFIG_DIR".to_owned(), format!("{root}/config")),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                format!("{root}/secrets"),
            ),
            ("HOME".to_owned(), root.clone()),
            ("TRANSFER_AI_QUEUE_ENABLE".to_owned(), "true".to_owned()),
        ]),
        vec![(
            "FRONTEND_PATH".to_owned(),
            PyValue::str(format!("{root}/public")),
        )],
    )
    .unwrap();
    let options = ParseConfig::default().parse_options(&settings);
    let service = Arc::new(AuthService::new(
        pool.clone(),
        Arc::new(RwLock::new(settings)),
    ));
    let state = AppState::new(Arc::new(Health::default()), "/api/v1");
    state.set_auth(Arc::clone(&service));
    state.set_recognizer(Arc::new(StubRecognizer { options }));
    let app = mp_api::router(state.clone());
    let (status, _) = send(
        &app,
        Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD,
                       "api_key": "test-api-key-0123456789"})
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = send(
        &app,
        Request::post("/api/v1/login/access-token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("username=admin&password={PASSWORD}")))
            .unwrap(),
    )
    .await;
    let token = format!("Bearer {}", body["access_token"].as_str().unwrap());

    // 尚未注入整理工作流：空窗口，回显分页参数。
    let (status, body) = send(
        &app,
        get(&token, "/api/v1/transfer/queue/page?page=2&count=5"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "message": "", "data": {"items": [], "total": 0, "pending_total": 0, "page": 2, "count": 5}})
    );
    let (status, _) = send(&app, get(&token, "/api/v1/transfer/queue/page?count=201")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 停止整个队列：没有工作流时没有可停的任务；没有令牌时拒绝。
    let clear_all = |token: &str| {
        Request::delete("/api/v1/transfer/queue/all")
            .header("authorization", token)
            .body(Body::empty())
            .unwrap()
    };
    let (status, body) = send(&app, clear_all(&token)).await;
    assert_eq!(status, StatusCode::OK);
    let nothing = json!({"success": true, "message": "当前没有可停止的整理任务",
                         "data": {"cancelled": 0, "stopping": 0}});
    assert_eq!(body, nothing);
    let (status, _) = send(&app, clear_all("Bearer invalid")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // 权限要求与删除单个任务相同。
    let guard = |path: &str| {
        let mut specs = mp_api::routes::specs().iter();
        let found = specs.find(|s| s.path == path && s.method == axum::http::Method::DELETE);
        found.unwrap().guard
    };
    assert_eq!(guard("/transfer/queue/all"), guard("/transfer/queue"));

    let messenger = Arc::new(RecordingMessenger::default());
    let hooks =
        mp_api::transfer_flow::result_hooks(&state, &service, messenger.clone(), None).unwrap();
    let flow = mp_api::transfer_flow::compose(&state, &service, hooks.settlement())
        .await
        .unwrap();
    state.set_transfer_flow(flow.clone());

    // 作业视图中的等待任务出现在队列窗口里；删除后移出并登记一次性停止请求。
    let item = state
        .storage(&service)
        .get_item(&source)
        .await
        .unwrap()
        .unwrap();
    let waiting = JobTaskRef {
        fileitem: &item,
        meta: None,
        media: None,
        downloader: None,
        download_hash: None,
        username: None,
        download_path: None,
    };
    assert!(flow.jobs().add_task(&waiting, "waiting"));
    let (status, body) = send(&app, get(&token, "/api/v1/transfer/queue/page")).await;
    assert_eq!(status, StatusCode::OK);
    let path = source.display().to_string();
    assert_eq!(
        body["data"],
        json!({
            "items": [{
                "media": {"media_source": null, "media_id": null, "title": "Movie.2026.1080p.mkv",
                          "title_year": "Movie.2026.1080p.mkv", "year": null, "poster_path": null,
                          "episode_run_time": [], "origin_country": []},
                "season": null,
                "tasks": [{"fileitem": {"path": path, "storage": "local", "type": "file",
                                        "name": "Movie.2026.1080p.mkv", "size": 2 * 1024 * 1024},
                           "state": "waiting"}],
            }],
            "total": 1, "pending_total": 0, "page": 1, "count": 100,
        })
    );
    let (status, body) = send(&app, delete_queue(&token, &json!({"path": ""}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": false, "message": "文件路径为空", "data": null})
    );
    let (status, body) = send(
        &app,
        delete_queue(&token, &json!({"storage": "local", "path": path})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"success": true, "message": "", "data": null}));
    assert_eq!(flow.jobs().total(), 0);
    assert!(
        state
            .storage(&service)
            .stops()
            .consume(std::ffi::OsStr::new(&path))
    );
    // 列表里还有等待的任务时，全部停止会清空列表并报出数量。
    assert!(flow.jobs().add_task(&waiting, "waiting"));
    let (status, body) = send(&app, clear_all(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "message": "已停止并清空 1 个待整理任务",
               "data": {"cancelled": 1, "stopping": 0}})
    );
    assert_eq!(flow.jobs().total(), 0);
    let (_, body) = send(&app, clear_all(&token)).await;
    assert_eq!(body, nothing);
    let (status, _) = send(&app, delete_queue(&token, &json!({"path": 1}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 组合的工作流：系统配置读取目录规则，识别经识别服务，后台入队后由 worker 执行与结算；结算事务内
    // 暂存 `transfer.*` 结果事件。
    // 断言失败时也先关闭队列 worker（阻塞线程不退出时运行时无法结束），再抛出。
    flow.start(1);
    let scenario = std::panic::AssertUnwindSafe(async {
        let mut request = TransferRequest::new(item);
        request.report_results = true;
        let result = flow.do_transfer(request, None).await.unwrap();
        assert!(result.success, "{}", result.payload);
        assert_eq!(result.payload["items"][0]["state"], "accepted");
        let target = sandbox
            .0
            .join("library/电影/Movie (2026)/Movie (2026) - 1080p.mkv");
        wait_for(
            &pool,
            "SELECT count(*) FROM transferhistory WHERE status",
            1,
        )
        .await;
        assert!(target.exists(), "{}", target.display());
        let succeeded = transfer_events(&pool).await;
        assert_eq!(succeeded.len(), 1, "{succeeded:?}");
        let (topic, key, payload) = &succeeded[0];
        assert_eq!(topic, "transfer.completed");
        assert!(
            key.starts_with("transfer.result:") && key.ends_with(":succeeded:v1"),
            "{key}"
        );
        assert_eq!(
            payload["transferinfo"]["target_item"]["path"],
            json!(target.display().to_string())
        );
        // 后台整理成功：成功通知经聚合器（未给定定时循环时立即）发送。
        wait_titles(&messenger, 1).await;
        assert_eq!(*messenger.titles.lock().unwrap(), ["success:1"]);

        // 识别不到媒体：规划拒绝后结算为识别阶段失败，暂存失败事件，自动加入 AI 队列并发送失败通知。
        let unknown = sandbox.0.join("downloads/Unknown.2026.1080p.mkv");
        std::fs::write(&unknown, vec![0u8; 2 * 1024 * 1024]).unwrap();
        let item = state
            .storage(&service)
            .get_item(&unknown)
            .await
            .unwrap()
            .unwrap();
        let mut request = TransferRequest::new(item);
        request.report_results = true;
        let result = flow.do_transfer(request, None).await.unwrap();
        assert_eq!(
            result.payload["items"][0]["state"], "accepted",
            "{}",
            result.payload
        );
        wait_for(
            &pool,
            "SELECT count(*) FROM transferhistory WHERE NOT status",
            1,
        )
        .await;
        wait_for(
            &pool,
            "SELECT count(*) FROM transferaiqueue q JOIN transferhistory h ON h.id = q.history_id \
             WHERE NOT h.status AND q.status = 'pending' AND q.origin = 'auto'",
            1,
        )
        .await;
        let events = transfer_events(&pool).await;
        assert_eq!(events.len(), 2, "{events:?}");
        let (topic, key, payload) = &events[1];
        assert_eq!(topic, "transfer.failed");
        assert!(key.ends_with(":failed:v1"), "{key}");
        assert_eq!(payload["transferinfo"]["message"], "未识别到媒体信息");
        wait_titles(&messenger, 2).await;
        let titles = messenger.titles.lock().unwrap().clone();
        assert_eq!(titles.len(), 2, "{titles:?}");
        assert!(titles[1].contains("Unknown.2026.1080p.mkv"), "{titles:?}");

        // 前台手动整理成功：登记结果事件，但不发送成功通知。
        let manual = sandbox.0.join("downloads/Movie.2026.2160p.mkv");
        std::fs::write(&manual, vec![0u8; 2 * 1024 * 1024]).unwrap();
        let item = state
            .storage(&service)
            .get_item(&manual)
            .await
            .unwrap()
            .unwrap();
        let mut request = TransferRequest::new(item);
        request.manual = true;
        request.background = false;
        let result = flow.do_transfer(request, None).await.unwrap();
        assert!(result.success, "{}", result.payload);
        assert_eq!(
            scalar(&pool, "SELECT count(*) FROM transferhistory WHERE status").await,
            2
        );
        let events = transfer_events(&pool).await;
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[2].0, "transfer.completed");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(messenger.titles.lock().unwrap().len(), 2);
    })
    .catch_unwind()
    .await;
    flow.close().await;
    hooks.followup.close();
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
    pool.close().await;
}
