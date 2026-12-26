//! 工单 #68 的站点数据刷新链契约回放。
//!
//! `contracts/site_data/flows.json` 由 `scripts/export_site_data_contract.py` 在 Python 版上导出，站点、凭据与页面都是
//! 合成的。需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jiff::tz::TimeZone;
use mp_site::throttle::RequestRateLimiter;
use mp_site_access::site_data::SITE_MESSAGE_TYPE;
use mp_site_access::{
    AccessSettings, RefreshHost, SiteAccess, SiteData, SiteMessage, SiteNotifier,
};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::{Diff, FakeHttp, FakeSites, access, settings};

/// 记录事件、通知与进度。
#[derive(Default)]
struct Recorder {
    stop_after: Option<u64>,
    checks: Mutex<u64>,
    progress: Mutex<Vec<Value>>,
    messages: Mutex<Vec<Value>>,
    events: Mutex<Vec<Value>>,
}

impl SiteNotifier for Recorder {
    fn site_refreshed(&self, site_id: Value) {
        self.events
            .lock()
            .unwrap()
            .push(json!({"event": "site.refreshed", "data": {"site_id": site_id}}));
    }
    fn post_message(&self, message: SiteMessage) -> BoxFuture<'_, ()> {
        self.messages.lock().unwrap().push(json!({
            "type": SITE_MESSAGE_TYPE, "title": message.title, "text": message.text,
            "link": message.link, "source": message.source,
        }));
        Box::pin(async {})
    }
}

impl RefreshHost for Recorder {
    fn stopped(&self) -> bool {
        let mut checks = self.checks.lock().unwrap();
        *checks += 1;
        self.stop_after.is_some_and(|limit| *checks > limit)
    }
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.progress
            .lock()
            .unwrap()
            .push(json!({"value": value, "text": text, "data": data}));
    }
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// 一张表各行的文本形式；当天写入的日期与时间写成占位。
async fn table(pool: &PgPool, name: &str) -> Value {
    let columns: Vec<String> = db::contract_columns(pool, name).await;
    let select: Vec<String> = columns.iter().map(|c| format!("\"{c}\"::text")).collect();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM {name} ORDER BY id",
        select.join(", ")
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|row| {
            let mut out: Map<String, Value> = columns
                .iter()
                .enumerate()
                .map(|(i, column)| {
                    (
                        column.clone(),
                        json!(row.try_get::<Option<String>, _>(i).unwrap()),
                    )
                })
                .collect();
            if out
                .get("updated_day")
                .is_some_and(|day| *day != "2026-12-01")
            {
                let length = |key: &str| out[key].as_str().map(str::len);
                assert_eq!(
                    (length("updated_day"), length("updated_time")),
                    (Some(10), Some(8))
                );
                out["updated_day"] = "<当天>".into();
                out["updated_time"] = "<时间>".into();
            }
            Value::Object(out)
        })
        .collect()
}

fn masked(mut data: Map<String, Value>) -> Value {
    data["updated_day"] = "<当天>".into();
    Value::Object(data)
}

async fn run(data: &SiteData, host: &Recorder, scenario: &Value) -> Result<Value, String> {
    let event = &scenario["event"];
    match scenario["kind"].as_str().unwrap() {
        "refresh" => {
            let data = data.refresh(&scenario["site"]).await?;
            return Ok(data.map_or(Value::Null, masked));
        }
        "all" => {
            let Some(results) = data.refresh_all(host).await? else {
                return Ok(Value::Null);
            };
            let results = results.into_iter().map(|(name, data)| match data {
                Value::Object(data) => (name, masked(data)),
                other => (name, other),
            });
            return Ok(Value::Object(results.collect()));
        }
        "userdata" => data.on_updated_refresh(event).await?,
        "icon" => data.on_updated_icon(event).await?,
        _ => data.on_updated_clear(event).await?,
    }
    Ok(Value::Null)
}

#[tokio::test]
async fn site_data_matches_python_contract() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/site_data")
        .join("flows.json");
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let database = db::TestDb::create("site_data").await;
    let pool = database.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut diff = Diff::default();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        execute(
            &pool,
            "TRUNCATE site, sitestatistic, siteuserdata, siteicon, message, systemconfig \
             RESTART IDENTITY",
        )
        .await;
        for statement in scenario["seed"].as_array().unwrap() {
            execute(&pool, statement.as_str().unwrap()).await;
        }
        for key in scenario["configs"].as_array().into_iter().flatten() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, '1')")
                .bind(key.as_str().unwrap())
                .execute(&pool)
                .await
                .unwrap();
        }
        let http = Arc::new(FakeHttp::default());
        http.routes
            .lock()
            .unwrap()
            .clone_from(scenario["routes"].as_object().unwrap());
        let sites = Arc::new(FakeSites::default());
        let indexers = scenario["indexers"].as_object().unwrap().clone();
        *sites.list.lock().unwrap() = indexers.values().cloned().collect();
        *sites.indexers.lock().unwrap() = indexers;
        let mut deps = access(
            pool.clone(),
            Arc::clone(&http),
            sites,
            Arc::new(RequestRateLimiter::default()),
            AccessSettings {
                site_message: scenario["site_message"] != false,
                ..settings(&contract)
            },
        )
        .into_deps();
        deps.tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
        let host = Arc::new(Recorder {
            stop_after: scenario["stop_after"].as_u64(),
            ..Recorder::default()
        });
        let data = SiteData::new(
            Arc::new(SiteAccess::new(deps)),
            Arc::clone(&host) as Arc<dyn SiteNotifier>,
        );
        let want = &scenario["result"];
        match run(&data, &host, scenario).await {
            Ok(got) => diff.eq(name, want, &json!({"value": got})),
            // 异常只核对是否失败，文案是 Rust 自己的说明
            Err(error) => assert!(want["error"].is_string(), "{name}：意外失败：{error}"),
        }
        for (key, got) in [
            ("progress", &host.progress),
            ("messages", &host.messages),
            ("events", &host.events),
            ("requests", &http.requests),
        ] {
            let got = Value::Array(got.lock().unwrap().clone());
            diff.eq(&format!("{name}：{key}"), &scenario[key], &got);
        }
        for (key, name_) in [("userdata", "siteuserdata"), ("icons", "siteicon")] {
            let got = table(&pool, name_).await;
            diff.eq(&format!("{name}：{key}"), &scenario[key], &got);
        }
        let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM systemconfig ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        diff.eq(
            &format!("{name}：配置"),
            &scenario["remaining"],
            &json!(keys),
        );
    }
    diff.finish();
}

/// 站点只给出未读数时，数量没变就不重复通知；中间失败的刷新不算。
#[tokio::test]
async fn unchanged_unread_count_is_reported_once() {
    let database = db::TestDb::create("site_data_unread").await;
    let pool = database.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let contract: Value = {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site_data/flows.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let scenario = contract["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "refresh：未读消息：只有数量")
        .unwrap();
    let routes = scenario["routes"].as_object().unwrap();
    let http = Arc::new(FakeHttp::default());
    let host = Arc::new(Recorder::default());
    let sites = Arc::new(FakeSites::default());
    *sites.indexers.lock().unwrap() = scenario["indexers"].as_object().unwrap().clone();
    let access = access(
        pool.clone(),
        Arc::clone(&http),
        sites,
        Arc::new(RequestRateLimiter::default()),
        AccessSettings {
            site_message: scenario["site_message"] != false,
            ..settings(&contract)
        },
    );
    let data = SiteData::new(Arc::new(access), Arc::clone(&host) as Arc<dyn SiteNotifier>);
    let changed: Map<String, Value> =
        serde_json::from_str(&json!(routes).to_string().replace(": 5", ": 6")).unwrap();
    assert_ne!(&changed, routes, "页面里有未读数");
    for (pages, notified) in [(routes, 1), (routes, 1), (&changed, 2), (&changed, 2)] {
        http.routes.lock().unwrap().clone_from(pages);
        data.refresh(&scenario["site"]).await.unwrap();
        assert_eq!(host.messages.lock().unwrap().len(), notified);
        execute(
            &pool,
            "INSERT INTO siteuserdata (domain, name, message_unread, err_msg, updated_day, \
             updated_time) SELECT domain, name, 0, '失败', updated_day, '23:59:59' \
             FROM siteuserdata WHERE err_msg = '' LIMIT 1",
        )
        .await;
    }
}
