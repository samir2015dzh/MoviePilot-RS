//! 执行者进程被杀后的恢复测试（工单 #75）。
//!
//! 子进程是本测试二进制的 `crash_child`，由环境变量给出库名与场景。子进程到达指定位置后由父测试发送 `SIGKILL`
//! （不运行析构、不归还租约、不回滚），再在父测试里检查：租约到期前不放行、到期后只被接手一次、检查点完好、
//! 旧令牌失效、未提交的收口不留半截。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use mp_runtime::clock::{Clock, ManualClock, SystemClock};
use mp_subscribe_queue::model::{TaskOutcome, TaskSnapshot};
use mp_subscribe_queue::queue::EnqueueRequest;
use mp_subscribe_queue::{SearchQueue, SessionStore, SiteStore};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row};
use support::TestDb;

const CHILD_ENV: &str = "MOVIEPILOT_SEARCH_QUEUE_CRASH_CHILD";
const SIGKILL: i32 = 9;
const LEASE: i64 = 60;
const SITE: i64 = 7;
/// 父测试认领这个站点，作为放行子进程的信号。
const GATE: i64 = 99;

fn start() -> Timestamp {
    "2026-12-10T08:00:00Z".parse().unwrap()
}

struct Stores {
    queue: SearchQueue,
    sessions: SessionStore,
    sites: SiteStore,
}

impl Stores {
    fn new(pool: &PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            queue: SearchQueue::new(pool.clone(), Arc::clone(&clock)),
            sessions: SessionStore::new(pool.clone(), Arc::clone(&clock)),
            sites: SiteStore::new(pool.clone(), clock),
        }
    }

    async fn enqueue(&self, ids: &[i64]) -> String {
        let request = EnqueueRequest {
            subscription_ids: ids,
            source: "automatic",
            priority: 10,
            available_at: HashMap::new(),
            refresh_pending: false,
        };
        self.queue.enqueue(&request).await.unwrap().batch.batch_id
    }
}

fn token(task: &TaskSnapshot) -> &str {
    task.lease_token.as_deref().unwrap()
}

/// 启动子进程。
fn spawn(db: &TestDb, scene: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["crash_child", "--exact", "--nocapture"])
        .env(CHILD_ENV, format!("{scene}:{}", db.name()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn kill(mut child: Child) {
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(SIGKILL), "{status}");
}

/// 等到查询返回真。
async fn wait_for(pool: &PgPool, sql: &'static str) {
    for _ in 0..3000 {
        if sqlx::query_scalar::<_, bool>(sql)
            .fetch_one(pool)
            .await
            .unwrap()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("等待超时：{sql}");
}

async fn world(label: &str) -> (TestDb, PgPool) {
    let db = TestDb::create(label).await;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(db.options())
        .await
        .unwrap();
    mp_db::prepare_database(&pool).await.unwrap();
    (db, pool)
}

/// 子进程入口：父测试未设置 [`CHILD_ENV`] 时直接返回。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_child() {
    let Ok(spec) = std::env::var(CHILD_ENV) else {
        return;
    };
    let (scene, database) = spec.split_once(':').unwrap();
    let url = std::env::var("MOVIEPILOT_TEST_PG_URL").unwrap();
    let options = PgConnectOptions::from_str(url.trim())
        .unwrap()
        .database(database);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    if scene == "worker" {
        let stores = Stores::new(&pool, Arc::new(SystemClock));
        loop {
            work(&stores).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let stores = Stores::new(&pool, Arc::new(ManualClock::new(start())));
    let task = stores
        .queue
        .claim_next("子进程", LEASE)
        .await
        .unwrap()
        .unwrap();
    stores
        .sessions
        .create(&task.task_id, "进度", Some(token(&task)))
        .await
        .unwrap()
        .unwrap();
    let claim = stores
        .sites
        .claim_site(SITE, "子进程", LEASE, 0.0)
        .await
        .unwrap();
    assert!(claim.acquired);
    stores
        .queue
        .update_task_phase(&task.task_id, token(&task), "searching", Some(SITE))
        .await
        .unwrap();
    if scene == "finishing" {
        // 等父测试锁住批次行；随后任务与检查点已改，停在批次汇总上，事务尚未提交
        wait_for(&pool, "SELECT count(*) > 1 FROM subscriptionsitebudget").await;
        let done = TaskOutcome::Completed;
        let _ = stores
            .queue
            .finish_task(&task.task_id, token(&task), done, None)
            .await;
    }
    tokio::time::sleep(Duration::from_mins(5)).await;
}

/// 消费者的一轮：认领、写两次检查点、收口。被杀后由下一个进程接着做。
async fn work(stores: &Stores) {
    let Some(task) = stores.queue.claim_next("子进程", 1).await.unwrap() else {
        return;
    };
    let lease = Some(token(&task));
    let session = match stores.sessions.get(&task.task_id).await.unwrap() {
        Some(session) => Some(session),
        None => stores
            .sessions
            .create(&task.task_id, "1", lease)
            .await
            .unwrap(),
    };
    tokio::time::sleep(Duration::from_millis(5)).await;
    if let Some(session) = session {
        let _ = stores.sessions.save(&session, "2", lease).await.unwrap();
    }
    let done = TaskOutcome::Completed;
    let _ = stores
        .queue
        .finish_task(&task.task_id, token(&task), done, None)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_worker_is_recovered_after_the_lease_expires() {
    let (db, pool) = world("crash_worker").await;
    let clock = Arc::new(ManualClock::new(start()));
    let stores = Stores::new(&pool, clock.clone());
    let batch = stores.enqueue(&[1]).await;
    let child = spawn(&db, "searching");
    wait_for(
        &pool,
        "SELECT EXISTS (SELECT 1 FROM subscriptionsearchtask WHERE phase = 'searching')",
    )
    .await;
    kill(child);
    let row = sqlx::query("SELECT task_id, lease_token FROM subscriptionsearchtask")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (task_id, stale): (String, String) = (row.get(0), row.get(1));

    // 到期前任务与站点都不放行
    clock.advance(SignedDuration::from_secs(LEASE - 1));
    let queue = &stores.queue;
    assert!(queue.claim_next("接手", LEASE).await.unwrap().is_none());
    let site = stores.sites.claim_site(SITE, "接手", LEASE, 0.0);
    assert!(!site.await.unwrap().acquired);

    clock.advance(SignedDuration::from_secs(1));
    let task = queue.claim_next("接手", LEASE).await.unwrap().unwrap();
    assert_eq!((&task.task_id, task.attempt_count), (&task_id, 2));
    assert!(queue.claim_next("再来", LEASE).await.unwrap().is_none());
    let site = stores.sites.claim_site(SITE, "接手", LEASE, 0.0);
    let site = site.await.unwrap();
    assert!(site.acquired);
    assert_eq!(site.consecutive_failures, 0);

    // 检查点完好，旧令牌失效，新执行者接着写到收口
    let session = stores.sessions.get(&task_id).await.unwrap().unwrap();
    assert_eq!((session.version, session.payload.as_str()), (0, "进度"));
    let late = stores.sessions.save(&session, "迟到", Some(&stale)).await;
    assert_eq!(late.unwrap(), None);
    let done = TaskOutcome::Completed;
    assert!(
        !queue
            .finish_task(&task_id, &stale, done, None)
            .await
            .unwrap()
    );
    let next = stores.sessions.save(&session, "续", Some(token(&task)));
    assert_eq!(next.await.unwrap().unwrap().version, 1);
    assert!(
        queue
            .finish_task(&task_id, token(&task), done, None)
            .await
            .unwrap()
    );
    assert_eq!(stores.sessions.get(&task_id).await.unwrap(), None);
    let batch = queue.get_batch(&batch).await.unwrap().unwrap();
    assert_eq!(
        (batch.state.as_str(), batch.finished_count),
        ("completed", 1)
    );
}

/// 收口事务执行到一半被杀：任务、检查点与批次都保持原样，队列锁随连接释放，其他消费者继续工作。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_mid_transaction_leaves_nothing_behind() {
    let (db, pool) = world("crash_finish").await;
    let clock = Arc::new(ManualClock::new(start()));
    let stores = Stores::new(&pool, clock.clone());
    let batch = stores.enqueue(&[1]).await;
    let child = spawn(&db, "finishing");
    wait_for(
        &pool,
        "SELECT EXISTS (SELECT 1 FROM subscriptionsearchtask WHERE phase = 'searching')",
    )
    .await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM subscriptionsearchbatch FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    // 批次行已锁住，放行子进程收口
    let gate = stores.sites.claim_site(GATE, "父进程", LEASE, 0.0);
    assert!(gate.await.unwrap().acquired);
    wait_for(
        &pool,
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() \
         AND wait_event_type = 'Lock' AND query LIKE 'UPDATE subscriptionsearchbatch%')",
    )
    .await;
    kill(child);
    let before = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT t.state, t.lease_token, (SELECT count(*) FROM searchsession) \
         FROM subscriptionsearchtask t",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((before.0.as_str(), before.2), ("running", 1));
    holder.commit().await.unwrap();

    // 服务端发现连接断开后回滚，队列锁随之释放；认领在此之前只是排队
    let queue = &stores.queue;
    assert!(queue.claim_next("接手", LEASE).await.unwrap().is_none());
    let current = queue.get_batch(&batch).await.unwrap().unwrap();
    assert_eq!(
        (current.state.as_str(), current.finished_count),
        ("running", 0)
    );
    clock.advance(SignedDuration::from_secs(LEASE));
    let task = queue.claim_next("接手", LEASE).await.unwrap().unwrap();
    assert_eq!(task.attempt_count, 2);
    assert_ne!(task.lease_token.as_deref(), Some(before.1.as_str()));
    let session = stores.sessions.get(&task.task_id).await.unwrap().unwrap();
    assert_eq!(session.payload, "进度");
}

/// 消费者进程反复在任意位置被杀并重启：每个任务最终恰好完成一次，不留租约与检查点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeatedly_killed_workers_finish_every_task() {
    let (db, pool) = world("crash_loop").await;
    let stores = Stores::new(&pool, Arc::new(SystemClock));
    let ids: Vec<i64> = (1..=60).collect();
    let batch = stores.enqueue(&ids).await;
    for round in 0..4_u64 {
        let children = [spawn(&db, "worker"), spawn(&db, "worker")];
        // 等到有进展再杀，偏移量使被杀位置落在一轮工作的不同阶段
        wait_for(
            &pool,
            "SELECT EXISTS (SELECT 1 FROM subscriptionsearchtask WHERE state = 'running' \
             AND lease_expires_at > to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS') || '+00:00')",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(40 + 7 * round)).await;
        children.into_iter().for_each(kill);
    }
    let last = spawn(&db, "worker");
    wait_for(
        &pool,
        "SELECT NOT EXISTS (SELECT 1 FROM subscriptionsearchtask WHERE active_key IS NOT NULL)",
    )
    .await;
    kill(last);
    let batch = stores.queue.get_batch(&batch).await.unwrap().unwrap();
    assert_eq!(
        (
            batch.state.as_str(),
            batch.finished_count,
            batch.total_count
        ),
        ("completed", 60, 60)
    );
    let (leases, sessions): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM subscriptionsearchtask WHERE lease_token IS NOT NULL), \
                (SELECT count(*) FROM searchsession)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((leases, sessions), (0, 0));
}
