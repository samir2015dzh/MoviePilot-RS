//! `/api/v1/transfer/name`、`/transfer/name/preview` 与递归重命名 `POST /storage/rename?recursive=true`
//! 的契约回放（工单 #42）。
//!
//! `contracts/naming/api.json` 由 `scripts/export_naming_contract.py` 在 Python 版上导出：识别链换成按
//! 元数据名称查表的桩（`media`），TMDB 集信息按 `tmdbid/季/剧集组` 查表（`episodes`），每个请求记录
//! 状态码、响应体与桩被调用的顺序和参数；递归重命名场景另在临时目录建树并记录执行后的目录树。
//! 这里注入同样的桩识别服务，在临时库上写入相同的 `Directories`、`Storages` 与分类策略后逐项比对。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[path = "../../mp-storage/tests/common/fs_tree.rs"]
mod fs_tree;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ROOT: &str = "<root>";

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/naming/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mp-api-naming-{label}-{}-{n}", std::process::id()));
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

/// 与导出脚本相同的桩识别服务：按元数据名称查媒体、按 `tmdbid/季/剧集组` 查集信息，并记录调用。
#[derive(Debug)]
struct StubRecognizer {
    media: Map<String, Value>,
    episodes: Map<String, Value>,
    options: Arc<ParseOptions>,
    calls: Mutex<Vec<Value>>,
}

fn json_of<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

/// 导出脚本 `_media`：按字段构造 `MediaInfo`，`type` 为中文枚举值。
fn media_from_spec(spec: &Value) -> MediaInfo {
    let mut media = MediaInfo::new();
    for (key, value) in spec.as_object().unwrap() {
        if key == "type" {
            media.set_type(value.as_str().and_then(MediaType::from_zh));
        } else {
            media.set(key, value.clone());
        }
    }
    media
}

impl StubRecognizer {
    fn record(&self, call: Value) {
        self.calls.lock().unwrap().push(call);
    }

    fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn lookup(&self, meta: &MetaInfo, query: &MetaQuery) -> Option<MediaInfo> {
        let name = meta.name();
        self.record(json!({
            "op": "recognize_by_meta",
            "title": meta.title,
            "name": if name.is_empty() { Value::Null } else { Value::String(name.clone()) },
            "year": meta.year,
            "type": json_of(&meta.media_type),
            "begin_season": meta.begin_season,
            "begin_episode": meta.begin_episode,
            "media_source": query.media_source,
            "mtype": query.mtype.map(|t| json_of(&t)),
            "media_id": query.media_id,
        }));
        self.media.get(&name).map(media_from_spec)
    }
}

impl MediaRecognizer for StubRecognizer {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(&self.options)
    }

    fn recognize_by_path<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async move {
            self.record(json!({"op": "recognize_by_path", "path": path}));
            let meta = mp_meta::parse_metainfo_path(path, None, &self.options);
            let media = self.lookup(&meta, &MetaQuery::default());
            Ok((meta, media))
        })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move { Ok(self.lookup(meta, &query)) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        tmdbid: Option<i64>,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let key = format!(
                "{}/{season}/{}",
                tmdbid.map_or_else(|| "None".to_owned(), |id| id.to_string()),
                episode_group.unwrap_or_default()
            );
            self.record(json!({"op": "tmdb_episodes", "key": key}));
            self.episodes
                .get(&key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
    }
}

struct Harness {
    db: TestDb,
    _sandbox: TempDir,
    app: Router,
    service: Arc<AuthService>,
    stub: Arc<StubRecognizer>,
    token: String,
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    bytes: Vec<u8>,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        headers,
        bytes,
    }
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("transfer_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("sandbox");
        let root = sandbox.0.display().to_string();
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), format!("{root}/config")),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                format!("{root}/secrets"),
            ),
            ("HOME".to_owned(), root.clone()),
        ]);
        let settings = Settings::load_with(
            env,
            vec![(
                "FRONTEND_PATH".to_owned(),
                PyValue::str(format!("{root}/public")),
            )],
        )
        .unwrap();
        // 导出时识别选项为 Python 默认值（没有自定义识别词等系统配置）。
        let options = ParseConfig::default().parse_options(&settings);
        let stub = Arc::new(StubRecognizer {
            media: contract["media"].as_object().unwrap().clone(),
            episodes: contract["episodes"].as_object().unwrap().clone(),
            options,
            calls: Mutex::new(Vec::new()),
        });
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_recognizer(stub.clone());
        let app = mp_api::router(state);
        let reply = send(
            &app,
            Request::post("/api/v1/login/initialization")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": "test-api-key-0123456789"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let reply = send(
            &app,
            Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("username=admin&password={PASSWORD}")))
                .unwrap(),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.bytes).unwrap();
        let token = format!("Bearer {}", body["access_token"].as_str().unwrap());
        Self {
            db,
            _sandbox: sandbox,
            app,
            service,
            stub,
            token,
        }
    }

    async fn seed(&self, key: &str, value: &Value) {
        let pool = self.db.pool().await;
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
            .bind(key)
            .bind(value.to_string())
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
}

/// 把 JSON 里的 `<root>` 换成真实根目录。
fn with_root(value: &Value, root: &str) -> Value {
    serde_json::from_str(&value.to_string().replace(ROOT, root)).unwrap()
}

/// 把 JSON 里的真实根目录换回 `<root>`。
fn without_root(value: &Value, root: &str) -> Value {
    serde_json::from_str(&value.to_string().replace(root, ROOT)).unwrap()
}

/// 递归改名的识别调用按文件分组（每组以 `recognize_by_path` 开头）并按路径排序。
///
/// Python（`os.scandir`）与 Rust（`read_dir`）都按文件系统的枚举顺序处理目录内的文件，这个顺序随文件
/// 系统而变（ext4 的目录哈希种子、tmpfs 的创建顺序），不属于契约；每组调用的内容与执行后的目录树仍逐项比对。
fn calls_by_file(calls: &Value) -> Value {
    let mut groups: Vec<Vec<Value>> = Vec::new();
    for call in calls.as_array().into_iter().flatten() {
        if call["op"] == "recognize_by_path" || groups.is_empty() {
            groups.push(Vec::new());
        }
        groups.last_mut().unwrap().push(call.clone());
    }
    groups.sort_by(|a, b| a[0]["path"].as_str().cmp(&b[0]["path"].as_str()));
    Value::Array(groups.into_iter().flatten().collect())
}

fn query_string(query: &Map<String, Value>) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (key, value) in query {
        out.append_pair(key, value.as_str().unwrap());
    }
    out.finish()
}

#[tokio::test]
async fn naming_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    harness
        .seed(
            "MediaClassificationPolicy",
            &json!({"active": contract["policy"]}),
        )
        .await;
    harness.seed("Storages", &contract["storages"]).await;
    let defaults = {
        let settings = harness.service.settings();
        (
            settings.movie_rename_format.clone(),
            settings.tv_rename_format.clone(),
        )
    };
    let mut problems = Vec::new();
    let mut requests = 0;
    let scenarios = contract["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s, false))
        .chain(
            contract["rename_scenarios"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| (s, true)),
        );
    for (scenario, is_rename) in scenarios {
        let name = scenario["name"].as_str().unwrap();
        {
            let mut settings = harness.service.settings_handle().write().unwrap();
            let overrides = &scenario["settings"];
            for (key, default) in [
                ("MOVIE_RENAME_FORMAT", &defaults.0),
                ("TV_RENAME_FORMAT", &defaults.1),
            ] {
                let value = overrides[key].as_str().unwrap_or(default);
                settings.update_setting(key, &PyValue::str(value));
            }
            let current = (&settings.movie_rename_format, &settings.tv_rename_format);
            let wanted =
                |key: &str, default: &str| overrides[key].as_str().unwrap_or(default).to_owned();
            assert_eq!(
                (current.0.clone(), current.1.clone()),
                (
                    wanted("MOVIE_RENAME_FORMAT", &defaults.0),
                    wanted("TV_RENAME_FORMAT", &defaults.1)
                ),
                "{name}：重命名格式设置失败"
            );
        }
        let temp = TempDir::new(name);
        let root = temp.0.join("root");
        std::fs::create_dir(&root).unwrap();
        if is_rename {
            fs_tree::build_tree(&root, &contract["rename_tree"]);
        }
        let root_text = root.display().to_string();
        harness
            .seed(
                "Directories",
                &with_root(&contract["directories"], &root_text),
            )
            .await;

        let exchanges = scenario["requests"]
            .as_array()
            .unwrap()
            .iter()
            .zip(scenario["responses"].as_array().unwrap());
        for (index, (request, expected)) in exchanges.enumerate() {
            requests += 1;
            harness.stub.take_calls();
            let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
            if let Some(query) = request.get("query").and_then(Value::as_object) {
                uri = format!("{uri}?{}", query_string(query));
            }
            let mut builder = Request::builder()
                .method(request["method"].as_str().unwrap())
                .uri(&uri)
                .header("authorization", &harness.token);
            let body = if let Some(body) = request.get("body") {
                builder = builder.header("content-type", "application/json");
                Body::from(with_root(body, &root_text).to_string())
            } else {
                Body::empty()
            };
            let reply = send(&harness.app, builder.body(body).unwrap()).await;
            let body: Value = serde_json::from_slice(&reply.bytes).unwrap_or(Value::Null);
            let content_type = reply
                .headers
                .get("content-type")
                .map(|v| v.to_str().unwrap().to_owned());
            let mut actual = json!({
                "status": reply.status.as_u16(),
                "headers": {"content-type": content_type},
                "json": without_root(&body, &root_text),
                "calls": without_root(&Value::Array(harness.stub.take_calls()), &root_text),
            });
            let mut expected = expected.clone();
            if is_rename {
                actual["calls"] = calls_by_file(&actual["calls"]);
                expected["calls"] = calls_by_file(&expected["calls"]);
            }
            if actual != expected {
                problems.push(format!(
                    "{name} #{index} {uri}\n  期望 {expected}\n  实际 {actual}"
                ));
            }
        }
        if is_rename {
            let after = fs_tree::tree_state(&root);
            if after != scenario["after"] {
                problems.push(format!(
                    "{name}：执行后的目录树\n  期望 {}\n  实际 {after}",
                    scenario["after"]
                ));
            }
        }
    }
    assert_eq!(requests, contract["meta"]["requests"].as_u64().unwrap());
    assert!(
        problems.is_empty(),
        "{} 处不一致：\n{}",
        problems.len(),
        problems.join("\n")
    );
}
