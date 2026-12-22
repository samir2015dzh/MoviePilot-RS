//! P8 外围功能（工单 #96）：保存配置后立即生效、通知与消息历史、备份与清理、自检报告、TMDB 识别缓存。
//!
//! 全部经接口操作。渠道、定时任务与各接口的细节由各自的契约测试覆盖，这里只看装配后能否连起来用。

use super::scrape::{routes, support::MockProxy};
use super::*;
use crate::platform::Platform;

impl App {
    /// 不带凭据访问一个不在接口前缀下的地址，返回状态行与正文。
    async fn page(&self, path: &str) -> (String, String) {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .unwrap();
        let request = format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        let status = head.lines().next().unwrap();
        (status.to_owned(), body.to_owned())
    }

    /// 请求成功并返回 `data`。
    async fn done(&self, method: &str, path: &str, token: &str, body: &Value) -> Value {
        let reply = self.http(method, path, token, &body.to_string()).await;
        assert_eq!(reply["success"], true, "{method} {path}：{reply}");
        reply["data"].clone()
    }

    async fn configure(&self, token: &str, changes: Value) {
        self.done("POST", "/system/env", token, &changes).await;
    }
}

/// 接口文档的开关保存后立即生效；新加的通知渠道立即收到业务通知，消息历史里能查到，清空后不再列出。
#[test]
fn settings_and_channels_apply_at_once() {
    accept(async {
        let world = World::new("acceptance_settings").await;
        let app = world.boot(start()).await;
        let token = app.admin().await;
        for enabled in [false, true, false] {
            app.configure(&token, json!({"API_DOCS_ENABLE": enabled}))
                .await;
            for path in ["/docs", "/redoc", "/api/v1/openapi.json"] {
                let (status, body) = app.page(path).await;
                let expected = if enabled { " 200 " } else { " 404 " };
                assert!(status.contains(expected), "{path}：{status}");
                if enabled && path == "/api/v1/openapi.json" {
                    let document: Value = serde_json::from_str(&body).unwrap();
                    assert!(document["paths"]["/api/v1/system/env"]["post"].is_object());
                }
            }
        }

        let platform = Platform::start().await;
        let channels = json!([platform.telegram("chat-admin")]);
        app.done("POST", "/notification/config", &token, &channels)
            .await;
        app.subscribe(&token).await;
        assert!(app.bus.drain(Some(PATIENCE), false).await);
        assert!(app.state.messages().unwrap().settle(PATIENCE).await);
        let sent = platform.take();
        assert!(
            sent.iter().any(|sent| sent.target == "chat-admin"),
            "{sent:?}"
        );
        let history = async |path: &str| app.done("GET", path, &token, &json!({})).await;
        for path in ["/message/history", "/message/notification"] {
            let listed = history(path).await.to_string();
            assert!(listed.contains(TITLE), "{path}：{listed}");
            assert!(!listed.contains(crate::platform::TELEGRAM_TOKEN));
        }
        app.advance(1);
        app.done("DELETE", "/message/notification", &token, &json!({}))
            .await;
        assert_eq!(history("/message/notification").await, json!([]));
        app.stop().await;
    });
}

/// 手动备份、校验与删除；打开清理后手动执行只删过期的记录；自检报告正常产出且不带口令。
#[test]
fn maintenance_runs_from_the_interface() {
    accept(async {
        let world = World::new("acceptance_maintenance").await;
        let options = crate::test_db::admin_options();
        let host = options.get_socket().map_or_else(
            || options.get_host().to_owned(),
            |socket| socket.display().to_string(),
        );
        let env = format!(
            "DB_POSTGRESQL_HOST={host}\nDB_POSTGRESQL_PORT={}\nDB_POSTGRESQL_USERNAME={}\n\
             DB_POSTGRESQL_DATABASE={}\n",
            options.get_port(),
            options.get_username(),
            world.db.name(),
        );
        std::fs::write(world.root.join("config/app.env"), env).unwrap();
        let app = world.boot(start()).await;
        let token = app.admin().await;

        let nothing = json!({});
        let backups = "/system/database/backups";
        assert_eq!(app.done("GET", backups, &token, &nothing).await, json!([]));
        let created = app.done("POST", backups, &token, &nothing).await;
        let name = created["name"].as_str().unwrap();
        let listed = app.done("GET", backups, &token, &nothing).await;
        assert_eq!(listed[0]["name"], name, "{listed}");
        let one = format!("{backups}/{name}");
        app.done("POST", &format!("{one}/verify"), &token, &nothing)
            .await;
        app.done("DELETE", &one, &token, &nothing).await;
        assert_eq!(app.done("GET", backups, &token, &nothing).await, json!([]));

        for (title, days) in [("旧消息", 100_i32), ("新消息", 0)] {
            sqlx::query(
                "INSERT INTO message (title, action, reg_time) \
                 VALUES ($1, 1, to_char(now() - make_interval(days => $2), 'YYYY-MM-DD HH24:MI:SS'))",
            )
            .bind(title)
            .bind(days)
            .execute(&app.pool)
            .await
            .unwrap();
        }
        let titles = "SELECT string_agg(title, ',') FROM message";
        app.configure(&token, json!({"DATA_CLEANUP_ENABLE": true}))
            .await;
        app.done(
            "GET",
            "/system/runscheduler?jobid=data_cleanup",
            &token,
            &nothing,
        )
        .await;
        app.wait("清理过期消息", "SELECT count(*) = 1 FROM message")
            .await;
        assert_eq!(app.text(titles).await.as_deref(), Some("新消息"));

        let report = app.done("GET", "/system/doctor", &token, &nothing).await;
        assert!(report["findings"].is_array(), "{report}");
        let text = report.to_string();
        for secret in [PASSWORD, PASSKEY, "cookie-000000", "emby-test-api-key-0000"] {
            assert!(!text.contains(secret), "{text}");
        }
        app.stop().await;
    });
}

/// TMDB 没有资料时的识别结果留在缓存里，改 TMDB 密钥后仍在；删掉这一条再识别，才重新查询并识别出来。
///
/// 密钥要换是因为接口响应另有缓存，删除识别缓存不清它（与 Python 相同），密钥不同则不共用。
#[test]
fn deleted_recognition_cache_is_looked_up_again() {
    accept(async {
        let world = World::new("acceptance_tmdb_cache").await;
        let tmdb = MockProxy::start(Map::new()).await;
        let search = |results: Value| {
            ["tv", "movie", "multi"].map(|kind| {
                json!({"host": "api.themoviedb.org", "path": format!("/3/search/{kind}"),
                       "responses": [{"status": 200, "json": {
                           "page": 1, "results": results, "total_pages": 1, "total_results": 1}}]})
            })
        };
        tmdb.configure(&search(json!([])), None);
        // 接口响应的缓存全进程共用，密钥与其他用例不同。
        let keys = [9000, 9001].map(|number| format!("{number:032}"));
        let env = format!(
            "PROXY_HOST={}\nTMDB_API_KEY={}\nMEDIA_RECOGNIZE_SHARE=false\n",
            tmdb.url(),
            keys[0],
        );
        std::fs::write(world.root.join("config/app.env"), env).unwrap();
        let app = world.boot_with_chain(start()).await;
        let token = app.admin().await;
        let nothing = json!({});
        let path = format!("/media/recognize?title={FIRST}");
        let recognize = async || {
            let reply = app.http("GET", &path, &token, "{}").await;
            reply["data"]["media_info"]["tmdb_id"].clone()
        };
        assert_eq!(recognize().await, Value::Null);
        assert!(!tmdb.take().0.is_empty(), "没有查询 TMDB");

        let show = json!({"id": 202, "name": TITLE, "original_name": "Night Train",
                          "first_air_date": "2023-05-01"});
        let mut found = search(json!([show])).to_vec();
        found.extend(routes());
        tmdb.configure(&found, None);
        app.configure(&token, json!({"TMDB_API_KEY": keys[1]}))
            .await;
        assert_eq!(recognize().await, Value::Null, "识别缓存没有生效");
        assert!(tmdb.take().0.is_empty(), "命中识别缓存时仍查询了 TMDB");

        let cache = app.done("GET", "/tmdb/cache", &token, &nothing).await;
        assert_eq!([&cache["count"], &cache["unrecognized"]], [1, 1], "{cache}");
        let mut url = mp_http::Url::parse("http://localhost/").unwrap();
        url.path_segments_mut().unwrap().extend([
            "tmdb",
            "cache",
            cache["data"][0]["key"].as_str().unwrap(),
        ]);
        app.done("DELETE", url.path(), &token, &nothing).await;
        assert_eq!(recognize().await, 202);
        let (requests, _) = tmdb.take();
        assert!(requests[0]["query"].as_str().unwrap().contains(&keys[1]));
        let cache = app.done("GET", "/tmdb/cache", &token, &nothing).await;
        assert_eq!(cache["data"][0]["tmdb_id"], 202, "{cache}");
        app.stop().await;
    });
}
