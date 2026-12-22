//! 工单 #94 的数据库备份接口契约回放（4 个接口）与缓存清理。
//!
//! `contracts/maintenance/api.json` 由 `scripts/export_maintenance_contract.py` 在 Python 版上导出。两边都用真实的 `pg_dump`、
//! `pg_restore`；逐步比较状态码、响应体、条数响应头与备份目录里剩下的文件。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）与同主版本或更高的 PostgreSQL 客户端。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_auth::token::{create_access_token, unix_now};
use mp_config::{Environment, SettingValues, Settings};
use mp_meta::{MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};
use support::{TestDb, admin_options};
use tower::ServiceExt;

const BACKUPS: &str = "/api/v1/system/database/backups";
/// 合成口令：测试库信任登录，不校验它，但任何响应里都不能出现。
const PASSWORD: &str = "synthetic-Pa55:w/rd";

struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    _db: TestDb,
    sandbox: Sandbox,
    service: Arc<AuthService>,
}

struct Reply {
    status: u16,
    headers: Map<String, Value>,
    body: Value,
    text: String,
}

impl Harness {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO \"user\" (id, name, account_type, hashed_password, is_active, is_superuser, is_otp, \
             permissions, notification_identity) OVERRIDING SYSTEM VALUE \
             VALUES (1, 'admin', 'local', '', true, true, false, '{}', 'admin'), \
                    (2, 'user', 'local', '', true, false, false, '{}', 'user')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let sandbox =
            std::env::temp_dir().join(format!("mp94-http-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sandbox);
        std::fs::create_dir_all(&sandbox).unwrap();
        let sandbox = Sandbox(sandbox);
        let env = Environment::new([(
            "CONFIG_DIR".to_owned(),
            sandbox.0.join("config").display().to_string(),
        )]);
        let options = admin_options();
        let mut values = SettingValues::defaults(&env);
        values.db_postgresql_host = options.get_socket().map_or_else(
            || options.get_host().to_owned(),
            |socket| socket.display().to_string(),
        );
        values.db_postgresql_port = options.get_port().to_string();
        options
            .get_username()
            .clone_into(&mut values.db_postgresql_username);
        db.name().clone_into(&mut values.db_postgresql_database);
        PASSWORD.clone_into(&mut values.db_postgresql_password);
        values.config_dir = Some(sandbox.0.join("config").display().to_string());
        values.db_backup_path = Some(sandbox.0.join("backup").display().to_string());
        let settings = Settings::from_values(env, values);
        let service = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
        Self {
            _db: db,
            sandbox,
            service,
        }
    }

    fn root(&self) -> PathBuf {
        self.sandbox.0.join("backup")
    }

    fn state(&self) -> AppState {
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state
    }

    fn set(&self, change: impl FnOnce(&mut SettingValues)) {
        let mut current = self.service.settings_handle().write().unwrap();
        let mut values = current.values().clone();
        change(&mut values);
        *current = Settings::from_values(current.environment().clone(), values);
    }

    fn token(&self, id: i64, name: &str) -> String {
        let user = UserRecord {
            id,
            name: name.into(),
            hashed_password: Some(String::new()),
            notification_identity: name.into(),
            is_superuser: id == 1,
            ..UserRecord::default()
        };
        let claims = self.service.token_claims(&user, 1);
        create_access_token(&self.service.token_config(), &claims, unix_now()).unwrap()
    }

    fn request(&self, method: &str, path: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .header(
                "Authorization",
                format!("Bearer {}", self.token(1, "admin")),
            )
            .body(Body::empty())
            .unwrap()
    }

    /// 管理员请求；响应里不能出现口令、宿主目录与工具名。
    async fn send(&self, app: &Router, method: &str, path: &str) -> Reply {
        let reply = send(app, self.request(method, path)).await;
        for secret in [PASSWORD, &self.sandbox.0.display().to_string(), "pg_dump"] {
            assert!(
                !reply.text.contains(secret),
                "{method} {path}: {}",
                reply.text
            );
        }
        reply
    }
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-"))
        .map(|(name, value)| (name.to_string(), json!(value.to_str().unwrap())))
        .collect();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    Reply {
        status,
        headers,
        body: serde_json::from_str(&text).unwrap_or(Value::Null),
        text,
    }
}

fn names(root: &Path) -> Option<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .ok()?
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    Some(names)
}

/// 本次新建的备份换成与契约相同的占位符。
struct Mask(Vec<String>);

impl Mask {
    fn name(&self, name: &str) -> Option<String> {
        let index = self.0.iter().position(|created| created == name)?;
        Some(format!("<created:{}>", index + 1))
    }

    fn apply(&mut self, method: &str, reply: &mut Reply, root: &Path) {
        if let ("POST", Some(name)) = (method, reply.body["data"]["name"].as_str()) {
            assert!(root.join(name).is_file());
            self.0.push(name.to_owned());
        }
        let data = &mut reply.body["data"];
        let items: Vec<&mut Value> = match data {
            Value::Array(items) => items.iter_mut().collect(),
            Value::Object(_) => vec![data],
            _ => Vec::new(),
        };
        for item in items {
            let Some(name) = item["name"].as_str().map(str::to_owned) else {
                continue;
            };
            let Some(masked) = self.name(&name) else {
                continue;
            };
            let size = std::fs::metadata(root.join(&name)).map_or(0, |file| file.len());
            assert!(size > 0 && item["size"] == json!(size), "{item}");
            let created = item["created_at"].as_str().unwrap();
            assert_eq!(&created[10..11], "T", "{created}");
            item["name"] = json!(masked);
            item["size"] = json!("<size>");
            item["created_at"] = json!("<time>");
        }
    }

    fn files(&self, root: &Path) -> Value {
        let Some(names) = names(root) else {
            return Value::Null;
        };
        let mut names: Vec<String> = names
            .into_iter()
            .map(|name| self.name(&name).unwrap_or(name))
            .collect();
        names.sort();
        json!(names)
    }
}

#[tokio::test]
async fn contract_replies_match_python() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/maintenance/api.json"
    );
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let harness = Harness::new("dbhttp").await;
    let root = harness.root();
    let mut compared = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let policy = &scenario["policy"];
        harness.set(|values| {
            values.db_backup_max_count = policy["DB_BACKUP_MAX_COUNT"].as_i64().unwrap();
            values.db_backup_retention_days = policy["DB_BACKUP_RETENTION_DAYS"].as_i64().unwrap();
        });
        let files = scenario["files"].as_array().unwrap();
        let busy = scenario["busy"] == true;
        if busy || !files.is_empty() {
            std::fs::create_dir_all(&root).unwrap();
        }
        for file in files {
            std::fs::write(root.join(file.as_str().unwrap()), "old").unwrap();
        }
        // 另一个进程正在备份：目录锁被占用。
        let other = busy.then(|| {
            let directory = std::fs::File::open(&root).unwrap();
            directory.try_lock().unwrap();
            directory
        });
        let app = mp_api::router(harness.state());
        let mut mask = Mask(Vec::new());
        for step in scenario["steps"].as_array().unwrap() {
            let method = step["method"].as_str().unwrap();
            let mut path = step["path"].as_str().unwrap().to_owned();
            for (index, created) in mask.0.iter().enumerate() {
                path = path.replace(&format!("{{created:{}}}", index + 1), created);
            }
            let label = format!("{name}: {method} {path}");
            let mut reply = harness.send(&app, method, &path).await;
            mask.apply(method, &mut reply, &root);
            if path.contains("%2F") {
                // 有意不同：Python 先解码再匹配路由，编码的 `/` 得到路由层的 404；这里解码后仍是文件名，按无效名称拒绝。
                assert_eq!(step["status"], 404, "{label}");
                assert_eq!(reply.status, 400, "{label}");
                assert_eq!(reply.body["message"], "数据库备份文件名无效", "{label}");
                assert_eq!(mask.files(&root), step["left"], "{label}");
                compared += 1;
                continue;
            }
            assert_eq!(json!(reply.status), step["status"], "{label}");
            assert_eq!(reply.body, step["body"], "{label}");
            assert_eq!(Value::Object(reply.headers), step["headers"], "{label}");
            // 模拟另一个进程要先建好目录才能加锁，Python 那边目录还不存在。
            let left = match &step["left"] {
                Value::Null if busy => json!([]),
                left => left.clone(),
            };
            assert_eq!(mask.files(&root), left, "{label}");
            compared += 1;
        }
        drop(other);
    }
    assert_eq!(json!(compared), contract["meta"]["items"]);
}

/// 四个接口都只给超级管理员；普通用户与未登录请求不产生任何文件操作。
#[tokio::test]
async fn only_superusers_may_manage_backups() {
    let harness = Harness::new("dbauth").await;
    let root = harness.root();
    std::fs::create_dir_all(&root).unwrap();
    let old = "moviepilot_v1.0.0_postgresql_20260101_030000.dump";
    std::fs::write(root.join(old), "old").unwrap();
    let app = mp_api::router(harness.state());
    let user = harness.token(2, "user");
    for (method, path) in [
        ("GET", BACKUPS.to_owned()),
        ("POST", BACKUPS.to_owned()),
        ("POST", format!("{BACKUPS}/{old}/verify")),
        ("DELETE", format!("{BACKUPS}/{old}")),
    ] {
        let request = |token: Option<&str>| {
            let builder = Request::builder().method(method).uri(&path);
            let builder = match token {
                Some(token) => builder.header("Authorization", format!("Bearer {token}")),
                None => builder,
            };
            builder.body(Body::empty()).unwrap()
        };
        let reply = send(&app, request(Some(&user))).await;
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.text);
        assert!(reply.text.contains("用户权限不足"), "{}", reply.text);
        for token in [None, Some("invalid")] {
            let reply = send(&app, request(token)).await;
            assert!(
                matches!(reply.status, 401 | 403),
                "{method} {path}: {}",
                reply.status
            );
        }
    }
    assert_eq!(names(&root).unwrap(), [old]);
}

/// 名字合规但其实是符号链接的条目：不列出、不校验、不删除，链接目标不受影响。
#[tokio::test]
async fn symlinks_are_never_followed() {
    let harness = Harness::new("dblink").await;
    let root = harness.root();
    std::fs::create_dir_all(&root).unwrap();
    let outside = harness.sandbox.0.join("outside.dump");
    std::fs::write(&outside, "outside").unwrap();
    let link = "moviepilot_v1.0.0_postgresql_20260101_030000.dump";
    symlink(&outside, root.join(link)).unwrap();
    let app = mp_api::router(harness.state());

    let reply = harness.send(&app, "GET", BACKUPS).await;
    assert_eq!((reply.status, &reply.body["data"]), (200, &json!([])));
    for (method, path) in [
        ("POST", format!("{BACKUPS}/{link}/verify")),
        ("DELETE", format!("{BACKUPS}/{link}")),
        ("DELETE", format!("{BACKUPS}/..%2Foutside.dump")),
        ("DELETE", format!("{BACKUPS}/%2E%2E")),
    ] {
        let reply = harness.send(&app, method, &path).await;
        assert!(
            matches!(reply.status, 400 | 404),
            "{method} {path}: {} {}",
            reply.status,
            reply.text
        );
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
    assert_eq!(names(&root).unwrap(), [link]);
}

/// 请求中途断开：备份照常完成并发布，不留临时文件。
#[tokio::test(flavor = "multi_thread")]
async fn disconnected_client_does_not_cancel_the_backup() {
    let harness = Harness::new("dbdrop").await;
    let root = harness.root();
    let state = harness.state();
    let app = mp_api::router(state.clone());
    let pending = app.clone().oneshot(harness.request("POST", BACKUPS));
    let started = async {
        while names(&root).is_none_or(|names| names.is_empty()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        biased;
        _ = pending => {}
        () = started => {}
    }
    let database = state.database(&harness.service);
    tokio::time::timeout(Duration::from_mins(1), database.idle())
        .await
        .unwrap();
    let left = names(&root).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].starts_with("moviepilot_"), "{left:?}");
    let attempt = database.backup.last_attempt().unwrap();
    assert_eq!(attempt.result.unwrap().name, left[0]);

    // 停机后不再开始新的备份。
    database.stop();
    let reply = harness.send(&app, "POST", BACKUPS).await;
    assert_eq!(reply.status, 500);
    assert_eq!(names(&root).unwrap(), left);
}

#[derive(Debug, Default)]
struct Cleared(AtomicUsize);

impl MediaRecognizer for Cleared {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::default()
    }

    fn recognize_by_path<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async { Err("不应识别".to_owned()) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        _meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: Option<i64>,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }

    fn clear_cache(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// `clear_cache` 清空识别与接口缓存，图片缓存只删过期文件。
#[tokio::test]
async fn clear_cache_reaches_every_cache() {
    let harness = Harness::new("dbcache").await;
    let state = harness.state();
    let recognizer = Arc::new(Cleared::default());
    state.set_recognizer(recognizer.clone());
    let images = harness.service.settings().cache_path().join("images");
    std::fs::create_dir_all(&images).unwrap();
    let (old, fresh) = (images.join("old.jpg"), images.join("fresh.jpg"));
    for file in [&old, &fresh] {
        std::fs::write(file, "image").unwrap();
    }
    let days = u64::try_from(harness.service.settings().global_image_cache_days).unwrap();
    let past = std::time::SystemTime::now() - Duration::from_hours(24 * (days + 1));
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(past)
        .unwrap();

    mp_api::maintenance::clear_cache(&state, &harness.service)
        .await
        .unwrap();
    assert_eq!(recognizer.0.load(Ordering::SeqCst), 1);
    assert!(!old.exists() && fresh.exists());
}
