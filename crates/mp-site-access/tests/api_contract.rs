//! 工单 #64、#65 的 API 型专站爬虫契约回放。
//!
//! `contracts/site_api/<名称>.json` 由 `scripts/export_site_api_contract.py` 在 Python 版上导出，站点、凭据与响应都是合成的。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
mod support;

use std::path::PathBuf;
use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_site::throttle::RequestRateLimiter;
use mp_site_access::SiteAccess;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::{
    Diff, FakeHttp, FakeSites, FakeSleep, access, mask_time, search, settings, statistics,
};

/// Python 内部异常文本的占位；Rust 侧给出自己的说明，只核对结论。
const INTERNAL: &str = "<内部异常>";

async fn replay(diff: &mut Diff, pool: &PgPool, contract: &Value, name: &str, scenario: &Value) {
    let label = format!("{name}/{}", scenario["name"].as_str().unwrap());
    sqlx::query("TRUNCATE sitestatistic RESTART IDENTITY")
        .execute(pool)
        .await
        .unwrap();
    let http = Arc::new(FakeHttp::default());
    if let Some(replies) = scenario["replies"].as_array() {
        http.replies.lock().unwrap().clone_from(replies);
    }
    let sleeps = Arc::new(FakeSleep::default());
    let mut deps = access(
        pool.clone(),
        Arc::clone(&http),
        Arc::<FakeSites>::default(),
        Arc::new(RequestRateLimiter::default()),
        settings(contract),
    )
    .into_deps();
    deps.tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
    deps.sleeper = Arc::<FakeSleep>::clone(&sleeps);
    let access = SiteAccess::new(deps);
    let site = &scenario["site"];
    let calls = scenario["calls"].as_array().unwrap();
    for (index, (call, want)) in calls
        .iter()
        .zip(scenario["results"].as_array().unwrap())
        .enumerate()
    {
        let attempt = |result: Result<Value, String>| match result {
            Ok(value) => json!({"value": value}),
            Err(message) => json!({"error": mask_time(&message)}),
        };
        let mut got = match scenario["kind"].as_str().unwrap() {
            "search" => search(&access, site, call).await,
            "connection" => attempt(access.test_adapter(site).await.map(|r| {
                r.map_or(Value::Null, |(ok, message)| {
                    json!([ok, mask_time(&message)])
                })
            })),
            "download" => attempt(
                access
                    .parse_torrent_download_response(
                        call["params"].as_object().unwrap(),
                        call["status"].as_u64().map(|s| u16::try_from(s).unwrap()),
                        &call["payload"],
                        None,
                    )
                    .map(Value::from),
            ),
            "restore" => attempt(Ok(access
                .restore_search_torrent(site, call.as_object().unwrap(), false)
                .map_or(Value::Null, |t: Map<String, Value>| t["enclosure"].clone()))),
            "page_size" => json!(access.search_page_size(site, call["keyword"].as_str())),
            kind => panic!("未知场景 {kind}"),
        };
        if want["error"] == INTERNAL && got["error"].is_string() {
            got["error"] = INTERNAL.into();
        }
        diff.eq(&format!("{label}#{index} 结果"), want, &got);
    }
    let requests = Value::Array(http.requests.lock().unwrap().clone());
    diff.eq(&format!("{label} 请求"), &scenario["requests"], &requests);
    let sleeps = json!(*sleeps.0.lock().unwrap());
    diff.eq(&format!("{label} 休眠"), &scenario["sleeps"], &sleeps);
    let stats = statistics(pool).await;
    diff.eq(&format!("{label} 统计"), &scenario["statistics"], &stats);
}

#[tokio::test]
async fn spiders_match_python_contract() {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site_api");
    let db = db::TestDb::create("site_api").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut diff = Diff::default();
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    for path in files {
        let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
        if name == "time" {
            continue;
        }
        let contract: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for scenario in contract["scenarios"].as_array().unwrap() {
            replay(&mut diff, &pool, &contract, &name, scenario).await;
        }
    }
    pool.close().await;
    diff.finish();
}
