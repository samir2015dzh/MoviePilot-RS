//! 站点自动签到（工单 #105）：按 `main.rs` 的装配接到站点、站点表与通知。

use super::*;
use crate::acceptance::COOKIE as SITE_COOKIE;

const PASSWORD: &str = "member-password-000000";

/// 按 Python 留下的配置加载；签到成功发通知、写历史；Cookie 失效后只提示怎么更新，站点表与
/// 站点自动更新（已去掉，#118）留下的配置、数据都不变；接口签单个站点。
async fn signing_in() {
    let world = World::new("acceptance_signin").await;
    world.stand.without_api();
    let pool = connect(world.db.options()).await;
    let sign = json!({
        "enabled": true, "notify": true, "cron": "5 1 * * *", "onlyonce": true, "queue_cnt": 5,
        "sign_sites": [1], "login_sites": [], "retry_keyword": "错误|失败", "auto_cf": 0, "clean": false,
    });
    let siteconf = format!("127.0.0.1|member-000000|{PASSWORD}");
    let refresh = json!({"enabled": true, "notify": true, "siteconf": siteconf});
    let domain = mp_site::domain::site_domain(Some(&world.stand.url())).unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"AutoSignIn\", \"SiteRefresh\"]'); \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) SELECT id, id, false, true, config::json, '2026-01-01T00:00:00+00:00', \
         '2026-01-01T00:00:00+00:00' FROM (VALUES ('AutoSignIn', '{sign}'), ('SiteRefresh', '{refresh}')) AS t (id, config); \
         UPDATE site SET domain = '{domain}'"
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO plugindata (plugin_id, key, value) VALUES ('SiteRefresh', 'login_guard', '{\"1\": {\"fails\": 2}}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    let signed = |success: bool| {
        format!(
            "SELECT EXISTS (SELECT 1 FROM plugindata WHERE plugin_id = 'AutoSignIn' AND key LIKE '签到-%' \
             AND value::jsonb @? '$.results.* ? (@.success == {success})')"
        )
    };
    app.wait("签到成功", &signed(true)).await;
    assert!(app.has_job("AutoSignIn_AutoSignIn"));
    let kept = "SELECT concat((SELECT row_to_json(i)::text FROM plugininstance i WHERE instance_id = 'SiteRefresh'), \
                (SELECT row_to_json(d)::text FROM plugindata d WHERE plugin_id = 'SiteRefresh'), \
                (SELECT value::text FROM systemconfig WHERE key = 'UserInstalledPlugins'), \
                (SELECT concat(cookie, ua) FROM site WHERE id = 1))";
    let before = app.text(kept).await.unwrap();
    for part in [PASSWORD, "login_guard", SITE_COOKIE] {
        assert!(before.contains(part), "{before}");
    }

    // 接口：密钥放在地址里。
    let ask = async |query: &str| {
        let path = format!("/plugin/AutoSignIn/signin_by_domain?{query}");
        app.exchange("GET", &path, "", "").await
    };
    let key = "apikey=test-api-key-0123456789";
    let url = world.stand.url();
    let (status, one) = ask(&format!("url={url}&{key}")).await;
    assert_eq!((status, &one["success"]), (200, &json!(true)), "{one}");
    let (status, _) = ask(&format!("url={url}&apikey=wrong")).await;
    assert_eq!(status, 401);

    // 站点不认 Cookie 了：清掉今天的记录再签一次，只提示。
    world.stand.expire();
    let mut again = sign.clone();
    again["clean"] = json!(true);
    let saved = app.plugin("PUT", "AutoSignIn", &token, &again).await;
    assert_eq!(saved["success"], true, "{saved}");
    app.wait("签到失败", &signed(false)).await;
    // 先存记录、后发通知，等通知入库。
    let told = "SELECT EXISTS (SELECT 1 FROM message WHERE text LIKE '%Cookie已失效%')";
    app.wait("失效通知", told).await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert!(app.state.messages().unwrap().settle(PATIENCE).await);
    assert_eq!(app.text(kept).await.unwrap(), before);
    let sent = app
        .http("GET", "/message/history", &token, "")
        .await
        .to_string();
    for text in [
        "确认签到成功",
        "Cookie已失效",
        "请用 CookieCloud 同步，或手动更新 Cookie",
    ] {
        assert!(sent.contains(text), "{text}：{sent}");
    }
    let page = app
        .plugin("GET", "page/AutoSignIn", &token, &json!({}))
        .await
        .to_string();
    assert!(page.contains("今日签到"), "{page}");
    let data = app
        .text("SELECT string_agg(value::text, ' ') FROM plugindata")
        .await
        .unwrap();
    for text in [sent, page, one.to_string(), data] {
        for secret in ["cookie-000000", PASSWORD, "member-000000", "test-api-key"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    app.stop().await;
}

#[test]
fn signing_in_only_reports_an_expired_cookie() {
    accept(signing_in());
}
