//! 站点自动签到与站点自动更新（工单 #105）：按 `main.rs` 的装配接到站点、浏览器登录、站点表与通知。

use std::sync::Mutex;

use mp_site_access::SiteLogin;
use mp_site_access::browser::LoginRequest;
use mp_sitebridge::browser::BrowserLogin;

use super::*;

const PASSWORD: &str = "member-password-000000";
const FRESH: &str = "uid=1; pass=cookie-fresh-0";

/// 登录替身：记下请求，给出新的 Cookie。
#[derive(Default)]
struct Login(Mutex<Vec<LoginRequest>>);

impl SiteLogin for Login {
    fn login(&self, request: LoginRequest) -> BoxFuture<'_, Option<BrowserLogin>> {
        self.0.lock().unwrap().push(request);
        Box::pin(async {
            Some(BrowserLogin {
                cookie: Some(FRESH.to_owned()),
                ua: Some("fresh-agent/1".to_owned()),
                message: String::new(),
            })
        })
    }
}

/// 按 Python 留下的配置加载；签到成功发通知、写历史；Cookie 失效后自动登录一次，新的 Cookie 与 UA 存进站点表；接口签单个站点。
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
    pool.close().await;
    let app = world.boot(start()).await;
    let login = Arc::new(Login::default());
    app.state.set_site_login(login.clone());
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
    assert!(login.0.lock().unwrap().is_empty());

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

    // 站点不认 Cookie 了：清掉今天的记录再签一次，自动登录。
    world.stand.expire();
    let mut again = sign.clone();
    again["clean"] = json!(true);
    let saved = app.plugin("PUT", "AutoSignIn", &token, &again).await;
    assert_eq!(saved["success"], true, "{saved}");
    let fresh = format!(
        "SELECT EXISTS (SELECT 1 FROM site WHERE cookie = '{FRESH}' AND ua = 'fresh-agent/1')"
    );
    app.wait("保存新的 Cookie", &fresh).await;
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert!(app.state.messages().unwrap().settle(PATIENCE).await);
    {
        let requests = login.0.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].same_host);
        assert_eq!(requests[0].url, format!("{url}/"));
        assert_eq!(requests[0].credentials.username, "member-000000");
        assert_eq!(requests[0].credentials.password, PASSWORD);
    }
    let sent = app
        .http("GET", "/message/history", &token, "")
        .await
        .to_string();
    for text in ["确认签到成功", "Cookie已失效", "自动更新Cookie和Ua成功"] {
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
        for secret in [COOKIE, FRESH, PASSWORD, "member-000000", "test-api-key"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    app.stop().await;
}

#[test]
fn signing_in_refreshes_an_expired_cookie_once() {
    accept(signing_in());
}
