//! 工单 #68 的站点用户数据契约回放。
//!
//! `contracts/site_userdata/<名称>.json` 由 `scripts/export_site_userdata_contract.py` 在 Python 版上导出，站点、凭据与
//! 页面都是合成的。需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。
//! `MP_USERDATA_ONLY=<名称>` 只回放一份契约。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
mod support;

use std::path::PathBuf;
use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_site::throttle::RequestRateLimiter;
use mp_site_access::{AccessSettings, SiteAccess};
use serde_json::{Value, json};
use sqlx::PgPool;
use support::{Diff, FakeHttp, FakeSites, FakeSleep, access, mask_time, settings};

/// Python 内部异常文本的占位；Rust 侧给出自己的说明，只核对结论。
const INTERNAL: &str = "<内部异常>";

async fn replay(diff: &mut Diff, pool: &PgPool, contract: &Value, name: &str, scenario: &Value) {
    let label = format!("{name}/{}", scenario["name"].as_str().unwrap());
    let http = Arc::new(FakeHttp::default());
    http.routes
        .lock()
        .unwrap()
        .clone_from(scenario["routes"].as_object().unwrap());
    let sleeps = Arc::new(FakeSleep::default());
    let mut deps = access(
        pool.clone(),
        Arc::clone(&http),
        Arc::<FakeSites>::default(),
        Arc::new(RequestRateLimiter::default()),
        AccessSettings {
            site_message: scenario["messages"] == true,
            ..settings(contract)
        },
    )
    .into_deps();
    deps.tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
    deps.sleeper = Arc::<FakeSleep>::clone(&sleeps);
    let access = SiteAccess::new(deps);
    let want = &scenario["result"];
    let mut got = access
        .refresh_userdata(&scenario["site"])
        .await
        .map_or(Value::Null, Value::Object);
    if label.ends_with("_http_429") && got.is_null() {
        // 原版把限流当作空页面继续请求，可能留下只读到一部分的数据；本仓整次放弃并暂停访问。
        let sent = http.requests.lock().unwrap().len();
        assert!(
            sent <= scenario["requests"].as_array().unwrap().len(),
            "{label}"
        );
        return;
    }
    if want["error"] == true {
        // Python 抛出异常，模块分发器记录后返回空结果
        diff.eq(&format!("{label} 结果"), &Value::Null, &got);
    } else {
        if got.is_object() {
            got["updated_day"] = "<当天>".into();
        }
        if let Some(message) = got["err_msg"].as_str().map(mask_time) {
            got["err_msg"] = if want["err_msg"] == INTERNAL {
                INTERNAL.into()
            } else {
                message.into()
            };
        }
        if let (Some(want), Some(fields)) = (want.as_object(), got.as_object()) {
            for (field, value) in want {
                diff.eq(&format!("{label} {field}"), value, &fields[field]);
            }
        } else {
            diff.eq(&format!("{label} 结果"), want, &got);
        }
    }
    let requests = http.requests.lock().unwrap().clone();
    let wanted = scenario["requests"].as_array().unwrap();
    for index in 0..wanted.len().max(requests.len()) {
        diff.eq(
            &format!("{label} 请求 #{index}"),
            wanted.get(index).unwrap_or(&Value::Null),
            requests.get(index).unwrap_or(&Value::Null),
        );
    }
    let sleeps = json!(*sleeps.0.lock().unwrap());
    diff.eq(&format!("{label} 休眠"), &scenario["sleeps"], &sleeps);
}

#[tokio::test]
async fn parsers_match_python_contract() {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site_userdata");
    let db = db::TestDb::create("site_userdata").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut diff = Diff::default();
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    let only = std::env::var("MP_USERDATA_ONLY").ok();
    for path in files {
        let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
        if only.as_ref().is_some_and(|only| *only != name) {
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
