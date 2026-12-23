//! 下载任务分类与标签（工单 #99）：按 `main.rs` 的装配接到下载器、站点与识别。

use super::*;

/// 下载任务分类与标签（#99）：按 Python 留下的配置加载，订阅下载之后给新任务加上站点与剧名标签，主程序的标签还在。
async fn download_tag() {
    let world = World::new("acceptance_download_tag").await;
    let pool = connect(world.db.options()).await;
    let config = json!({
        "enabled": true, "enabled_tag": true, "enabled_media_tag": true, "enabled_category": true,
        "downloaders": ["qb"], "site_prefix": "站点-", "interval": "计划任务", "interval_cron": "5 4 * * *",
    });
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"DownloadSiteTag\"]'); \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) VALUES ('DownloadSiteTag', 'DownloadSiteTag', false, true, '{config}', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    assert!(app.has_job("DownloadSiteTag_DownloadSiteTag"));
    let form = app
        .plugin("GET", "form/DownloadSiteTag", &token, &json!({}))
        .await;
    assert!(form.to_string().contains(r#""value":"qb""#), "{form}");

    app.subscribe(&token).await;
    world.stand.publish(FIRST);
    app.advance(61);
    app.search().await;
    let title = TITLE.to_owned();
    let until = std::time::Instant::now() + PATIENCE;
    loop {
        let tags = world.stand.tags();
        let has = |tag: &str| tags[0].iter().any(|known| known == tag);
        if has("站点-合成站") && has(&title) {
            assert!(has("MOVIEPILOT"), "{tags:?}");
            break;
        }
        assert!(std::time::Instant::now() < until, "没有加上标签：{tags:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    app.stop().await;
}

#[test]
fn downloads_get_their_tags() {
    accept(download_tag());
}
