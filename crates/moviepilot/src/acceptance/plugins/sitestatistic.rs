//! 站点数据统计（工单 #104）：按 `main.rs` 的装配接到站点、定时服务与通知。

use super::*;

const NOTIFIED: &str = "SELECT EXISTS (SELECT 1 FROM plugindata WHERE plugin_id = 'SiteStatistic' AND key = 'last_notify')";

/// 按 Python 留下的配置加载；“立即运行一次”启动定时服务里的刷新，刷新完发一条通知；接口按域名刷新单个站点；停用后不再通知。
async fn site_statistic() {
    let world = World::new("acceptance_site_statistic").await;
    let pool = connect(world.db.options()).await;
    let config = json!({
        "enabled": true, "onlyonce": true, "dashboard_type": "all", "notify_type": "inc", "cron": "5 1 * * *",
    });
    // 正式环境里站点表的域名也是这样算出来的。
    let domain = mp_site::domain::site_domain(Some(&world.stand.url())).unwrap();
    // 前几天的读数；从两天前开始，数据库与程序的时区不同时也不会是今天。
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"SiteStatistic\"]'); \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) VALUES ('SiteStatistic', 'SiteStatistic', false, true, '{config}', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00'); \
         UPDATE site SET domain = '{domain}'; \
         INSERT INTO siteuserdata (domain, name, upload, download, updated_day, updated_time) \
         SELECT '{domain}', '合成站', 4294967296, 1073741824, \
         to_char(now() - make_interval(days => back), 'YYYY-MM-DD'), '08:00:00' FROM generate_series(2, 4) back"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    app.wait("刷新完发通知", NOTIFIED).await;
    let none = json!({});
    let config = app.plugin("GET", "SiteStatistic", &token, &none).await;
    assert_eq!(config["data"]["onlyonce"], false, "{config}");
    let page = app
        .plugin("GET", "page/SiteStatistic", &token, &none)
        .await
        .to_string();
    assert!(page.contains("合成站") && page.contains("tester"), "{page}");

    // 接口：密钥放在地址里；刷新单个站点不发统计通知。
    let refresh = async |query: &str| {
        let path = format!("/plugin/SiteStatistic/refresh_by_domain?{query}");
        app.exchange("GET", &path, "", "").await
    };
    let key = "apikey=test-api-key-0123456789";
    let (status, done) = refresh(&format!("domain={domain}&{key}")).await;
    assert_eq!((status, &done["success"]), (200, &json!(true)), "{done}");
    assert_eq!(done["data"]["upload"], 5_368_709_120_i64);
    let (status, unknown) = refresh(&format!("domain=unknown.example&{key}")).await;
    assert_eq!(status, 200);
    assert_eq!(unknown["message"], "站点 unknown.example 不存在");
    let (status, refused) = refresh(&format!("domain={domain}&apikey=wrong")).await;
    assert_eq!(status, 401, "{refused}");

    // 再刷新一次，内容没有变化，不重复通知。
    app.run("sitedata_refresh").await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert!(app.state.messages().unwrap().settle(PATIENCE).await);
    let sent = app.http("GET", "/message/history", &token, "").await;
    let sent = sent.to_string();
    assert_eq!(sent.matches("【合成站】").count(), 1, "{sent}");
    assert!(sent.contains("上传量：1.0G"), "{sent}");

    let texts = [
        page,
        sent,
        done.to_string(),
        unknown.to_string(),
        refused.to_string(),
    ];
    for text in texts {
        for secret in [COOKIE, SITE_KEY, "test-api-key"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    // 停用后刷新照常，不再通知。
    let disable = json!({"enabled": false});
    let path = "instance/SiteStatistic/enabled";
    let done = app.plugin("POST", path, &token, &disable).await;
    assert_eq!(done["success"], true, "{done}");
    sqlx::query("DELETE FROM plugindata")
        .execute(&app.pool)
        .await
        .unwrap();
    app.run("sitedata_refresh").await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert_eq!(app.text(NOTIFIED).await.as_deref(), Some("false"));
    app.stop().await;
}

#[test]
fn site_statistics_follow_the_refresh() {
    accept(site_statistic());
}
