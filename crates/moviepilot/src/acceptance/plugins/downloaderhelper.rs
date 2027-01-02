//! 下载器助手（工单 #102）：按 `main.rs` 的装配接到下载器、整理记录与事件。

use super::*;

/// 下载器助手（#102）：按 Python 留下的配置加载；在整理记录里删除源文件之后，主程序删掉原任务，插件删掉同一份数据的辅种，
/// 别处的同名任务与数据都留着。
async fn cross_seeds_follow_their_source() {
    let world = World::new("acceptance_downloader_helper").await;
    let pool = connect(world.db.options()).await;
    let config = json!({
        "enable": true, "cron": "5 4 * * *", "listen_source_file_event": true, "qb_enable": true, "qb_enable_delete": true,
        "tr_enable": true, "tr_enable_delete": true, "enable_dashboard_widget": true,
    });
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"DownloaderHelper\"]'); \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) VALUES ('DownloaderHelper', 'DownloaderHelper', false, true, '{config}', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let app = world.boot(start()).await;
    let auth = app.state.auth().unwrap();
    let downloader = app.state.downloader(&auth).await.unwrap();
    crate::register_download_file_deleted(&app.bus, downloader, Arc::clone(auth.settings_handle()));
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    assert!(app.has_job("DownloaderHelper_DownloaderHelperTimerService"));
    let form = app
        .plugin("GET", "form/DownloaderHelper", &token, &json!({}))
        .await
        .to_string();
    assert!(
        form.contains("qb_enable_delete") && !form.contains(r#""model":"tr_"#),
        "{form}"
    );
    let metas = app.http("GET", "/plugin/dashboard/meta", &token, "").await;
    assert!(metas.to_string().contains("active_torrent_qb"), "{metas}");

    app.subscribe(&token).await;
    world.stand.publish(FIRST);
    app.advance(61);
    app.search().await;
    world.stand.finish();
    app.run("transfer").await;
    let done = "SELECT count(*) = 1 FROM transferhistory WHERE status";
    app.wait("整理入库", done).await;
    let source = app.text("SELECT src FROM transferhistory").await.unwrap();
    let source = std::path::PathBuf::from(source);
    let folder = source.parent().unwrap();
    // 保存目录里还有别的文件，才能确认不是没有挂载。
    std::fs::write(folder.join("other.mkv"), "合成数据").unwrap();
    let elsewhere = world.root.join("elsewhere");
    let (seed, namesake) = ("a".repeat(40), "b".repeat(40));
    world.stand.duplicate(&seed, None);
    world.stand.duplicate(&namesake, Some(&elsewhere));

    let id = app.text("SELECT id FROM transferhistory").await.unwrap();
    let body = json!({"id": id.parse::<i64>().unwrap()}).to_string();
    let path = "/history/transfer?deletesrc=true";
    let reply = app.http("DELETE", path, &token, &body).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert!(!source.exists());
    let until = std::time::Instant::now() + PATIENCE;
    while world.stand.hashes() != [namesake.clone()] {
        let left = world.stand.hashes();
        assert!(std::time::Instant::now() < until, "没有删掉辅种：{left:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // 两个删除事件都处理完之后，别处的同名任务仍在，也没有要求删除过数据。
    tokio::time::sleep(mp_plugin_downloaderhelper::DELAY + Duration::from_secs(1)).await;
    assert_eq!(world.stand.hashes(), [namesake]);
    assert!(!world.stand.erased());
    assert!(elsewhere.join(source.file_name().unwrap()).exists());
    assert!(folder.join("other.mkv").exists());
    app.stop().await;
}

#[test]
fn deleting_a_source_removes_its_cross_seeds() {
    accept(cross_seeds_follow_their_source());
}
