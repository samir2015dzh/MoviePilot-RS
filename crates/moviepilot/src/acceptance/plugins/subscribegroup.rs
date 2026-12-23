//! 订阅规则自动填充（工单 #100）：按 `main.rs` 的装配接到数据库与识别。

use super::*;

/// 订阅规则自动填充（#100）：按 Python 留下的配置加载；新增订阅按分类套用规则，替换默认设置、保留自己填的；
/// 下载之后填上制作组，填好的规则仍能选中后面的资源，再次下载不会拼接。
async fn subscribe_group() {
    // 制作组要是识别得出的，验收通用的种子名不是。
    const TORRENTS: [&str; 2] = [
        "Night.Train.S01E01.2023.1080p.WEB-DL-ADWeb",
        "Night.Train.S01E02.2023.1080p.WEB-DL-ADWeb",
    ];
    let world = World::new("acceptance_subscribe_group").await;
    let pool = connect(world.db.options()).await;
    let config = json!({
        "enabled": true, "category": true, "clear": false, "clear_handle": false,
        "update_details": ["资源质量", "分辨率", "制作组", "站点"],
        "update_confs": format!("category:{CATEGORY}#exclude:CAM#resolution:2160p#sites:合成站"),
    });
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"SubscribeGroup\"]'), \
         ('DefaultTvSubscribeConfig', '{{\"exclude\": \"TS\"}}') \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value; \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) VALUES ('SubscribeGroup', 'SubscribeGroup', false, true, '{config}', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;

    let body = json!({
        "name": TITLE, "type": "电视剧", "year": YEAR, "media_source": "themoviedb", "media_id": "202", "season": 1,
        "resolution": "1080p",
    });
    let reply = app
        .http("POST", "/subscribe/", &token, &body.to_string())
        .await;
    assert_eq!(reply["success"], true, "{reply}");
    let filled = "SELECT exclude = 'CAM' AND sites::text = '[1]' FROM subscribe";
    app.wait("按分类填充", filled).await;
    let resolution = "SELECT resolution FROM subscribe";
    // 新增时短标签已经展开。
    let mine = "1080[pi]|x1080";
    assert_eq!(app.text(resolution).await.as_deref(), Some(mine));

    world.stand.publish(TORRENTS[0]);
    app.advance(61);
    app.search().await;
    // 两集都下载后订阅转入历史。
    let rules = "SELECT concat_ws(' ', include, quality, resolution) FROM \
                 (SELECT include, quality, resolution FROM subscribe \
                  UNION ALL SELECT include, quality, resolution FROM subscribehistory) AS s";
    let wanted = format!("ADWeb WEB-?DL|WEB-?RIP {mine}");
    app.wait("按下载填充", &format!("SELECT ({rules}) = '{wanted}'"))
        .await;
    world.stand.publish(TORRENTS[1]);
    app.advance(60);
    let path = format!("/subscribe/search/{}", reply["data"]["id"]);
    app.http("POST", &path, &token, "{}").await;
    app.search().await;
    assert_eq!(world.stand.added(), TORRENTS);
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert_eq!(app.text(rules).await, Some(wanted));

    let page = app
        .plugin("GET", "page/SubscribeGroup", &token, &json!({}))
        .await
        .to_string();
    for kind in [
        format!("二级分类自定义配置 {CATEGORY}"),
        "种子下载自定义配置".to_owned(),
    ] {
        assert_eq!(page.matches(&kind).count(), 1, "{page}");
    }
    app.stop().await;
}

#[test]
fn subscriptions_get_their_rules() {
    accept(subscribe_group());
}
