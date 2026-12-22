//! 订阅写命令在真实 `PostgreSQL` 上的并发、冲突与失败分支（工单 #72）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。需要「对方尚未提交」的用例
//! 由测试自己持有事务，再确认被测命令确实在等锁（`pg_stat_activity`），不靠计时猜测先后。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use mp_download::submission::message::NotificationMessage;
use mp_download::submission::{BoxFuture, DownloadMessenger};
use mp_outbox::{HandlerRegistry, OutboxDispatcher, OutboxStore};
use mp_runtime::clock::Clock;
use mp_subscribe::outbox::SubscribeOutboxHandlers;
use mp_subscribe::service::{CreateRequest, DeletionStatus, SubscriptionMutation, UpdateOutcome};
use mp_subscribe::{
    SubscribeError, SubscribeResult, SubscriptionActor, SubscriptionHistoryPatch,
    SubscriptionIdentity, SubscriptionPatch, SubscriptionService, SubscriptionSnapshot, history,
    repository,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use support::TestDb;
use tokio::task::{JoinHandle, JoinSet};

/// 可向前拨动的时钟（秒）。
struct StepClock(Mutex<Timestamp>);

impl StepClock {
    fn advance(&self, seconds: i64) {
        let mut now = self.0.lock().unwrap();
        *now += jiff::SignedDuration::from_secs(seconds);
    }
}

impl Clock for StepClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().unwrap()
    }
}

struct World {
    _db: TestDb,
    pool: PgPool,
    service: SubscriptionService,
    clock: Arc<StepClock>,
    events: Arc<Mutex<Vec<String>>>,
    failing: Arc<AtomicBool>,
}

async fn world(label: &str) -> World {
    let db = TestDb::create(label).await;
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect_with(db.options())
        .await
        .unwrap();
    mp_db::prepare_database(&pool).await.unwrap();
    let clock = Arc::new(StepClock(Mutex::new(
        "2026-12-10T08:00:00Z".parse().unwrap(),
    )));
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let failing = Arc::new(AtomicBool::new(false));
    let (sink, fail) = (events.clone(), failing.clone());
    let service = SubscriptionService::new(
        pool.clone(),
        clock.clone(),
        Arc::new(move |kind, _| {
            if fail.load(Ordering::SeqCst) {
                return Err("事件总线故障".into());
            }
            sink.lock().unwrap().push(kind.value().to_owned());
            Ok(())
        }),
        Arc::new(|| None),
    );
    World {
        _db: db,
        pool,
        service,
        clock,
        events,
        failing,
    }
}

fn admin() -> SubscriptionActor {
    SubscriptionActor {
        name: "admin".into(),
        is_superuser: true,
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("不是对象：{other}"),
    }
}

fn identity(media_id: &str, season: i64) -> SubscriptionIdentity {
    SubscriptionIdentity {
        media_source: "themoviedb".into(),
        media_id: media_id.into(),
        media_type: Some("电视剧".into()),
        season: Some(season),
        episode_group: None,
    }
}

fn request(media_id: &str, season: i64, extra: &Value) -> CreateRequest<'static> {
    let mut values = object(json!({
        "name": "剧", "year": "2026", "type": "电视剧", "media_source": "themoviedb",
        "media_id": media_id, "season": season, "username": "admin", "state": "N",
        "total_episode": 0, "lack_episode": 0,
    }));
    values.extend(extra.as_object().cloned().unwrap_or_default());
    CreateRequest {
        identity: identity(media_id, season),
        patch: SubscriptionPatch::new(values).unwrap(),
        username: Some("admin".into()),
        notification: None,
        occurrence_id: None,
        after_commit: None,
    }
}

impl World {
    async fn add(&self, media_id: &str, season: i64) -> i64 {
        let request = request(media_id, season, &Value::Null);
        self.service.create(request).await.unwrap().0
    }

    async fn get(&self, id: i64) -> Option<SubscriptionSnapshot> {
        let mut conn = self.pool.acquire().await.unwrap();
        repository::get(&mut conn, id).await.unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }

    async fn rows(&self) -> [i64; 4] {
        [
            self.count("SELECT count(*) FROM subscribe").await,
            self.count("SELECT count(*) FROM subscribehistory").await,
            self.count("SELECT count(*) FROM subscribeactivity").await,
            self.count("SELECT count(*) FROM outboxmessage").await,
        ]
    }

    async fn topic(&self, topic: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM outboxmessage WHERE topic = $1")
            .bind(topic)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn published(&self) -> Vec<String> {
        std::mem::take(&mut self.events.lock().unwrap())
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::raw_sql(statement).execute(&self.pool).await.unwrap();
    }

    /// 等到本库恰有 `n` 条连接在等锁。
    async fn waiting(&self, n: i64) {
        for _ in 0..500 {
            let blocked = self
                .count(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                )
                .await;
            if blocked == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("没有等到 {n} 条连接等锁");
    }

    fn update(
        &self,
        id: i64,
        payload: Value,
    ) -> JoinHandle<SubscribeResult<UpdateOutcome<Infallible>>> {
        let service = self.service.clone();
        tokio::spawn(async move {
            service
                .update(id, &admin(), "update", |_| Ok(object(payload)))
                .await
        })
    }

    fn delete(&self, id: i64) -> JoinHandle<SubscribeResult<DeletionStatus>> {
        let service = self.service.clone();
        tokio::spawn(async move { service.delete(id, &admin()).await })
    }

    async fn complete(&self, info: &Map<String, Value>) -> SubscribeResult<()> {
        let id = info["id"].as_i64().unwrap();
        self.service
            .complete(id, info, &Map::new(), None, None, || async { Ok(()) })
            .await
    }
}

fn updated(outcome: UpdateOutcome<Infallible>) -> SubscriptionMutation {
    match outcome {
        UpdateOutcome::Updated(mutation) => *mutation,
        other => panic!("没有写入：{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 新增
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_creates_keep_one_row() {
    let w = world("sub_create").await;
    let mut tasks = JoinSet::new();
    for _ in 0..8 {
        let service = w.service.clone();
        tasks.spawn(async move { service.create(request("1", 1, &Value::Null)).await.unwrap() });
    }
    let results = tasks.join_all().await;
    assert!(results.iter().all(|r| r.0 == results[0].0), "{results:?}");
    let created = results.iter().filter(|r| r.1 == "新增订阅成功").count();
    assert_eq!(created, 1, "{results:?}");
    // 输掉仲裁的请求不留活动与意图
    assert_eq!(w.rows().await, [1, 0, 1, 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_after_rival_rolls_back() {
    let w = world("sub_rival").await;
    let mut tx = w.pool.begin().await.unwrap();
    let rival = request("1", 1, &Value::Null);
    repository::stage_add(
        &mut tx,
        &rival.identity,
        &rival.patch,
        Some("admin"),
        w.clock.now(),
    )
    .await
    .unwrap();
    let service = w.service.clone();
    let task =
        tokio::spawn(async move { service.create(request("1", 1, &Value::Null)).await.unwrap() });
    w.waiting(1).await;
    tx.rollback().await.unwrap();
    assert_eq!(task.await.unwrap().1, "新增订阅成功");
    assert_eq!(w.rows().await, [1, 0, 1, 1]);
}

// ---------------------------------------------------------------------------
// 修改
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_updates_lose_nothing() {
    let w = world("sub_update").await;
    let id = w.add("1", 1).await;
    let mut tasks = JoinSet::new();
    for _ in 0..10 {
        let service = w.service.clone();
        tasks.spawn(async move {
            // 由锁内读到的当前值推导：读写之间没有空隙，累加不会互相覆盖
            let outcome = service
                .update(id, &admin(), "update", |row| {
                    let total = row.total_episode.unwrap_or(0) + 1;
                    Ok::<_, Infallible>(object(json!({"total_episode": total})))
                })
                .await
                .unwrap();
            updated(outcome)
        });
    }
    let mut seen: Vec<(i64, i64)> = tasks
        .join_all()
        .await
        .iter()
        .map(|m| {
            (
                m.old["total_episode"].as_i64().unwrap(),
                m.new["total_episode"].as_i64().unwrap(),
            )
        })
        .collect();
    seen.sort_unstable();
    let chain: Vec<(i64, i64)> = (0..10).map(|i| (i, i + 1)).collect();
    assert_eq!(seen, chain, "事件里的新旧快照首尾相接");
    assert_eq!(w.get(id).await.unwrap().total_episode, Some(10));
    assert_eq!(w.topic("subscribe.modified").await, 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_waits_for_delete_and_reports_missing() {
    let w = world("sub_upd_del").await;
    let id = w.add("1", 1).await;
    let mut tx = w.pool.begin().await.unwrap();
    repository::lock(&mut tx, id).await.unwrap().unwrap();
    let update = w.update(id, json!({"keyword": "迟到"}));
    w.waiting(1).await;
    repository::stage_delete(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(update.await.unwrap().unwrap(), UpdateOutcome::Missing);
    assert_eq!(w.topic("subscribe.modified").await, 0);
    assert!(w.published().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_waits_for_update_and_sees_new_fields() {
    let w = world("sub_del_upd").await;
    let id = w.add("1", 1).await;
    let mut tx = w.pool.begin().await.unwrap();
    let current = repository::lock(&mut tx, id).await.unwrap().unwrap();
    let delete = w.delete(id);
    w.waiting(1).await;
    let patch = SubscriptionPatch::new(object(json!({"keyword": "先到"}))).unwrap();
    repository::stage_update(&mut tx, &current, &patch, w.clock.now())
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(delete.await.unwrap().unwrap(), DeletionStatus::Deleted);
    let info: String = sqlx::query_scalar(
        "SELECT payload->'subscribe_info'->>'keyword' FROM outboxmessage WHERE topic = 'subscribe.deleted'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(info, "先到", "删除事件带的是修改后的快照");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_onto_an_uncommitted_identity_conflicts() {
    let w = world("sub_conflict").await;
    let id = w.add("1", 1).await;
    let progress = json!({"note": [1, 2], "current_priority": 90, "episode_priority": {"1": 90}});
    updated(w.update(id, progress).await.unwrap().unwrap());
    let before = w.get(id).await;
    let rows = w.rows().await;
    w.published();

    let mut tx = w.pool.begin().await.unwrap();
    let rival = request("1", 2, &Value::Null);
    repository::stage_add(
        &mut tx,
        &rival.identity,
        &rival.patch,
        Some("admin"),
        w.clock.now(),
    )
    .await
    .unwrap();
    let update = w.update(id, json!({"season": 2, "keyword": "改季"}));
    w.waiting(1).await;
    tx.commit().await.unwrap();
    assert!(matches!(
        update.await.unwrap(),
        Err(SubscribeError::IdentityConflict)
    ));
    assert_eq!(w.get(id).await, before, "冲突后旧身份与进度不变");
    // 只多出对手的一行订阅（`stage_add` 自带创建活动）
    let after = w.rows().await;
    assert_eq!((after[0], after[1], after[3]), (rows[0] + 1, 0, rows[3]));
    assert!(w.published().is_empty());
}

// ---------------------------------------------------------------------------
// 删除
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_deletes_publish_once() {
    let w = world("sub_delete").await;
    let id = w.add("1", 1).await;
    w.published();
    let tasks: Vec<_> = (0..6).map(|_| w.delete(id)).collect();
    let mut deleted = 0;
    for task in tasks {
        match task.await.unwrap().unwrap() {
            DeletionStatus::Deleted => deleted += 1,
            DeletionStatus::NotFound => {}
            DeletionStatus::Forbidden => panic!("管理员不会被拒绝"),
        }
    }
    assert_eq!(deleted, 1);
    assert_eq!(w.topic("subscribe.deleted").await, 1);
    assert_eq!(w.published(), ["subscribe.deleted"]);
    assert_eq!(w.rows().await[2], 0, "无归属的活动一并回收");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_identity_deletes_split_the_rows() {
    let w = world("sub_del_ident").await;
    for season in 1..=5 {
        w.add("1", season).await;
    }
    w.add("2", 1).await;
    w.published();
    let mut tasks = JoinSet::new();
    for _ in 0..3 {
        let service = w.service.clone();
        tasks.spawn(async move {
            service
                .delete_by_identity("themoviedb", "1", None, &admin())
                .await
                .unwrap()
        });
    }
    assert_eq!(tasks.join_all().await.iter().sum::<usize>(), 5);
    assert_eq!(w.rows().await[0], 1);
    assert_eq!(w.published().len(), 5);
}

#[tokio::test]
async fn shared_activity_survives_until_last_owner_leaves() {
    let w = world("sub_activity").await;
    let id = w.add("1", 1).await;
    let info = w.get(id).await.unwrap();
    let key = info.activity_key.clone().unwrap();
    // 同键的旧历史仍在：删除订阅只移除归属，不回收活动
    sqlx::query("INSERT INTO subscribehistory (name, type, activity_key, username) VALUES ('旧', '电视剧', $1, 'admin')")
        .bind(&key)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        w.service.delete(id, &admin()).await.unwrap(),
        DeletionStatus::Deleted
    );
    assert_eq!(w.rows().await, [0, 1, 1, 2]);
    // 回滚时历史与活动一起恢复
    let mut tx = w.pool.begin().await.unwrap();
    history::stage_delete(&mut tx, 1).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM subscribeactivity")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(left, 0);
    tx.rollback().await.unwrap();
    assert_eq!(w.rows().await, [0, 1, 1, 2]);
    assert_eq!(
        w.service.delete_history(1, &admin()).await.unwrap(),
        DeletionStatus::Deleted
    );
    assert_eq!(w.rows().await, [0, 0, 0, 2]);
}

// ---------------------------------------------------------------------------
// 完成
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_waits_for_completion_and_finds_nothing() {
    let w = world("sub_complete").await;
    let id = w.add("1", 1).await;
    let info = w.get(id).await.unwrap().to_dict();
    let mut tx = w.pool.begin().await.unwrap();
    let patch = SubscriptionHistoryPatch::from_subscription(&info);
    history::stage_completion(&mut tx, id, &patch, w.clock.now())
        .await
        .unwrap();
    let delete = w.delete(id);
    let update = w.update(id, json!({"keyword": "迟到"}));
    w.waiting(2).await;
    repository::stage_delete(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(delete.await.unwrap().unwrap(), DeletionStatus::NotFound);
    assert_eq!(update.await.unwrap().unwrap(), UpdateOutcome::Missing);
    // 归属随完成历史保留：创建与完成两条活动都在
    assert_eq!(w.rows().await, [0, 1, 2, 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_completions_write_one_history() {
    let w = Arc::new(world("sub_complete2").await);
    let id = w.add("1", 1).await;
    let info = w.get(id).await.unwrap().to_dict();
    w.published();
    let mut tasks = JoinSet::new();
    for _ in 0..4 {
        let (w, info) = (w.clone(), info.clone());
        tasks.spawn(async move { w.complete(&info).await });
    }
    let results = tasks.join_all().await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    for error in results.into_iter().filter_map(Result::err) {
        assert!(
            matches!(error, SubscribeError::CompletionConflict(n) if n == id),
            "{error:?}"
        );
    }
    assert_eq!(w.rows().await, [0, 1, 2, 2]);
    assert_eq!(w.published(), ["subscribe.complete"]);
}

#[tokio::test]
async fn stale_snapshot_cannot_complete() {
    let w = world("sub_stale").await;
    let id = w.add("1", 1).await;
    let info = w.get(id).await.unwrap().to_dict();
    w.service.delete(id, &admin()).await.unwrap();
    let before = w.rows().await;
    let conflict = |r: SubscribeResult<()>| {
        assert!(
            matches!(r, Err(SubscribeError::CompletionConflict(_))),
            "{r:?}"
        );
    };
    conflict(w.complete(&info).await);
    assert_eq!(w.rows().await, before, "已删除的订阅不写历史与活动");

    // 主键被复用（如恢复备份）且活动身份不同：旧快照不能完成新的订阅
    let again = w.add("1", 1).await;
    sqlx::query("UPDATE subscribe SET id = $1 WHERE id = $2")
        .bind(i32::try_from(id).unwrap())
        .bind(i32::try_from(again).unwrap())
        .execute(&w.pool)
        .await
        .unwrap();
    let before = w.rows().await;
    conflict(w.complete(&info).await);
    assert_eq!(w.rows().await, before);
    assert!(w.get(id).await.is_some());
}

// ---------------------------------------------------------------------------
// 失败分支
// ---------------------------------------------------------------------------

/// 事件意图写不进去时，业务行、活动与历史全部回滚，也不发布。
#[tokio::test]
async fn outbox_failure_rolls_back_business_rows() {
    let w = world("sub_rollback").await;
    let id = w.add("1", 1).await;
    w.add("1", 2).await;
    let before = (w.rows().await, w.get(id).await);
    w.published();
    w.sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE INSERT ON outboxmessage FOR EACH ROW EXECUTE FUNCTION refuse();",
    )
    .await;
    let info = before.1.as_ref().unwrap().to_dict();
    assert!(
        w.service
            .create(request("9", 1, &Value::Null))
            .await
            .is_err()
    );
    assert!(
        w.update(id, json!({"keyword": "x", "season": 7}))
            .await
            .unwrap()
            .is_err()
    );
    assert!(w.service.reset(id, &admin()).await.is_err());
    assert!(w.service.delete(id, &admin()).await.is_err());
    assert!(
        w.service
            .delete_by_identity("themoviedb", "1", None, &admin())
            .await
            .is_err()
    );
    assert!(w.complete(&info).await.is_err());
    assert_eq!((w.rows().await, w.get(id).await), before);
    assert!(w.published().is_empty());
}

/// 认领写不进去：业务已提交，意图保持 `pending`，不发布。
#[tokio::test]
async fn claim_failure_leaves_the_intent_pending() {
    let w = world("sub_claim").await;
    let id = w.add("1", 1).await;
    w.published();
    w.sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE UPDATE ON outboxmessage FOR EACH ROW EXECUTE FUNCTION refuse();",
    )
    .await;
    let result = w.service.update_status(id, "P", &admin()).await;
    assert!(
        matches!(result, Err(SubscribeError::Outbox(_))),
        "{result:?}"
    );
    assert_eq!(w.get(id).await.unwrap().state, "P");
    assert_eq!(
        w.count("SELECT count(*) FROM outboxmessage WHERE topic = 'subscribe.modified' AND status = 'pending' AND attempt = 0")
            .await,
        1
    );
    assert!(w.published().is_empty());
}

#[derive(Default)]
struct Recorder(Mutex<Vec<NotificationMessage>>);

impl DownloadMessenger for Recorder {
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(message);
        Box::pin(async {})
    }

    fn system_message<'a>(&'a self, _text: &'a str, _title: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// 发布失败的意图与未结算的创建通知由恢复流程接手：事件展开成逐处理器子投递，通知按提交前快照发送。
#[tokio::test]
async fn failed_publications_are_recovered() {
    let w = world("sub_recover").await;
    let mut created = request("1", 1, &Value::Null);
    created.notification = Some(object(
        json!({"title": "已添加订阅", "text": "剧", "mtype": "订阅"}),
    ));
    let id = w.service.create(created).await.unwrap().0;
    w.failing.store(true, Ordering::SeqCst);
    let result = w.service.delete(id, &admin()).await;
    assert!(
        matches!(result, Err(SubscribeError::Effect(_))),
        "{result:?}"
    );
    assert!(w.get(id).await.is_none(), "删除已提交");
    assert_eq!(
        w.count("SELECT count(*) FROM outboxmessage WHERE topic = 'subscribe.deleted' AND status = 'pending' AND attempt = 1")
            .await,
        1
    );

    let recorder = Arc::new(Recorder::default());
    let store = Arc::new(OutboxStore::new(w.pool.clone()));
    let handlers = SubscribeOutboxHandlers::new(
        store.clone(),
        Arc::new(|_| Ok(vec!["plugin.a".to_owned(), "plugin.b".to_owned()])),
        recorder.clone(),
        w.clock.clone(),
    );
    let dispatcher = OutboxDispatcher::new(
        OutboxStore::new(w.pool.clone()),
        handlers.register(HandlerRegistry::new()),
        w.clock.clone(),
    );
    w.clock.advance(3600);
    while dispatcher.dispatch_one().await.unwrap() {}
    assert_eq!(
        w.count("SELECT count(*) FROM outboxmessage WHERE topic LIKE 'subscribe.%' AND status <> 'completed'")
            .await,
        0
    );
    // 创建与删除两个事件 × 两个处理器
    assert_eq!(
        w.count("SELECT count(*) FROM outboxmessage WHERE topic LIKE 'event.handler.%'")
            .await,
        4
    );
    let sent = recorder.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].title.as_deref(), Some("已添加订阅"));
}
