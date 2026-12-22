//! 队列任务的可靠性与安全：多个消费者、租约过期后被接手、提交前核验、站点程序出错，以及日志归属与隐去密钥。
//!
//! 场景取自契约，只改动测试关心的部分；其余替身与对拍相同。

use mp_subscribe_queue::admission::ExecutionAdmission;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::AssertSqlSafe;

use crate::chain_support::Port;
use crate::logs;
use crate::world::{Process, World, run_sql};

/// 一条订阅、站点 1 一页三集、下载后补齐。
const COMPLETES: &str = "定时检查补齐并完成";

/// 排入一次自动搜索，时钟已到可执行时刻。
async fn enqueue(world: &World, source: &str) {
    let request = mp_subscribe_queue::queue::EnqueueRequest {
        subscription_ids: &[1],
        source,
        priority: 10,
        ..Default::default()
    };
    world.queue().enqueue(&request).await.unwrap();
}

async fn resume(world: &World, process: &Process) {
    let host = Port(world.fakes.clone());
    Box::pin(process.search.resume(50, &[], &host))
        .await
        .unwrap();
    process.flush();
}

/// 一列的第一行，按文字读出。
async fn text(world: &World, query: &str) -> Option<String> {
    let query = format!("SELECT ({query})::text");
    sqlx::query_scalar(AssertSqlSafe(query))
        .fetch_one(&world.pool)
        .await
        .unwrap()
}

/// 任务的状态、认领次数与说明。
async fn task(world: &World) -> (String, String, String) {
    let column = |name: &str| format!("SELECT {name} FROM subscriptionsearchtask WHERE id = 1");
    (
        text(world, &column("state")).await.unwrap(),
        text(world, &column("attempt_count")).await.unwrap(),
        text(world, &column("last_error")).await.unwrap_or_default(),
    )
}

async fn count(world: &World, table: &str) -> String {
    text(world, &format!("SELECT count(*) FROM {table}"))
        .await
        .unwrap()
}

/// 某类边界调用的次数。
fn calls(world: &World, kind: &str) -> usize {
    let calls = world.fakes.take();
    calls.iter().filter(|call| call[0] == kind).count()
}

/// 另一个进程接手后租约再次过期，由新启动的进程完成：全程只提交一次下载。
///
/// 自动搜索完成订阅后，订阅已不存在，任务照 Python 记为已停止；完成以订阅历史为准。
async fn recovers(world: &World, scenario: &Value, ended: &str) {
    let mut scenario = scenario.clone();
    scenario["during"] = Value::Null;
    scenario["submitting"] = json!([]);
    world.fakes.begin(&scenario);
    world.clock.advance(901);
    let process = world.process(&scenario);
    resume(world, &process).await;
    let (state, attempts, _) = task(world).await;
    assert_eq!((state.as_str(), attempts.as_str()), (ended, "3"));
    assert_eq!(world.downloads.used(), 1);
    assert_eq!(world.authorized.lock().unwrap().last(), Some(&true));
    assert_eq!(count(world, "subscribehistory").await, "1");
    assert_eq!(count(world, "searchsession").await, "0");
}

/// 四个进程（各有自己的执行准入）同时消费：任务只被认领、搜索、提交和完成一次。
#[tokio::test]
async fn a_task_is_executed_by_one_of_many_consumers() {
    let world = World::new("search_race").await;
    let scenario = world.scenario(COMPLETES);
    for _ in 0..5 {
        world.begin(&scenario).await;
        enqueue(&world, "manual").await;
        let processes: Vec<Process> = (0..4)
            .map(|_| {
                let mut process = world.process(&scenario);
                process.search.admission = ExecutionAdmission::default();
                process
            })
            .collect();
        tokio::join!(
            resume(&world, &processes[0]),
            resume(&world, &processes[1]),
            resume(&world, &processes[2]),
            resume(&world, &processes[3]),
        );
        let (state, attempts, _) = task(&world).await;
        assert_eq!((state.as_str(), attempts.as_str()), ("completed", "1"));
        assert_eq!(world.downloads.used(), 1);
        assert_eq!(calls(&world, "search"), 2, "每个站点只访问一次");
        assert_eq!(count(&world, "subscribehistory").await, "1");
    }
}

/// 请求站点期间租约过期并被接手：原执行者不提交、不写检查点、不收口，也不改订阅状态。
#[tokio::test]
async fn a_lost_lease_stops_the_search() {
    let world = World::new("search_lost").await;
    let captured = logs::capture();
    let mut scenario = world.scenario(COMPLETES);
    scenario["during"] = json!({"1:0": ["takeover"]});
    world.begin(&scenario).await;
    run_sql(&world.pool, "UPDATE subscribe SET state = 'N'").await;
    enqueue(&world, "new").await;
    let sessions = "SELECT string_agg(version || payload, ',') FROM searchsession";
    let process = world.process(&scenario);
    resume(&world, &process).await;
    let (state, attempts, _) = task(&world).await;
    assert_eq!((state.as_str(), attempts.as_str()), ("running", "2"));
    assert_eq!(world.downloads.used(), 0);
    assert_eq!(calls(&world, "search"), 1, "接手之后不再请求其他站点");
    // 找到的候选没有写进接手者的检查点
    let session = text(&world, sessions).await.unwrap_or_default();
    assert!(!session.contains("Night.Train"), "{session}");
    assert_eq!(
        text(&world, "SELECT state FROM subscribe").await.unwrap(),
        "N"
    );
    let lines = captured.take().to_string();
    assert!(lines.contains("已由其他执行者接手"), "{lines}");
    assert!(world.admission.try_acquire(1, "match", 1.0).is_some());

    recovers(&world, &scenario, "cancelled").await;
}

/// 候选已选好、尚未添加时租约过期并被接手：不添加，由接手之后的执行者提交一次。
#[tokio::test]
async fn a_lost_lease_refuses_the_download() {
    let world = World::new("search_lost_submit").await;
    let mut scenario = world.scenario(COMPLETES);
    scenario["submitting"] = json!(["takeover"]);
    world.begin(&scenario).await;
    enqueue(&world, "manual").await;
    let process = world.process(&scenario);
    resume(&world, &process).await;
    let (state, attempts, _) = task(&world).await;
    assert_eq!((state.as_str(), attempts.as_str()), ("running", "2"));
    assert_eq!(*world.authorized.lock().unwrap(), [false]);
    assert_eq!(world.downloads.used(), 0);
    assert_eq!(count(&world, "subscribehistory").await, "0");
    recovers(&world, &scenario, "completed").await;
}

/// 添加下载前订阅已取消、删除、暂停或改了条件时不添加；用户发起的搜索不受暂停影响。
#[tokio::test]
async fn the_subscription_is_checked_before_adding() {
    let world = World::new("search_authorize").await;
    let paused = "UPDATE subscribe SET state = 'S'";
    let cases = [
        ("automatic", "cancel", false),
        ("manual", "cancel", false),
        ("automatic", "DELETE FROM subscribe", false),
        ("manual", "DELETE FROM subscribe", false),
        ("automatic", paused, false),
        ("manual", paused, true),
        ("manual", "UPDATE subscribe SET include = '2160p'", false),
        ("manual", "UPDATE subscribe SET sites = '[2]'::json", false),
        ("manual", "UPDATE subscribe SET season = 2", false),
        ("automatic", "UPDATE subscribe SET vote = 9", true),
    ];
    for (source, action, allowed) in cases {
        let mut scenario = world.scenario(COMPLETES);
        scenario["submitting"] = json!([action]);
        world.begin(&scenario).await;
        enqueue(&world, source).await;
        let process = world.process(&scenario);
        resume(&world, &process).await;
        let at = format!("{source} {action}");
        assert_eq!(*world.authorized.lock().unwrap(), [allowed], "{at}");
        assert_eq!(world.downloads.used(), usize::from(allowed), "{at}");
        let history = count(&world, "subscribehistory").await;
        assert_eq!(history, if allowed { "1" } else { "0" }, "{at}");
        let (state, _, _) = task(&world).await;
        assert_ne!(state, "running", "{at}");
        assert!(
            world.admission.try_acquire(1, "match", 1.0).is_some(),
            "{at}"
        );
    }
}

/// 站点程序出错只让当前任务失败：执行权与站点租约都已归还，后面的订阅继续搜索。
#[tokio::test]
async fn a_crashing_site_fails_only_its_task() {
    let world = World::new("search_panic").await;
    let mut scenario = world.scenario("手动搜索多条");
    scenario["during"] = json!({"1:0": ["panic"]});
    world.begin(&scenario).await;
    let request = mp_subscribe_queue::queue::EnqueueRequest {
        subscription_ids: &[2, 1],
        source: "manual",
        priority: 100,
        ..Default::default()
    };
    world.queue().enqueue(&request).await.unwrap();
    let process = world.process(&scenario);
    resume(&world, &process).await;
    let states = "SELECT string_agg(state, ',' ORDER BY position) FROM subscriptionsearchtask";
    let states = text(&world, states).await.unwrap();
    assert!(states.starts_with("failed,"), "{states}");
    assert!(!states.contains("running"), "{states}");
    let searched = world.fakes.take();
    let searched = searched.iter().filter(|call| call[0] == "search");
    assert!(searched.count() > 0, "后面的订阅没有搜索");
    for id in [1, 2] {
        assert!(world.admission.try_acquire(id, "match", 1.0).is_some());
    }
}

/// 日志写进对应订阅的日志文件；日志、活动、任务说明与 Outbox 里都没有站点的密钥。
#[tokio::test]
async fn logs_belong_to_the_subscription_without_secrets() {
    let dir = std::env::temp_dir().join(format!("mp-search-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let world = World::new("search_logs").await;
    let handle = logs::files(&dir);
    // 其他用例共用同一个日志层，用它们不会用到的编号
    let own = |text: String| -> Value {
        let text = text.replace("VALUES (1, ", "VALUES (77, ");
        serde_json::from_str(&text).unwrap()
    };
    let mut scenario = own(world.scenario("一个站点失败").to_string());
    scenario["replies"]["1:0"]["error"] =
        json!("GET https://s1.example.org/torrents.php?passkey=secret-1 失败");
    world.begin(&scenario).await;
    let request = mp_subscribe_queue::queue::EnqueueRequest {
        subscription_ids: &[77],
        source: "manual",
        priority: 120,
        ..Default::default()
    };
    world.queue().enqueue(&request).await.unwrap();
    let process = world.process(&scenario);
    resume(&world, &process).await;
    assert_eq!(world.downloads.used(), 1);

    assert!(handle.flush(Duration::from_secs(5)));
    let log = std::fs::read_to_string(dir.join("subscriptions/77.log")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    for line in ["开始处理订阅搜索任务", "本轮搜索任务结束：completed"] {
        assert!(log.contains(line), "{log}");
    }
    assert!(
        !log.contains("secret-") && !log.contains("passkey"),
        "{log}"
    );
    for table in crate::world::TABLES {
        let rows = format!("SELECT string_agg(row_to_json(t)::text, ',') FROM {table} t");
        let rows = text(&world, &rows).await.unwrap_or_default();
        assert!(!rows.contains("secret-"), "{table}：{rows}");
    }
}
