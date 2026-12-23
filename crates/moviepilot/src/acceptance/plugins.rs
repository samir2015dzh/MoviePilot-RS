//! 内置插件（工单 #98）：没装过的不运行；沿用 Python 留下的安装清单、实例与配置加载；收到业务事件后写数据、发通知；
//! 定时任务与停用即时生效；配置里的凭据不外传。
//!
//! 触发点用一个只在测试里存在的插件验证；正式登记的插件按 `main.rs` 的装配接到数据库与识别。

use mp_message::Message;
use mp_plugin::{
    Form, Manifest, Plugin, PluginContext, PluginResult, Registration, Service, ServiceTrigger,
    Subscription,
};
use mp_recognize::ChainHandle;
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
pub fn registrations(auth: &Arc<AuthService>, chain: &ChainHandle) -> Vec<Registration> {
    let create = async |ctx, config: Map<String, Value>| {
        let enabled = config.get("enabled") == Some(&Value::Bool(true));
        PluginResult::Ok(Arc::new(Sample { ctx, enabled }) as Arc<dyn Plugin>)
    };
    let mut all = vec![Registration::new(&SAMPLE, move |ctx, config| {
        create(ctx, config)
    })];
    all.extend(crate::plugins::registrations(auth, chain));
    for item in &mut all {
        // 验收不接站点资源，认证等级只有 1；等级不够时不加载由 `mp-plugin` 的测试验证。
        item.manifest = Box::leak(Box::new(Manifest {
            auth_level: 1,
            ..*item.manifest
        }));
    }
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
    assert_eq!(listed, ["Sample", "SubscribeGroup"]);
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
