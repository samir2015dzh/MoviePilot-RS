//! 仓储契约逐步对拍：在真实 `PostgreSQL` 上回放 `contracts/subscribe_execution/repository.json`，
//! 每一步比较返回值与四张表的全部列。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

mod common;
mod world;

use std::collections::HashMap;

use common::{Mask, TABLES, contract, reset, tables};
use jiff::Timestamp;
use mp_subscribe_queue::QueueError;
use serde_json::{Value, json};
use test_db::TestDb;
use world::{World, resolve};

#[tokio::test]
async fn repository_matches_python_step_by_step() {
    let contract = contract("repository.json");
    let db = TestDb::create("exec_contract").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let start: Timestamp = contract["start"].as_str().unwrap().parse().unwrap();
    let mut failures = Vec::new();
    let mut steps = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        reset(&pool, &[]).await;
        let mut world = World::new(&pool, start);
        let mut saved = HashMap::new();
        let mut mask = Mask::default();
        let mut expected: HashMap<&str, Value> =
            TABLES.iter().map(|table| (*table, json!([]))).collect();
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let op = step["op"].as_str().unwrap();
            let raw = step["args"].as_object().unwrap();
            let args = raw
                .iter()
                .map(|(key, value)| (key.clone(), resolve(value, &saved)))
                .collect();
            let result = match world.run(op, &args).await {
                Ok(value) => value,
                Err(error @ QueueError::Outcome(_)) => {
                    json!({"error": "ValueError", "message": error.to_string()})
                }
                Err(error) => panic!("{name}#{index} {op}：{error}"),
            };
            if let Some(key) = raw.get("save") {
                saved.insert(key.as_str().unwrap().to_owned(), result.clone());
            }
            let current = tables(&pool).await;
            mask.learn(&current);
            for table in TABLES {
                if let Some(rows) = step["changed"].get(table) {
                    expected.insert(table, rows.clone());
                }
                assert_eq!(current[table]["columns"], contract["columns"][table]);
                let rows = mask.apply(&current[table]["rows"]);
                if rows != expected[table] {
                    failures.push(format!(
                        "{name}#{index} {op} {raw:?} 表 {table}\n  期望 {}\n  实际 {rows}",
                        expected[table]
                    ));
                }
            }
            let result = mask.apply(&result);
            if result != step["result"] {
                failures.push(format!(
                    "{name}#{index} {op} {raw:?}\n  期望 {}\n  实际 {result}",
                    step["result"]
                ));
            }
            steps += 1;
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}
