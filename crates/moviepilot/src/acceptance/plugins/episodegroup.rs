//! TMDB 剧集组刮削（工单 #103）：按 `main.rs` 的装配接到整理事件、识别链的 TMDB、Emby 与图片代理。

use super::super::scrape::{Studio, routes};
use super::*;

const START: &str =
    "/plugin/EpisodeGroupMeta/start_rt?media_source=themoviedb&media_id=202&group_id=";

/// 剧集组两集，与播出次序相反。
fn group_routes() -> Vec<Value> {
    let api = |path: &str, body: &Value| {
        let response = json!({"status": 200, "json": body});
        json!({"host": "api.themoviedb.org", "path": path, "responses": [response]})
    };
    let episode = |number: i64, order: i64| {
        json!({
            "id": 9000 + number, "order": order, "name": format!("改编 {number}"), "overview": format!("改编简介 {number}"),
            "still_path": format!("/still{number}.jpg"), "vote_average": 9.0,
        })
    };
    let group =
        json!({"id": "g1", "name": "故事次序", "group_count": 1, "episode_count": 2, "type": 1});
    let season = json!({"id": "p1", "name": "第一部", "order": 1, "episodes": [episode(2, 0), episode(1, 1)]});
    let mut all = routes();
    all.push(api(
        "/3/tv/202/episode_groups",
        &json!({"id": 202, "results": [group]}),
    ));
    all.push(api(
        "/3/tv/episode_group/g1",
        &json!({"id": "g1", "groups": [season]}),
    ));
    all
}

/// 派发整理完成的事件，直到查询返回真：父事件展开成逐处理器子投递，下一轮才执行。整理按系统时间记录事件，先把
/// 用例的时钟拨到那之后。
async fn dispatch(app: &App, query: &str) {
    let until = std::time::Instant::now() + PATIENCE;
    while app.text(query).await.as_deref() != Some("true") {
        let pending =
            "SELECT json_agg(json_build_array(topic, status, last_error))::text FROM outboxmessage";
        assert!(
            std::time::Instant::now() < until,
            "{query}：{:?}",
            app.text(pending).await
        );
        let behind = jiff::Timestamp::now().duration_since(app.clock.now());
        app.advance(behind.as_secs().max(0) + 1);
        app.run("outbox_dispatch").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 按 Python 留下的配置加载；只入库一集时对不上、不写；两集齐了自动改写 Emby 并换图；数据页按钮调用的接口
/// 再执行一次时没有变化，不重复写；忽略后数据删除。
async fn episode_group() {
    let mut studio = Studio::new("acceptance_episode_group", false).await;
    // 整理按系统时间记录事件，一天以前的不派发给插件；从现在开始，不论在哪天执行都一样。
    studio.at = jiff::Timestamp::now();
    studio.tmdb.configure(&group_routes(), None);
    let world = &studio.world;
    let pool = connect(world.db.options()).await;
    let config =
        json!({"enabled": true, "notify": true, "autorun": true, "delay": 0, "debounce_max": 10});
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"EpisodeGroupMeta\"]') \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value; \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) VALUES ('EpisodeGroupMeta', 'EpisodeGroupMeta', false, true, '{config}', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let app = studio.boot().await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    let subscription = studio.first_as(&app, token).await;
    let token = &subscription.0;
    let saved = "SELECT EXISTS (SELECT 1 FROM plugindata WHERE key = 'tmdb:202')::text";
    dispatch(&app, saved).await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert!(world.stand.edits().is_empty());

    studio.second(&app, &subscription).await;
    let done = "SELECT EXISTS (SELECT 1 FROM plugindata WHERE value::jsonb #>> '{image_state,家里,e2,still}' = '/still1.jpg' \
                AND NOT value::jsonb #> '{image_state,家里,e2}' ? 'pending')::text";
    dispatch(&app, done).await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    let edits = world.stand.edits();
    let targets: Vec<&str> = edits.iter().map(|(target, _)| target.as_str()).collect();
    assert_eq!(
        targets,
        ["e1", "e1/Images/Primary", "e2", "e2/Images/Primary"]
    );
    let item = &edits[0].1;
    assert_eq!(
        (&item["Name"], &item["Overview"]),
        (&json!("改编 2"), &json!("改编简介 2"))
    );
    assert_eq!(
        (&item["LockData"], &item["EndDate"]),
        (&json!(true), &json!("2023-05-02"))
    );
    assert!(app.state.messages().unwrap().settle(PATIENCE).await);
    let sent = app.http("GET", "/message/history", token, "").await;
    assert!(
        sent.to_string().contains("【已自动匹配的剧集组】"),
        "{sent}"
    );

    let page = app
        .plugin("GET", "page/EpisodeGroupMeta", token, &json!({}))
        .await;
    let page = page.to_string();
    for wanted in [
        "故事次序",
        "plugin/EpisodeGroupMeta/start_rt",
        "共1个剧集组",
    ] {
        assert!(page.contains(wanted), "{page}");
    }
    let (status, _) = app.exchange("GET", &format!("{START}g1"), "", "").await;
    assert_eq!(status, 401);
    let reply = app.http("GET", &format!("{START}g1"), token, "").await;
    assert_eq!(
        (&reply["success"], &reply["message"]),
        (&json!(true), &json!("刮削剧集组, 执行成功!"))
    );
    assert!(world.stand.edits().is_empty());
    let ignore = START.replace("start_rt", "delete_media_database");
    let reply = app.http("GET", &ignore, token, "").await;
    assert_eq!(reply["success"], true, "{reply}");
    let left = app.text("SELECT count(*)::text FROM plugindata").await;
    assert_eq!(left.as_deref(), Some("0"));
    for text in [sent.to_string(), page] {
        assert!(!text.contains("emby-test-api-key-0000"));
    }
    app.stop().await;
}

#[test]
fn transfers_follow_the_episode_group() {
    accept(episode_group());
}
