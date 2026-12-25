//! 订阅文件明细的契约回放（工单 #80）。
//!
//! `contracts/subscribe_completion/files.json` 由 `scripts/export_subscribe_completion_contract.py` 在 Python 版真实接口
//! 上导出；这里以 `FileSources` 替身比较 `files_info` 的结果与对外查询的次序，权限与响应外壳由 `mp-api` 的接口测试比较。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::Mutex;

use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_subscribe::chain::MediaRequest;
use mp_subscribe::files::{FileSources, LibraryFile, ServerMedia, files_info};
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::repository;
use serde_json::{Value, json};
use support::TestDb;

/// 按场景的表应答并记录每次查询。
struct Sources<'a> {
    contract: &'a Value,
    scenario: &'a Value,
    calls: Mutex<Vec<Value>>,
}

fn key(media: &MediaInfo) -> String {
    let own = media.identity();
    own.map_or_else(
        || "None:None".into(),
        |(source, id)| format!("{source}:{id}"),
    )
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| (!value.is_null()).then(|| value.to_string()))
}

impl Sources<'_> {
    fn record(&self, call: Value) {
        self.calls.lock().unwrap().push(call);
    }

    fn found(&self, key: &str) -> Option<MediaInfo> {
        let own = self.scenario["media"].get(key);
        let found = own.or_else(|| self.contract["media"].get(key))?;
        Some(MediaInfo::from_dict(found.as_object()?).unwrap())
    }
}

impl FileSources for Sources<'_> {
    fn tmdb_episodes<'a>(
        &'a self,
        tmdb_id: i64,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        self.record(json!(["tmdb_episodes", tmdb_id, season, episode_group]));
        let key = format!("{tmdb_id}:{season}:{}", episode_group.unwrap_or("None"));
        let found = self.scenario["episodes"][key].as_array().cloned();
        Box::pin(async move { found.unwrap_or_default() })
    }

    fn image_url(&self, path: Option<&str>) -> Option<String> {
        path.map(|path| format!("https://image.tmdb.org/t/p/w500{path}"))
    }

    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        self.record(json!([
            "recognize",
            [
                meta.name(),
                meta.year,
                meta.media_type.as_str(),
                meta.begin_season
            ],
            request.mtype.map(MediaType::as_str),
            request.media_source,
            request.media_id,
            request.episode_group,
            true,
        ]));
        let found = match request.media_source.zip(request.media_id) {
            Some((source, id)) => {
                let key = format!("{source}:{id}");
                let grouped = request.episode_group.map(|group| format!("{key}@{group}"));
                grouped
                    .and_then(|key| self.found(&key))
                    .or_else(|| self.found(&key))
            }
            None => self.contract["by_title"][meta.name()]
                .as_str()
                .and_then(|key| self.found(key)),
        };
        Box::pin(async move { found })
    }

    fn media_files<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, Vec<LibraryFile>> {
        self.record(json!(["media_files", key(media)]));
        let files = self.scenario["files"][key(media)].as_array();
        let files = files.into_iter().flatten().map(|file| LibraryFile {
            storage: text(&file[0]),
            path: text(&file[1]).unwrap(),
        });
        let files = files.collect();
        Box::pin(async move { files })
    }

    fn server_names(&self) -> Vec<String> {
        let servers = self.scenario["servers"].as_object();
        servers.map_or_else(Vec::new, |servers| servers.keys().cloned().collect())
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        server: &'a str,
    ) -> BoxFuture<'a, Option<ServerMedia>> {
        self.record(json!(["server", server, key(media)]));
        let entry = self.scenario["servers"][server][key(media)].clone();
        Box::pin(async move {
            let seasons = entry["seasons"].as_object()?.iter();
            Some(ServerMedia {
                server: text(&entry["server"]),
                server_type: text(&entry["server_type"]),
                item_id: text(&entry["itemid"]),
                seasons: seasons
                    .map(|(season, episodes)| {
                        let episodes = episodes.as_array().unwrap().iter();
                        let episodes = episodes.filter_map(Value::as_i64).collect();
                        (season.parse().unwrap(), episodes)
                    })
                    .collect(),
            })
        })
    }

    fn season_episode_ids<'a>(
        &'a self,
        server: &'a str,
        item_id: &'a str,
        season: i64,
    ) -> BoxFuture<'a, Vec<(i64, String)>> {
        self.record(json!(["episode_ids", server, item_id, season]));
        let servers = self.scenario["servers"].as_object().unwrap().values();
        let entries = servers.flat_map(|items| items.as_object().unwrap().values());
        let ids = entries
            .filter(|entry| text(&entry["itemid"]).as_deref() == Some(item_id))
            .find_map(|entry| entry["ids"].as_object());
        let ids = ids.into_iter().flatten();
        let ids = ids.map(|(episode, id)| (episode.parse().unwrap(), text(id).unwrap()));
        let ids = ids.collect();
        Box::pin(async move { ids })
    }
}

#[tokio::test]
async fn files_match_python_contract() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_completion/files.json");
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let db = TestDb::create("subscribe_files").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut failures = Vec::new();
    let mut compared = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = &scenario["name"];
        sqlx::query("TRUNCATE subscribe, downloadhistory, downloadfiles RESTART IDENTITY CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        for statement in scenario["seed"].as_array().unwrap() {
            let sql = statement.as_str().unwrap();
            // 官方版的 `downloadtask` 引用下载历史，清空时要带 `CASCADE`。
            let sql = sql.replace("RESTART IDENTITY", "RESTART IDENTITY CASCADE");
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&pool)
                .await
                .unwrap();
        }
        for exchange in scenario["exchanges"].as_array().unwrap() {
            let request = &exchange["request"];
            let id = request["path"].as_str().unwrap().rsplit('/').next();
            let Ok(id) = id.unwrap().parse() else {
                continue;
            };
            let mut conn = pool.acquire().await.unwrap();
            let found = repository::get(&mut conn, id).await.unwrap();
            drop(conn);
            // 其他用户的订阅由接口层拦下
            let user = request["user"].as_str().unwrap();
            let readable = |owner: Option<&str>| user == "admin" || owner == Some(user);
            let Some(subscribe) = found.filter(|row| readable(row.username.as_deref())) else {
                continue;
            };
            compared += 1;
            let sources = Sources {
                contract: &contract,
                scenario,
                calls: Mutex::default(),
            };
            let got = files_info(&pool, &subscribe, &sources, &ParseOptions::default())
                .await
                .unwrap();
            let want = &exchange["response"]["json"]["data"];
            if *want != got {
                failures.push(format!("{name} {request}\n  期望 {want}\n  实际 {got}"));
            }
            // 名称或类型无效的订阅返回空明细；Python 先查一次分集再丢弃，这里不发出多余的查询
            let (mut want, got) = (
                exchange["calls"].clone(),
                json!(*sources.calls.lock().unwrap()),
            );
            if want == json!([["tmdb_episodes", 100, 1, null]]) && *name == "invalid" {
                want = json!([]);
            }
            if want != got {
                failures.push(format!(
                    "{name} {request} 调用\n  期望 {want}\n  实际 {got}"
                ));
            }
        }
    }
    assert!(compared > 20, "只比较了 {compared} 次");
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
