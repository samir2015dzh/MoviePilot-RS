//! 内置插件（工单 #98）：没装过的不运行；沿用 Python 留下的安装清单、实例与配置加载；收到业务事件后写数据、发通知；
//! 定时任务与停用即时生效；配置里的凭据不外传。
//!
//! 触发点用一个只在测试里存在的插件验证；正式登记的插件按 `main.rs` 的装配接到下载器、站点与识别。

use mp_download::DownloaderRuntime;
use mp_message::Message;
use mp_plugin::{
    Form, Manifest, Plugin, PluginContext, PluginResult, Registration, Service, ServiceTrigger,
    Subscription,
};
use mp_runtime::event::{Event, EventType};

use super::*;

const COOKIE: &str = "plugin-cookie-000000";

static SAMPLE: Manifest = Manifest {
    desc: "验收用的插件",
    events: &[Subscription {
        event: EventType::SubscribeAdded,
        method: "on_added",
    }],
    ..Manifest::new("Sample", "验收插件", "1.0")
};

/// 测试用的插件加上正式登记的。
pub fn registrations(
    auth: &Arc<AuthService>,
    downloader: &DownloaderRuntime,
    chain: &ChainHandle,
) -> Vec<Registration> {
    let create = async |ctx, config: Map<String, Value>| {
        let enabled = config.get("enabled") == Some(&Value::Bool(true));
        PluginResult::Ok(Arc::new(Sample { ctx, enabled }) as Arc<dyn Plugin>)
    };
    let sample = Registration::new(&SAMPLE, create);
    let mut all = vec![sample];
    all.extend(crate::plugins::registrations(auth, downloader, chain, None));
    all
}

struct Sample {
    ctx: PluginContext,
    enabled: bool,
}

impl Plugin for Sample {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(Form::default()) })
    }

    fn services(&self) -> Vec<Service> {
        vec![Service {
            id: "Tidy".to_owned(),
            name: "验收服务".to_owned(),
            trigger: ServiceTrigger::Interval(SignedDuration::from_hours(6)),
            timeout: None,
        }]
    }

    fn run_service<'a>(&'a self, id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async move { self.ctx.save_data("ran", &json!(id)).await })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            let id = event.event_data["subscribe_id"].clone();
            self.ctx.save_data("added", &id).await?;
            let message = Message {
                title: Some("插件收到新订阅".into()),
                ..Message::default()
            };
            self.ctx.notify(message).await;
            Ok(())
        })
    }
}

impl App {
    async fn plugin(&self, method: &str, path: &str, token: &str, body: &Value) -> Value {
        self.http(method, &format!("/plugin/{path}"), token, &body.to_string())
            .await
    }

    /// 等后台加载结束。
    async fn plugins_ready(&self, token: &str) {
        let until = std::time::Instant::now() + PATIENCE;
        while self.plugin("GET", "runtime", token, &json!({})).await["data"]["ready"] != true {
            assert!(std::time::Instant::now() < until, "插件没有加载完");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn has_job(&self, id: &str) -> bool {
        self.scheduler
            .list()
            .iter()
            .any(|job| job.id.as_deref() == Some(id))
    }
}

async fn built_in_plugin() {
    let world = World::new("acceptance_plugins").await;
    let app = world.boot(start()).await;
    let token = app.admin().await;
    app.plugins_ready(&token).await;
    let none = json!({});
    let listed = app.plugin("GET", "?state=installed", &token, &none).await;
    assert_eq!(listed["data"], json!([]));
    let listed = app.plugin("GET", "?state=market", &token, &none).await;
    let listed = listed["data"].as_array().unwrap().iter();
    let mut listed: Vec<&str> = listed.filter_map(|item| item["id"].as_str()).collect();
    listed.sort_unstable();
    assert_eq!(listed, ["DownloadSiteTag", "Sample"]);
    assert!(!app.has_job("Sample_Tidy"));
    assert_eq!(app.count("plugininstance").await, 0);
    app.stop().await;

    // Python 版留下的安装清单与配置。
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '[\"Sample\"]'); \
         INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
         created_at, updated_at) VALUES ('Sample', 'Sample', false, true, \
         '{{\"enabled\": true, \"cookie\": \"{COOKIE}\"}}', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')"
    )))
    .execute(&app.pool)
    .await
    .unwrap();
    let app = world.boot(start()).await;
    let token = app.login().await;
    app.plugins_ready(&token).await;
    assert!(app.has_job("Sample_Tidy"));
    let id = app.subscribe(&token).await;
    let saved = format!(
        "SELECT EXISTS (SELECT 1 FROM plugindata WHERE key = 'added' AND value::text = '{id}')"
    );
    app.wait("插件收到订阅事件", &saved).await;
    app.run("Sample_Tidy").await;
    assert_eq!(app.count("plugindata").await, 2);
    assert!(app.bus.drain(Some(PATIENCE), false).await);
    assert!(app.state.messages().unwrap().settle(PATIENCE).await);
    let sent = app.http("GET", "/message/history", &token, "").await;
    assert!(sent.to_string().contains("插件收到新订阅"), "{sent}");

    // 停用立即生效，配置保留；凭据只在读配置时出现。
    let disable = json!({"enabled": false});
    let done = app
        .plugin("POST", "instance/Sample/enabled", &token, &disable)
        .await;
    assert_eq!(done["success"], true, "{done}");
    assert!(!app.has_job("Sample_Tidy"));
    let config = app.plugin("GET", "Sample", &token, &none).await;
    assert_eq!(config["data"]["cookie"], COOKIE);
    for text in [
        sent.to_string(),
        app.plugin("GET", "", &token, &none).await.to_string(),
    ] {
        assert!(!text.contains(COOKIE));
    }
    app.stop().await;
}

#[test]
fn an_installed_plugin_works_and_stops() {
    accept(built_in_plugin());
}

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
