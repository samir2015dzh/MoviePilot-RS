//! 工单 #66 的 `CookieCloud` 契约回放。
//!
//! `contracts/cookiecloud/units.json` 与 `sync.json` 由 `scripts/export_cookiecloud_contract.py` 在 Python 版上导出，
//! 用户 KEY、密码、Cookie 与站点定义都是合成的。同步场景需要环境变量 `MOVIEPILOT_TEST_PG_URL`
//! （见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;
#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fakes::{FakeHttp, FakeSites, access, settings, statistics};
use mp_cookiecloud::client::download;
use mp_cookiecloud::{CookieCloudSettings, CookieCloudSync, MessageLevel, SyncHost, crypto};
use mp_site::throttle::RequestRateLimiter;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/cookiecloud")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 逐项比较并汇总差异。
#[derive(Default)]
struct Diff(Vec<String>);

impl Diff {
    fn eq(&mut self, label: &str, want: &Value, got: &Value) {
        if want != got {
            self.0.push(format!("{label}\n  期望 {want}\n  实际 {got}"));
        }
    }
    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} 处与 Python 契约不一致：\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

/// 临时数据目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("mp-cookiecloud-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(values: &Value, dir: &TempDir) -> CookieCloudSettings {
    let text = |key: &str| values[key].as_str().map(str::to_owned);
    CookieCloudSettings {
        host: text("COOKIECLOUD_HOST").unwrap_or_default(),
        key: text("COOKIECLOUD_KEY"),
        password: text("COOKIECLOUD_PASSWORD"),
        enable_local: values["COOKIECLOUD_ENABLE_LOCAL"] == true,
        cookie_path: dir.0.clone(),
        blacklist: text("COOKIECLOUD_BLACKLIST"),
    }
}

/// 契约记录的异常只比较文案：Rust 版没有异常类型。
fn failure(message: &str, want: &Value) -> Value {
    json!({"error": want["error"], "message": message})
}

#[test]
fn decrypt_matches_python_contract() {
    let contract = contract("units");
    let mut diff = Diff::default();
    for case in contract["decrypt"].as_array().unwrap() {
        let want = &case["result"];
        let got = match crypto::decrypt(
            case["encrypted"].as_str().unwrap(),
            case["passphrase"].as_str().unwrap().as_bytes(),
        ) {
            Ok(plain) => {
                json!({"value": plain.iter().fold(String::new(), |out, b| out + &format!("{b:02x}"))})
            }
            Err(message) => failure(&message, want),
        };
        diff.eq(case["name"].as_str().unwrap(), want, &got);
    }
    diff.finish();
}

#[tokio::test]
async fn download_matches_python_contract() {
    let contract = contract("units");
    let mut diff = Diff::default();
    for case in contract["downloads"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = TempDir::new("download");
        for (file, text) in case["files"].as_object().unwrap() {
            std::fs::write(dir.0.join(file), text.as_str().unwrap()).unwrap();
        }
        let http = FakeHttp::default();
        *http.replies.lock().unwrap() = case["replies"].as_array().unwrap().clone();
        let want = &case["result"];
        let got = match download(&config(&case["config"], &dir), &http).await {
            Ok(result) => json!({"cookies": result.cookies, "message": result.message}),
            Err(message) => failure(&message, want),
        };
        diff.eq(name, want, &got);
        diff.eq(
            &format!("{name}：请求"),
            &case["requests"],
            &Value::Array(http.requests.lock().unwrap().clone()),
        );
    }
    diff.finish();
}

/// 记录同步过程的宿主。
struct Recorder {
    stop_after: Option<u64>,
    checks: Mutex<u64>,
    progress: Mutex<Vec<Value>>,
    messages: Mutex<Vec<Value>>,
    events: Mutex<Vec<Value>>,
    rss: Mutex<Vec<Value>>,
}

impl Recorder {
    fn new(stop_after: Option<u64>) -> Self {
        Self {
            stop_after,
            checks: Mutex::default(),
            progress: Mutex::default(),
            messages: Mutex::default(),
            events: Mutex::default(),
            rss: Mutex::default(),
        }
    }
}

impl SyncHost for Recorder {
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
    fn site_updated(&self, domain: &str) {
        self.events
            .lock()
            .unwrap()
            .push(json!({"event": "site.updated", "data": {"domain": domain}}));
    }
    fn message(&self, title: &str, text: &str, level: MessageLevel) {
        self.messages.lock().unwrap().push(
            json!({"message": text, "title": title, "role": "system", "level": level.as_str()}),
        );
    }
    fn ensure_site_rss<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, ()> {
        self.rss.lock().unwrap().push(json!(domain));
        Box::pin(async {})
    }
}

/// 站点表各行的文本形式；修改时间是当前时间，与 Python 一样写成占位。
async fn sites(pool: &PgPool, seeded: bool) -> Value {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'site' ORDER BY ordinal_position",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let select: Vec<String> = names.iter().map(|n| format!("\"{n}\"::text")).collect();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM site ORDER BY id",
        select.join(", ")
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let mut value: Option<String> = row.try_get(i).unwrap();
                    if name == "lst_mod_date" && (index > 0 || !seeded) {
                        assert_eq!(value.as_deref().map(str::len), Some(19), "修改时间格式");
                        value = Some("<import-time>".to_owned());
                    }
                    (name.clone(), json!(value))
                })
                .collect::<Map<String, Value>>()
        })
        .map(Value::Object)
        .collect()
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn sync_matches_python_contract() {
    let contract = contract("sync");
    let database = db::TestDb::create("cookiecloud").await;
    let pool = database.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("sync");
    let mut diff = Diff::default();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        execute(&pool, "TRUNCATE site, sitestatistic RESTART IDENTITY").await;
        let seed = scenario["seed"].as_array().unwrap();
        for statement in seed {
            execute(&pool, statement.as_str().unwrap()).await;
        }
        let http = Arc::new(FakeHttp::default());
        *http.replies.lock().unwrap() = scenario["replies"].as_array().unwrap().clone();
        let resources = Arc::new(FakeSites::default());
        *resources.indexers.lock().unwrap() = scenario["indexers"].as_object().unwrap().clone();
        let mut site_settings = settings(&contract);
        site_settings.proxy = scenario["config"]["PROXY_HOST"].as_str().map(str::to_owned);
        let sync = {
            let config = config(&scenario["config"], &dir);
            CookieCloudSync::new(
                Arc::new(access(
                    pool.clone(),
                    Arc::clone(&http),
                    resources,
                    Arc::new(RequestRateLimiter::default()),
                    site_settings,
                )),
                Arc::new(move || config.clone()),
            )
        };
        let host = Recorder::new(scenario["stop_after"].as_u64());
        let want = &scenario["result"];
        let got = match sync.sync(scenario["manual"] == true, &host).await {
            Ok((ok, message)) => json!({"value": [ok, message]}),
            Err(message) => failure(&message, want),
        };
        diff.eq(name, want, &got);
        for (key, got) in [
            ("progress", &host.progress),
            ("messages", &host.messages),
            ("events", &host.events),
            ("rss", &host.rss),
            ("requests", &http.requests),
        ] {
            let got = Value::Array(got.lock().unwrap().clone());
            diff.eq(&format!("{name}：{key}"), &scenario[key], &got);
        }
        let got = sites(&pool, !seed.is_empty()).await;
        diff.eq(&format!("{name}：站点表"), &scenario["sites"], &got);
        let got = statistics(&pool).await;
        diff.eq(&format!("{name}：访问统计"), &scenario["statistics"], &got);
    }
    diff.finish();
}

/// 只用 API Key 检测的站点连通时，Cookie 变了仍要更新；只是顺序或空白不同则不动。
#[tokio::test]
async fn api_key_sites_still_receive_new_cookies() {
    let contract = contract("sync");
    let scenarios = contract["scenarios"].as_array().unwrap();
    let scenario = scenarios
        .iter()
        .find(|s| s["name"] == "已有站点连通")
        .unwrap();
    let database = db::TestDb::create("cookiecloud_apikey").await;
    let pool = database.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let dir = TempDir::new("apikey");
    for statement in scenario["seed"].as_array().unwrap() {
        execute(&pool, statement.as_str().unwrap()).await;
    }
    execute(&pool, "UPDATE site SET apikey = 'synthetic-key'").await;
    let mut indexers = scenario["indexers"].as_object().unwrap().clone();
    indexers["example.org"]["parser"] = "SunnyPT".into();
    let profile =
        json!({"status": 200, "headers": {}, "body": r#"{"code": 0, "data": {"id": 1}}"#});
    let mut updated = Vec::new();
    for round in 0..3 {
        if round == 2 {
            execute(&pool, "UPDATE site SET cookie = ' ' || cookie || ' ; '").await;
        }
        let http = Arc::new(FakeHttp::default());
        *http.replies.lock().unwrap() = vec![scenario["replies"][0].clone(), profile.clone()];
        let resources = Arc::new(FakeSites::default());
        resources.indexers.lock().unwrap().clone_from(&indexers);
        let config = config(&scenario["config"], &dir);
        let access = access(
            pool.clone(),
            http,
            resources,
            Arc::new(RequestRateLimiter::default()),
            settings(&contract),
        );
        let sync = CookieCloudSync::new(Arc::new(access), Arc::new(move || config.clone()));
        let (ok, message) = sync.sync(true, &Recorder::new(None)).await.unwrap();
        assert!(ok, "{message}");
        updated.push(message);
    }
    let unchanged = "更新了0个站点，新增了0个站点";
    assert_eq!(
        updated,
        ["更新了1个站点，新增了0个站点", unchanged, unchanged]
    );
}
