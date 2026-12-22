//! 旧下载记录的订阅识别词反查（工单 #80）：回放 `contracts/subscribe_completion/completion.json` 的 `words` 场景，由
//! Python 真实的 `_get_subscribe_custom_words` 导出。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use common::fresh_db;
use mp_history::download_history::DownloadHistoryRow;
use mp_transfer_flow::meta::subscribe_custom_words;
use serde_json::{Value, json};

#[tokio::test]
async fn words_match_python_contract() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_completion/completion.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let scenarios = doc["scenarios"].as_array().unwrap();
    let scenario = scenarios.iter().find(|s| s["name"] == "words").unwrap();
    let (_db, pool) = fresh_db("t80_words").await;
    let mut conn = pool.acquire().await.unwrap();
    for statement in scenario["seed"].as_array().unwrap() {
        let statement = sqlx::AssertSqlSafe(statement.as_str().unwrap().to_owned());
        sqlx::query(statement).execute(&mut *conn).await.unwrap();
    }
    let history = |args: &Value| DownloadHistoryRow {
        custom_words: args["words"].as_str().map(str::to_owned),
        note: Some(args["note"].clone()).filter(|note| !note.is_null()),
        ..DownloadHistoryRow::default()
    };
    let steps = scenario["steps"].as_array().unwrap();
    for step in steps {
        let row = history(&step["args"]);
        let words = subscribe_custom_words(&mut conn, Some(&row)).await.unwrap();
        assert_eq!(json!(words), step["outcome"]["result"], "{}", step["args"]);
    }
    assert_eq!(subscribe_custom_words(&mut conn, None).await.unwrap(), None);

    // 查询失败不能当作没有识别词；有快照的记录不受影响
    sqlx::query("ALTER TABLE subscribe RENAME TO subscribe_away")
        .execute(&mut *conn)
        .await
        .unwrap();
    let row = history(&steps[0]["args"]);
    assert!(subscribe_custom_words(&mut conn, Some(&row)).await.is_err());
    let row = history(&steps.last().unwrap()["args"]);
    let words = subscribe_custom_words(&mut conn, Some(&row)).await.unwrap();
    assert_eq!(json!(words), steps.last().unwrap()["outcome"]["result"]);
}
