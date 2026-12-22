//! 执行队列、检查点与站点预算在真实 `PostgreSQL` 上的并发测试（工单 #75）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。需要「对方尚未提交」的用例由测试自己
//! 持有行锁或队列锁，再确认被测操作确实在等锁，不靠计时猜测先后；竞争类用例反复多轮，只断言两种合法结局。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use jiff::SignedDuration;
use mp_runtime::clock::ManualClock;
use mp_search::ports::{AcquireError, SiteBudget, WaitReason};
use mp_subscribe_queue::budget::{BudgetHost, BudgetOptions, QueueTask};
use mp_subscribe_queue::model::{BatchSnapshot, TaskOutcome, TaskSnapshot};
use mp_subscribe_queue::queue::{Deferral, EnqueueRequest, EnqueueResult, QUEUE_LOCK_KEY};
use mp_subscribe_queue::{SearchQueue, SessionStore, SiteStore, SubscriptionSiteBudget};
use mp_torrent::transport::BoxFuture;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use support::TestDb;
use tokio::sync::Barrier;
use tokio::task::JoinSet;

const LEASE: i64 = 60;

struct World {
    _db: TestDb,
    pool: PgPool,
    clock: Arc<ManualClock>,
    queue: SearchQueue,
    sessions: SessionStore,
    sites: SiteStore,
}

async fn world(label: &str) -> World {
    let db = TestDb::create(label).await;
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect_with(db.options())
        .await
        .unwrap();
    mp_db::prepare_database(&pool).await.unwrap();
    let clock = Arc::new(ManualClock::new("2026-12-10T08:00:00Z".parse().unwrap()));
    World {
        queue: SearchQueue::new(pool.clone(), clock.clone()),
        sessions: SessionStore::new(pool.clone(), clock.clone()),
        sites: SiteStore::new(pool.clone(), clock.clone()),
        _db: db,
        pool,
        clock,
    }
}

impl World {
    async fn enqueue(&self, ids: &[i64]) -> EnqueueResult {
        enqueue(&self.queue, ids).await
    }

    async fn claim(&self) -> TaskSnapshot {
        self.queue.claim_next("主", LEASE).await.unwrap().unwrap()
    }

    fn advance(&self, seconds: i64) {
        self.clock.advance(SignedDuration::from_secs(seconds));
    }

    async fn task(&self, id: &str) -> TaskSnapshot {
        self.queue.get_task(id).await.unwrap().unwrap()
    }

    async fn batch(&self, id: &str) -> BatchSnapshot {
        self.queue.get_batch(id).await.unwrap().unwrap()
    }

    /// 等到本库恰有 `count` 个连接在等锁。
    async fn wait_blocked(&self, count: i64) {
        for _ in 0..1000 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&self.pool)
            .await
            .unwrap();
            if waiting == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("没有等到 {count} 个连接等锁");
    }

    fn budget(&self, host: Arc<dyn BudgetHost>) -> SubscriptionSiteBudget {
        let options = BudgetOptions::new("预算".to_owned(), host);
        SubscriptionSiteBudget::new(self.pool.clone(), self.clock.clone(), options)
    }

    /// 等到站点租约被归还。
    async fn wait_site_released(&self, site_id: i64) {
        for _ in 0..1000 {
            let held: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM subscriptionsitebudget \
                 WHERE site_id = $1 AND lease_token IS NOT NULL",
            )
            .bind(site_id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            if held == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("站点 {site_id} 的租约没有归还");
    }
}

async fn enqueue(queue: &SearchQueue, ids: &[i64]) -> EnqueueResult {
    let request = EnqueueRequest {
        subscription_ids: ids,
        source: "automatic",
        priority: 10,
        available_at: HashMap::new(),
        refresh_pending: false,
    };
    queue.enqueue(&request).await.unwrap()
}

fn token(task: &TaskSnapshot) -> &str {
    task.lease_token.as_deref().unwrap()
}

/// 每种终态的任务数与批次计数一致，且状态符合汇总规则。
fn assert_settled(batch: &BatchSnapshot, state: &str, counts: [i64; 4]) {
    let actual = [
        batch.finished_count,
        batch.failed_count,
        batch.cancelled_count,
        batch.skipped_count,
    ];
    assert_eq!((batch.state.as_str(), actual), (state, counts), "{batch:?}");
    assert!(batch.finished_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_task_goes_to_one_consumer() {
    let world = world("queue_single").await;
    for round in 1..=10 {
        world.enqueue(&[round]).await;
        let barrier = Arc::new(Barrier::new(8));
        let mut consumers = JoinSet::new();
        for index in 0..8 {
            let (queue, barrier) = (world.queue.clone(), Arc::clone(&barrier));
            consumers.spawn(async move {
                barrier.wait().await;
                queue
                    .claim_next(&format!("消费者{index}"), LEASE)
                    .await
                    .unwrap()
            });
        }
        let won: Vec<TaskSnapshot> = consumers.join_all().await.into_iter().flatten().collect();
        assert_eq!(won.len(), 1);
        assert_eq!((won[0].subscription_id, won[0].attempt_count), (round, 1));
        assert_eq!(
            world.task(&won[0].task_id).await.lease_token,
            won[0].lease_token
        );
    }
}

/// 消费者多于任务时也不会漏领：每个消费者都干到队列真正为空才停。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consumers_drain_the_queue_exactly_once() {
    let world = world("queue_drain").await;
    let first = world.enqueue(&(1..=24).collect::<Vec<_>>()).await.batch;
    let second = world.enqueue(&(21..=40).collect::<Vec<_>>()).await;
    assert_eq!((second.created_count, second.coalesced_count), (16, 4));
    let barrier = Arc::new(Barrier::new(8));
    let mut consumers = JoinSet::new();
    for index in 0..8 {
        let (queue, barrier) = (world.queue.clone(), Arc::clone(&barrier));
        consumers.spawn(async move {
            barrier.wait().await;
            let mut done = Vec::new();
            while let Some(task) = queue
                .claim_next(&format!("消费者{index}"), LEASE)
                .await
                .unwrap()
            {
                let outcome = match task.subscription_id % 8 {
                    0 => TaskOutcome::Skipped,
                    1 => TaskOutcome::Cancelled,
                    _ => TaskOutcome::Completed,
                };
                assert!(
                    queue
                        .update_task_phase(&task.task_id, token(&task), "searching", Some(1))
                        .await
                        .unwrap()
                );
                assert!(
                    queue
                        .finish_task(&task.task_id, token(&task), outcome, None)
                        .await
                        .unwrap()
                );
                done.push(task.subscription_id);
            }
            done
        });
    }
    let mut done: Vec<i64> = consumers.join_all().await.into_iter().flatten().collect();
    done.sort_unstable();
    assert_eq!(done, (1..=40).collect::<Vec<_>>());
    assert_settled(
        &world.batch(&first.batch_id).await,
        "cancelled",
        [18, 0, 3, 3],
    );
    assert_settled(
        &world.batch(&second.batch.batch_id).await,
        "cancelled",
        [12, 0, 2, 2],
    );
}

/// 同批任务同时收口：最后提交的一方看得到其余任务的终态，批次不会停在运行中。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_finishes_settle_the_batch() {
    let world = world("queue_finish").await;
    for round in 0..10 {
        let batch = world.enqueue(&[1, 2, 3, 4, 5, 6]).await.batch;
        let barrier = Arc::new(Barrier::new(6));
        let mut workers = JoinSet::new();
        for index in 0..6 {
            let task = world.claim().await;
            let (queue, barrier) = (world.queue.clone(), Arc::clone(&barrier));
            let outcome = match index {
                0 if round % 2 == 0 => TaskOutcome::Failed,
                1 => TaskOutcome::Skipped,
                _ => TaskOutcome::Completed,
            };
            workers.spawn(async move {
                barrier.wait().await;
                let error = (outcome == TaskOutcome::Failed).then_some("出错");
                queue
                    .finish_task(&task.task_id, token(&task), outcome, error)
                    .await
                    .unwrap()
            });
        }
        assert_eq!(workers.join_all().await, [true; 6]);
        let batch = world.batch(&batch.batch_id).await;
        if round % 2 == 0 {
            assert_settled(&batch, "failed", [4, 1, 0, 1]);
            assert_eq!(batch.last_error.as_deref(), Some("出错"));
        } else {
            assert_settled(&batch, "skipped", [5, 0, 0, 1]);
        }
    }
}

/// 租约到期后只有一个消费者接手，旧令牌的全部提交都被拒绝且不留痕迹。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_lease_is_taken_over_once() {
    let world = world("queue_takeover").await;
    world.enqueue(&[1]).await;
    let old = world.claim().await;
    let snapshot = world
        .sessions
        .create(&old.task_id, "旧进度", old.lease_token.as_deref())
        .await
        .unwrap()
        .unwrap();
    world.advance(LEASE);
    let mut consumers = JoinSet::new();
    for index in 0..8 {
        let queue = world.queue.clone();
        consumers.spawn(async move {
            queue
                .claim_next(&format!("接手{index}"), LEASE)
                .await
                .unwrap()
        });
    }
    let won: Vec<TaskSnapshot> = consumers.join_all().await.into_iter().flatten().collect();
    assert_eq!(won.len(), 1);
    assert_eq!((&won[0].task_id, won[0].attempt_count), (&old.task_id, 2));
    let before = world.task(&old.task_id).await;

    let (id, stale) = (old.task_id.as_str(), token(&old));
    let queue = &world.queue;
    let deferral = Deferral {
        available_at: "2026-12-10T09:00:00+00:00",
        phase: "waiting_site_budget",
        message: None,
        pending_site_ids: Some(&[1]),
    };
    assert!(!queue.renew_task(id, stale, LEASE).await.unwrap());
    assert!(
        !queue
            .update_task_phase(id, stale, "searching", None)
            .await
            .unwrap()
    );
    assert!(
        !queue
            .finish_task(id, stale, TaskOutcome::Completed, None)
            .await
            .unwrap()
    );
    assert!(!queue.release_task(id, stale, true).await.unwrap());
    assert!(!queue.defer_task(id, stale, &deferral).await.unwrap());
    let sessions = &world.sessions;
    assert_eq!(
        sessions.save(&snapshot, "迟到", Some(stale)).await.unwrap(),
        None
    );
    assert_eq!(
        sessions.create(id, "迟到", Some(stale)).await.unwrap(),
        None
    );
    assert!(!sessions.delete(&snapshot, Some(stale)).await.unwrap());
    assert_eq!(world.task(id).await, before);
    assert_eq!(sessions.get(id).await.unwrap(), Some(snapshot));
}

/// 到期时刻旧执行者收口（或续租）与别人认领同时发生：恰有一方成功。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_owner_races_the_next_claim() {
    let world = world("queue_late").await;
    let mut kept = 0;
    for round in 0..30 {
        world.enqueue(&[1]).await;
        let old = world.claim().await;
        world.advance(LEASE);
        let renews = round % 2 == 0;
        let late = async {
            if renews {
                world
                    .queue
                    .renew_task(&old.task_id, token(&old), LEASE)
                    .await
                    .unwrap()
            } else {
                world
                    .queue
                    .finish_task(&old.task_id, token(&old), TaskOutcome::Completed, None)
                    .await
                    .unwrap()
            }
        };
        let next = world.queue.claim_next("接手", LEASE);
        // 交换轮询次序，使两边都有机会先拿到队列锁
        let (late, next) = if round % 4 < 2 {
            tokio::join!(late, next)
        } else {
            let (next, late) = tokio::join!(next, late);
            (late, next)
        };
        let next = next.unwrap();
        assert_ne!(late, next.is_some(), "第 {round} 轮");
        kept += usize::from(late);
        let current = world.task(&old.task_id).await;
        if let Some(next) = next {
            assert_eq!(current.lease_token, next.lease_token);
        } else if renews {
            assert_eq!(current.lease_token, old.lease_token);
        } else {
            assert_eq!(current.state, "completed");
        }
        if let Some(token) = &current.lease_token {
            let done = TaskOutcome::Completed;
            assert!(
                world
                    .queue
                    .finish_task(&old.task_id, token, done, None)
                    .await
                    .unwrap()
            );
        }
        assert_settled(&world.batch(&old.batch_id).await, "completed", [1, 0, 0, 0]);
    }
    assert!((1..30).contains(&kept), "两种结局都应出现：{kept}");
}

/// 时刻在取得队列锁之后读取：排队等锁期间到期的租约视为已过期。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_reads_the_clock_after_waiting() {
    let world = world("queue_clock").await;
    world.enqueue(&[1]).await;
    let old = world.claim().await;
    let mut holder = world.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(QUEUE_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .unwrap();
    let queue = world.queue.clone();
    let claim = tokio::spawn(async move { queue.claim_next("接手", LEASE).await.unwrap() });
    world.wait_blocked(1).await;
    world.advance(LEASE);
    holder.commit().await.unwrap();
    let task = claim.await.unwrap().unwrap();
    assert_eq!(task.task_id, old.task_id);
    assert_eq!(
        task.lease_expires_at.as_deref(),
        Some("2026-12-10T08:02:00+00:00")
    );
}

/// 取消与认领、收口同时发生：没有任务逃过取消，批次总能收口。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_races_claims_and_finishes() {
    let world = world("queue_cancel").await;
    for round in 0..15 {
        let batch = world.enqueue(&[1, 2, 3, 4, 5, 6]).await.batch;
        let finishing = world.claim().await;
        let barrier = Arc::new(Barrier::new(6));
        let mut consumers = JoinSet::new();
        for index in 0..4 {
            let (queue, barrier) = (world.queue.clone(), Arc::clone(&barrier));
            consumers.spawn(async move {
                barrier.wait().await;
                queue
                    .claim_next(&format!("消费者{index}"), LEASE)
                    .await
                    .unwrap()
            });
        }
        let finish = async {
            barrier.wait().await;
            world
                .queue
                .finish_task(
                    &finishing.task_id,
                    token(&finishing),
                    TaskOutcome::Completed,
                    None,
                )
                .await
                .unwrap()
        };
        let cancel = async {
            barrier.wait().await;
            for _ in 0..round % 5 {
                tokio::task::yield_now().await;
            }
            world.queue.request_cancel(&batch.batch_id).await.unwrap()
        };
        let (finished, cancelled) = tokio::join!(finish, cancel);
        assert!(finished && cancelled);
        let claimed: Vec<TaskSnapshot> = consumers.join_all().await.into_iter().flatten().collect();
        // 取消之后不再有任务可认领，已认领的都看得到取消
        assert!(
            world
                .queue
                .claim_next("迟到", LEASE)
                .await
                .unwrap()
                .is_none()
        );
        let running = i64::try_from(claimed.len()).unwrap();
        for task in &claimed {
            assert!(
                world
                    .queue
                    .is_cancel_requested(&task.task_id)
                    .await
                    .unwrap()
            );
            let current = world.task(&task.task_id).await;
            assert_eq!(
                (current.state.as_str(), current.phase.as_str()),
                ("running", "cancelling")
            );
        }
        let snapshot = world.batch(&batch.batch_id).await;
        assert_eq!(
            (snapshot.finished_count, snapshot.cancelled_count),
            (1, 5 - running)
        );
        let mut releases = JoinSet::new();
        for task in claimed {
            let queue = world.queue.clone();
            releases.spawn(async move {
                queue
                    .release_task(&task.task_id, token(&task), false)
                    .await
                    .unwrap()
            });
        }
        assert!(releases.join_all().await.into_iter().all(|done| done));
        assert_settled(
            &world.batch(&batch.batch_id).await,
            "cancelled",
            [1, 0, 5, 0],
        );
    }
}

/// 订阅次序相反的入队同时进行：不死锁，每个订阅只有一个未结束的任务。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_enqueues_keep_one_active_task() {
    let world = world("queue_enqueue").await;
    let forward: Vec<i64> = (1..=20).collect();
    let backward: Vec<i64> = (1..=20).rev().collect();
    let mut producers = JoinSet::new();
    for index in 0..8 {
        let queue = world.queue.clone();
        let ids = if index % 2 == 0 {
            forward.clone()
        } else {
            backward.clone()
        };
        producers.spawn(async move { enqueue(&queue, &ids).await });
    }
    let results = producers.join_all().await;
    let created: usize = results.iter().map(|r| r.created_count).sum();
    let coalesced: usize = results.iter().map(|r| r.coalesced_count).sum();
    assert_eq!((created, coalesced), (20, 140));
    // 并入的请求都指向承接任务的批次
    let owners: BTreeSet<&String> = results.iter().flat_map(|r| &r.active_batch_ids).collect();
    let creators: BTreeSet<&String> = results
        .iter()
        .filter(|r| r.created_count > 0)
        .map(|r| &r.batch.batch_id)
        .collect();
    assert_eq!(owners, creators);
    let active: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT subscription_id) FROM subscriptionsearchtask WHERE active_key IS NOT NULL",
    )
    .fetch_one(&world.pool)
    .await
    .unwrap();
    assert_eq!(active, 20);
}

/// 入队与收口同时发生：要么并入尚未结束的任务，要么得到新任务，请求不会落空。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enqueue_races_the_running_task() {
    let world = world("queue_requeue").await;
    for _ in 0..20 {
        world.enqueue(&[1]).await;
        let task = world.claim().await;
        let ids = [1];
        let (finished, result) = tokio::join!(
            world
                .queue
                .finish_task(&task.task_id, token(&task), TaskOutcome::Completed, None),
            world.enqueue(&ids)
        );
        assert!(finished.unwrap());
        assert_eq!(result.created_count + result.coalesced_count, 1);
        let next = world.queue.claim_next("主", LEASE).await.unwrap();
        assert_eq!(next.is_some(), result.created_count == 1);
        if let Some(next) = next {
            let done = TaskOutcome::Completed;
            assert!(
                world
                    .queue
                    .finish_task(&next.task_id, token(&next), done, None)
                    .await
                    .unwrap()
            );
        }
    }
}

/// 站点在任意时刻最多一个在途请求，包括首次建立预算记录的竞争。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn site_capacity_is_never_exceeded() {
    let world = world("site_capacity").await;
    let sites = Arc::new(world.sites.clone());
    let in_flight = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let barrier = Arc::new(Barrier::new(8));
    let mut workers = JoinSet::new();
    for index in 0..8 {
        let (sites, in_flight, barrier) = (
            Arc::clone(&sites),
            Arc::clone(&in_flight),
            Arc::clone(&barrier),
        );
        workers.spawn(async move {
            barrier.wait().await;
            let (mut won, mut busy) = (0, 0);
            for turn in 0..40 {
                let site: usize = (index + turn) % 2;
                let site_id = i64::try_from(site).unwrap() + 1;
                let owner = format!("执行者{index}");
                let claim = sites.claim_site(site_id, &owner, LEASE, 0.0).await.unwrap();
                if !claim.acquired {
                    assert_eq!(claim.wait_reason, Some(WaitReason::Busy));
                    assert_eq!(claim.lease_token, None);
                    busy += 1;
                    continue;
                }
                assert_eq!(in_flight[site].fetch_add(1, Ordering::SeqCst), 0);
                tokio::time::sleep(Duration::from_millis(1)).await;
                in_flight[site].fetch_sub(1, Ordering::SeqCst);
                let lease = claim.lease_token.unwrap();
                assert!(
                    sites
                        .finish_site(site_id, &lease, "success", &claim.retry_at, None)
                        .await
                        .unwrap()
                );
                won += 1;
            }
            (won, busy)
        });
    }
    let totals = workers.join_all().await;
    let won: i32 = totals.iter().map(|(won, _)| won).sum();
    let busy: i32 = totals.iter().map(|(_, busy)| busy).sum();
    assert_eq!(won + busy, 320);
    assert!(won > 0 && busy > 0, "应当既有成功也有争用：{totals:?}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM subscriptionsitebudget")
        .fetch_one(&world.pool)
        .await
        .unwrap();
    assert_eq!(rows, 2);
}

/// 请求间隔与租约过期在并发下同样只放行一个，过期执行者的结果不计入。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn site_interval_and_expiry_admit_one() {
    let world = world("site_interval").await;
    let race = async || {
        let mut claims = JoinSet::new();
        for index in 0..8 {
            let sites = world.sites.clone();
            claims.spawn(async move {
                sites
                    .claim_site(1, &format!("执行者{index}"), LEASE, 5.0)
                    .await
                    .unwrap()
            });
        }
        claims.join_all().await
    };
    let first = race().await;
    let old = first.iter().find(|c| c.acquired).unwrap();
    assert_eq!(first.iter().filter(|c| c.acquired).count(), 1);
    // 租约到期前后各抢一轮
    world.advance(LEASE - 1);
    assert!(race().await.iter().all(|c| !c.acquired));
    world.advance(1);
    let second = race().await;
    let new: Vec<_> = second.iter().filter(|c| c.acquired).collect();
    assert_eq!(new.len(), 1);
    let stale = old.lease_token.as_deref().unwrap();
    let next = "2026-12-10T12:00:00+00:00";
    assert!(
        !world
            .sites
            .finish_site(1, stale, "error", next, Some("迟到"))
            .await
            .unwrap()
    );
    let lease = new[0].lease_token.as_deref().unwrap();
    assert!(
        world
            .sites
            .finish_site(1, lease, "success", &new[0].retry_at, None)
            .await
            .unwrap()
    );
    // 归还后仍在间隔内，过了间隔才放行，迟到的失败没有计入
    let waiting = race().await;
    assert!(
        waiting
            .iter()
            .all(|c| c.wait_reason == Some(WaitReason::Cooldown))
    );
    world.advance(6);
    let third = race().await;
    assert_eq!(third.iter().filter(|c| c.acquired).count(), 1);
    assert!(third.iter().all(|c| c.consecutive_failures == 0));
}

/// 写检查点已通过租约检查但尚未提交时，认领要等它写完；接手者读到的一定是最后一次写入。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn takeover_waits_for_an_inflight_checkpoint() {
    let world = world("session_takeover").await;
    world.enqueue(&[1]).await;
    let old = world.claim().await;
    let lease = old.lease_token.clone();
    let created = world
        .sessions
        .create(&old.task_id, "一", lease.as_deref())
        .await
        .unwrap()
        .unwrap();
    let mut holder = world.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM searchsession FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let sessions = world.sessions.clone();
    let save = tokio::spawn(async move {
        sessions
            .save(&created, "二", lease.as_deref())
            .await
            .unwrap()
    });
    world.wait_blocked(1).await;
    world.advance(LEASE);
    let queue = world.queue.clone();
    let claim = tokio::spawn(async move { queue.claim_next("接手", LEASE).await.unwrap() });
    world.wait_blocked(2).await;
    holder.commit().await.unwrap();
    let saved = save.await.unwrap().unwrap();
    let task = claim.await.unwrap().unwrap();
    let current = world.sessions.get(&task.task_id).await.unwrap();
    assert_eq!(current, Some(saved.clone()));
    assert_eq!(saved.payload, "二");
    // 旧执行者再写已无效，接手者从最后进度继续
    let late = world
        .sessions
        .save(&saved, "迟到", old.lease_token.as_deref());
    assert_eq!(late.await.unwrap(), None);
    let next = world
        .sessions
        .save(&saved, "三", task.lease_token.as_deref());
    assert_eq!(next.await.unwrap().unwrap().payload, "三");
}

/// 多个任务同时写检查点并互相清理对方的过期检查点：不死锁，自己的写入都在。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_checkpoint_cleanup_does_not_deadlock() {
    let world = world("session_purge").await;
    world.enqueue(&(1..=8).collect::<Vec<_>>()).await;
    let mut tasks = Vec::new();
    for _ in 0..8 {
        tasks.push(world.claim().await);
    }
    for round in 0..10 {
        sqlx::query("UPDATE searchsession SET updated_at = '2026-01-01T00:00:00+00:00'")
            .execute(&world.pool)
            .await
            .unwrap();
        let mut writers = JoinSet::new();
        for task in tasks.clone() {
            let sessions = world.sessions.clone();
            writers.spawn(async move {
                let payload = format!("{}#{round}", task.subscription_id);
                let lease = task.lease_token.as_deref();
                let created = sessions.create(&task.task_id, &payload, lease).await;
                let created = created.unwrap().unwrap();
                let saved = sessions.save(&created, &format!("{payload}+"), lease).await;
                (task.task_id, saved.unwrap().unwrap())
            });
        }
        for (task_id, saved) in writers.join_all().await {
            assert_eq!(
                world.sessions.get(&task_id).await.unwrap(),
                Some(saved.clone())
            );
            assert!(saved.payload.ends_with(&format!("#{round}+")));
        }
    }
}

struct Host(Result<(), String>);

impl BudgetHost for Host {
    fn should_stop(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }

    fn report_phase<'a>(
        &'a self,
        _phase: &'a str,
        _site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { self.0.clone() })
    }
}

/// 认领途中被取消、阶段写入失败、请求途中被丢弃：租约都会归还，且不计为站点失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_site_leases_are_returned() {
    let world = world("site_abandon").await;
    let budget = world.budget(Arc::new(Host(Ok(()))));
    let claim = budget.acquire(1, 5.0).await.unwrap();
    budget.abandon(claim);
    world.wait_site_released(1).await;
    // 请求可能已经发出，预留的间隔照样生效
    let error = budget.acquire(1, 5.0).await.unwrap_err();
    assert!(matches!(
        error,
        AcquireError::Unavailable(ref e)
            if e.wait_reason == Some(WaitReason::Cooldown) && e.consecutive_failures == 0
    ));
    world.advance(10);

    let mut holder = world.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM subscriptionsitebudget FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let waiting = budget.clone();
    let acquire = tokio::spawn(async move { waiting.acquire(1, 0.0).await.map(|_| ()) });
    world.wait_blocked(1).await;
    acquire.abort();
    assert!(acquire.await.unwrap_err().is_cancelled());
    holder.commit().await.unwrap();
    // 认领照样提交，随后由返回值归还：更新时间变为当前时刻而租约为空
    let mut returned = false;
    for _ in 0..1000 {
        returned = sqlx::query_scalar(
            "SELECT lease_token IS NULL AND updated_at = '2026-12-10T08:00:10+00:00' \
             FROM subscriptionsitebudget",
        )
        .fetch_one(&world.pool)
        .await
        .unwrap();
        if returned {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(returned);

    let failing = world.budget(Arc::new(Host(Err("数据库故障".to_owned()))));
    let error = failing.acquire(1, 0.0).await.unwrap_err();
    assert!(matches!(error, AcquireError::Failed(ref e) if e == "数据库故障"));
    world.wait_site_released(1).await;
    assert!(budget.acquire(1, 0.0).await.is_ok());
}

/// 多个任务通过各自的预算抢同一站点，途中批次被取消：不再发出新的认领，已取得的照常归还。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budgets_share_a_site_across_tasks() {
    let world = world("site_shared").await;
    let batch = world.enqueue(&[1, 2, 3, 4]).await.batch;
    let mut budgets = Vec::new();
    for _ in 0..4 {
        let task = world.claim().await;
        budgets.push(world.budget(Arc::new(QueueTask {
            queue: world.queue.clone(),
            task_id: task.task_id.clone(),
            lease_token: token(&task).to_owned(),
        })));
    }
    let race = async || {
        let mut claims = JoinSet::new();
        for (index, budget) in budgets.iter().cloned().enumerate() {
            claims.spawn(async move { (index, budget.acquire(1, 0.0).await) });
        }
        claims.join_all().await
    };
    let mut held = Vec::new();
    for (index, result) in race().await {
        match result {
            Ok(claim) => held.push((index, claim)),
            Err(AcquireError::Unavailable(e)) => assert_eq!(e.wait_reason, Some(WaitReason::Busy)),
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!(held.len(), 1);
    assert!(world.queue.request_cancel(&batch.batch_id).await.unwrap());
    for (_, result) in race().await {
        assert!(matches!(result, Err(AcquireError::Cancelled)));
    }
    let (index, claim) = held.remove(0);
    budgets[index].abandon(claim);
    world.wait_site_released(1).await;
}
