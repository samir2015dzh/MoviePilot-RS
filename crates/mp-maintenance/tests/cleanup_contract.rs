//! 与 Python 版数据清理逐条对拍，并验证中断、重跑与并发。
//!
//! `contracts/maintenance/cleanup.json` 由 `scripts/export_maintenance_contract.py` 导出：同一批初始数据执行一次清理，
//! 比较报告、进度与 15 张表的剩余主键。需要 `MOVIEPILOT_TEST_PG_URL`，只用自建自删的一次性库。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::Path;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_maintenance::StopSignal;
use mp_maintenance::cleanup::{CleanupError, CleanupPolicy, DataCleanupService};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use support::TestDb;

fn contract() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/maintenance/cleanup.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约 JSON")
}

fn array(value: &Value) -> &[Value] {
    value.as_array().expect("数组")
}

fn text(value: &Value) -> &str {
    value.as_str().expect("文本")
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{sql}"));
}

async fn seed(pool: &PgPool, contract: &Value, name: &str) {
    let tables: Vec<&str> = array(&contract["tables"]).iter().map(text).collect();
    execute(
        pool,
        &format!("TRUNCATE {} RESTART IDENTITY CASCADE", tables.join(", ")),
    )
    .await;
    for statement in array(&contract["seeds"][name]) {
        execute(pool, text(statement)).await;
    }
}

async fn left(pool: &PgPool, contract: &Value) -> Value {
    let mut out = Map::new();
    for table in array(&contract["tables"]) {
        let ids: Vec<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT id FROM {} ORDER BY id",
            text(table)
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        out.insert(text(table).to_owned(), json!(ids));
    }
    Value::Object(out)
}

/// 配置经 `CleanupPolicy::from_settings` 读取，负数与总开关走真实的规范化。读取配置会建立配置目录，用完删除。
fn policy(enabled: bool, days: &Value) -> CleanupPolicy {
    static SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let config_dir = std::env::temp_dir().join(format!(
        "mp94-cleanup-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut vars = vec![
        ("CONFIG_DIR".to_owned(), config_dir.display().to_string()),
        ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ("DATA_CLEANUP_ENABLE".to_owned(), enabled.to_string()),
        // 基线没有订阅轮次的清理，另有测试。
        (
            "DATA_CLEANUP_SUBSCRIBE_ACTIVITY_EMPTY_DAYS".to_owned(),
            "0".to_owned(),
        ),
        (
            "DATA_CLEANUP_SUBSCRIBE_ACTIVITY_DAYS".to_owned(),
            "0".to_owned(),
        ),
    ];
    for (name, value) in days.as_object().unwrap() {
        let name = format!("DATA_CLEANUP_{}_DAYS", name.to_uppercase());
        vars.push((name, value.to_string()));
    }
    let settings =
        mp_config::Settings::load_with(mp_config::Environment::new(vars), Vec::new()).unwrap();
    let _ = std::fs::remove_dir_all(&config_dir);
    CleanupPolicy::from_settings(&settings)
}

fn instant(contract: &Value, now: &Value) -> (Timestamp, TimeZone) {
    let timezone = TimeZone::get(text(&contract["timezone"])).unwrap();
    let local: DateTime = text(now).parse().unwrap();
    let now = timezone.to_timestamp(local).unwrap();
    (now, timezone)
}

/// 数据库错误文本两边不同，只比较表名。
fn mask_errors(report: &mut Value) {
    if let Some(errors) = report.get_mut("errors").and_then(Value::as_array_mut) {
        for error in errors {
            *error = json!(text(error).split(": ").next().unwrap());
        }
        for table in report["tables"].as_object_mut().unwrap().values_mut() {
            if table.get("error").is_some() {
                table["error"] = json!("<error>");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_matches_python() {
    let contract = contract();
    let db = TestDb::create("cleanupct").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let scenarios = array(&contract["scenarios"]);
    assert!(scenarios.len() >= 25);
    for scenario in scenarios {
        let label = &scenario["name"];
        seed(&pool, &contract, text(&scenario["seed"])).await;
        let (now, timezone) = instant(&contract, &scenario["now"]);
        let service =
            DataCleanupService::with_timezone(pool.clone(), StopSignal::default(), timezone);
        let progress = Mutex::new(Vec::new());
        let record =
            |value: f64, text: &str| progress.lock().unwrap().push((value, text.to_owned()));
        let result = service
            .execute(
                &policy(scenario["enabled"] == true, &scenario["days"]),
                now,
                scenario["batch_size"].as_i64(),
                Some(&record),
            )
            .await;
        let (error, report) = match result {
            Ok(report) => (Value::Null, report),
            Err(CleanupError::OutOfRange(_)) => (json!("out_of_range"), Value::Null),
            Err(CleanupError::Partial {
                message,
                mut report,
            }) => {
                let errors: Vec<&str> = array(&report["errors"]).iter().map(text).collect();
                assert_eq!(message, errors.join("；"), "{label}");
                mask_errors(&mut report);
                (json!("partial"), report)
            }
            Err(error) => panic!("{label}：{error}"),
        };
        assert_eq!(error, scenario["error"], "{label}");
        assert_eq!(report, scenario["report"], "{label}");
        let progress = progress.into_inner().unwrap();
        let expected = array(&scenario["progress"]);
        assert_eq!(progress.len(), expected.len(), "{label}");
        for ((value, given), step) in progress.iter().zip(expected) {
            assert_eq!(given, text(&step[1]), "{label}");
            assert!((value - step[0].as_f64().unwrap()).abs() < 1e-9, "{label}");
        }
        assert_eq!(left(&pool, &contract).await, scenario["left"], "{label}");
        for statement in array(&scenario["after"]) {
            execute(&pool, text(statement)).await;
        }
    }
}

/// 停止信号在两批之间生效：已提交的批次保留，重跑得到与一次跑完相同的结果，再跑一次不再删除。
#[tokio::test(flavor = "multi_thread")]
async fn stopping_between_batches_is_safe_to_rerun() {
    let contract = contract();
    let db = TestDb::create("cleanupstop").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let scenario = array(&contract["scenarios"])
        .iter()
        .find(|s| s["name"] == "每批 1")
        .unwrap();
    let policy = policy(true, &scenario["days"]);
    let (now, timezone) = instant(&contract, &scenario["now"]);
    seed(&pool, &contract, "many").await;
    let before = left(&pool, &contract).await;

    let stop = StopSignal::default();
    let service = DataCleanupService::with_timezone(pool.clone(), stop.clone(), timezone.clone());
    let stopper = stop.clone();
    let progress = move |_: f64, text: &str| {
        if text.contains("正在清理数据表 downloadfiles") {
            stopper.stop();
        }
    };
    let result = service
        .execute(&policy, now, Some(1), Some(&progress))
        .await;
    assert_eq!(result, Err(CleanupError::Stopped));
    let halfway = left(&pool, &contract).await;
    assert_ne!(halfway, before);
    assert_eq!(halfway["downloadhistory"], json!([]), "已完成的项已提交");
    assert_eq!(
        halfway["downloadfiles"], before["downloadfiles"],
        "停止后不再删除"
    );
    assert_eq!(
        service.execute(&policy, now, Some(1), None).await,
        Err(CleanupError::Stopped)
    );
    assert_eq!(left(&pool, &contract).await, halfway);

    let service = DataCleanupService::with_timezone(pool.clone(), StopSignal::default(), timezone);
    service.execute(&policy, now, Some(1), None).await.unwrap();
    assert_eq!(left(&pool, &contract).await, scenario["left"]);
    let again = service.execute(&policy, now, Some(1), None).await.unwrap();
    assert_eq!(again["total_deleted"], json!(0));
}

/// 同一时间只有一次清理；一批等待行锁期间被改成不再过期的记录不会被删。
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_runs_and_refreshed_rows_are_protected() {
    let contract = contract();
    let db = TestDb::create("cleanuplock").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let scenario = &array(&contract["scenarios"])[0];
    let (now, timezone) = instant(&contract, &scenario["now"]);
    let policy = policy(true, &scenario["days"]);
    seed(&pool, &contract, "boundary").await;
    let service = Arc::new(DataCleanupService::with_timezone(
        pool.clone(),
        StopSignal::default(),
        timezone,
    ));

    // 另一个事务正在更新这些到期记录（重新失败、重新投递、重新排队）。
    let mut other = db.connect().await;
    for statement in [
        "BEGIN",
        "UPDATE downloadfailure SET next_retry_at = '2027-01-01 00:00:00' WHERE id = 1",
        "UPDATE outboxmessage SET status = 'pending' WHERE id = 4",
        "UPDATE subscriptionsearchtask SET state = 'queued' WHERE id = 5",
    ] {
        sqlx::raw_sql(statement).execute(&mut other).await.unwrap();
    }
    let run = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.execute(&policy, now, None, None).await }
    });
    // 等清理停在第一把行锁上。
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock'",
        )
        .fetch_one(&mut other)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        service.execute(&policy, now, None, None).await,
        Err(CleanupError::InProgress)
    );
    sqlx::raw_sql("COMMIT").execute(&mut other).await.unwrap();
    let report = run.await.unwrap().unwrap();
    assert_eq!(report["tables"]["downloadfailure"]["deleted"], json!(1));
    let left = left(&pool, &contract).await;
    for (table, id) in [
        ("downloadfailure", 1),
        ("outboxmessage", 4),
        ("subscriptionsearchtask", 5),
    ] {
        assert!(
            array(&left[table]).contains(&json!(id)),
            "{table} {id} 应保留"
        );
    }
}

/// 订阅轮次：空跑与其他已结束的各按自己的天数清理；没结束的、其他种类的、排队任务还要用的都保留。
#[tokio::test(flavor = "multi_thread")]
async fn finished_subscribe_rounds_are_reclaimed() {
    let db = TestDb::create("cleanuprounds").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    execute(
        &pool,
        "INSERT INTO subscribehistory (name, type, date, activity_key) \
         VALUES ('片名', '电影', '2026-12-30 00:00:00', 'k')",
    )
    .await;
    let rows = [
        (
            "old-empty",
            "search",
            "empty",
            Some("2026-12-10T00:00:00.123+00:00"),
        ),
        (
            "new-empty",
            "refresh",
            "empty",
            Some("2026-12-25T00:00:00+00:00"),
        ),
        (
            "old-failed",
            "refresh",
            "failed",
            Some("2026-09-01T00:00:00+00:00"),
        ),
        (
            "new-failed",
            "refresh",
            "failed",
            Some("2026-12-10T00:00:00+00:00"),
        ),
        ("running", "search", "running", None),
        (
            "queued",
            "search",
            "failed",
            Some("2026-09-01T00:00:00+00:00"),
        ),
        (
            "created",
            "lifecycle",
            "completed",
            Some("2026-01-01T00:00:00+00:00"),
        ),
    ];
    for (id, kind, status, finished) in rows {
        sqlx::query(
            "INSERT INTO subscribeactivity (event_id, activity_key, kind, source, status, \
             started_at, finished_at, counts, details, tracking) \
             VALUES ($1, 'k', $2, 'auto', $3, '2026-01-01T00:00:00+00:00', $4, '{}', '{}', '{}')",
        )
        .bind(id)
        .bind(kind)
        .bind(status)
        .bind(finished)
        .execute(&pool)
        .await
        .unwrap();
    }
    execute(
        &pool,
        "INSERT INTO subscriptionsearchtask (task_id, batch_id, subscription_id, source, priority, \
         position, state, phase, attempt_count, cancel_requested, created_at, updated_at) \
         VALUES ('queued', 'b', 1, 'manual', 1, 1, 'queued', 'queued', 0, 0, '2026', '2026')",
    )
    .await;
    let policy = CleanupPolicy {
        enabled: true,
        subscribe_activity_empty_days: 14,
        subscribe_activity_days: 90,
        ..CleanupPolicy::default()
    };
    let service =
        DataCleanupService::with_timezone(pool.clone(), StopSignal::default(), TimeZone::UTC);
    let now: Timestamp = "2026-12-31T00:00:00Z".parse().unwrap();
    let report = service.execute(&policy, now, Some(1), None).await.unwrap();
    assert_eq!(report["total_deleted"], json!(2), "{report}");
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT event_id FROM subscribeactivity ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let expected = ["new-empty", "new-failed", "running", "queued", "created"];
    assert_eq!(kept, expected);
}
