//! 测试替身插件，与 `scripts/export_plugin_contract.py` 里的合成插件等价。

use std::sync::Arc;

use jiff::SignedDuration;
use mp_message::Message;
use mp_plugin::{
    Api, ApiAuth, ApiReply, ApiRequest, Asset, Command, Dashboard, DashboardMeta, Form, Manifest,
    Plugin, PluginContext, PluginError, PluginResult, Registration, Service, ServiceTrigger,
    Subscription,
};
use mp_runtime::event::{BoxFuture, Event, EventKind, EventType};
use mp_runtime::scheduler::CronTrigger;
use serde_json::{Map, Value, json};

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn flag(config: &Map<String, Value>, key: &str) -> bool {
    config.get(key).and_then(Value::as_bool).unwrap_or_default()
}

fn crontab(expr: &str, ctx: &PluginContext) -> Option<ServiceTrigger> {
    let cron = CronTrigger::from_crontab(expr, ctx.timezone()).ok()?;
    Some(ServiceTrigger::Crontab(cron))
}

// ---------------------------------------------------------------------------
// Alpha：用到全部触发点
// ---------------------------------------------------------------------------

pub static ALPHA: Manifest = Manifest {
    desc: "契约用的合成插件",
    icon: "alpha.png",
    author: "contract",
    author_url: "https://example.invalid/contract",
    order: 5,
    has_page: true,
    has_dashboard: true,
    events: &[
        Subscription {
            event: EventType::PluginAction,
            method: "on_action",
        },
        Subscription {
            event: EventType::DownloadDeleted,
            method: "on_site",
        },
        Subscription {
            event: EventType::SiteRefreshed,
            method: "on_site",
        },
    ],
    commands: &[
        Command {
            cmd: "/alpha_run",
            desc: "运行合成甲",
            category: "合成",
            event: EventType::PluginAction,
            action: "alpha_run",
        },
        Command {
            cmd: "/alpha_more",
            desc: "更多",
            category: "",
            event: EventType::PluginAction,
            action: "alpha_more",
        },
    ],
    apis: &[
        Api {
            path: "/ping",
            auth: ApiAuth::ApiKey,
        },
        Api {
            path: "/touch",
            auth: ApiAuth::Bearer,
        },
    ],
    assets: &[
        Asset {
            path: "dist/app.js",
            bytes: "console.log('甲');\n".as_bytes(),
        },
        Asset {
            path: "dist/chunk.mjs",
            bytes: b"export {};\n",
        },
        Asset {
            path: "dist/site.css",
            bytes: b"a{color:red}\n",
        },
        Asset {
            path: "logo.svg",
            bytes: b"<svg/>\n",
        },
        Asset {
            path: "data.unknownext",
            bytes: "原始数据\n".as_bytes(),
        },
    ],
    ..Manifest::new("Alpha", "合成甲", "1.2.3")
};

struct Alpha {
    ctx: PluginContext,
    config: Map<String, Value>,
}

impl Alpha {
    async fn create(
        ctx: PluginContext,
        config: Map<String, Value>,
    ) -> PluginResult<Arc<dyn Plugin>> {
        let this = Self { ctx, config };
        this.count("inits").await?;
        Ok(Arc::new(this))
    }

    async fn count(&self, key: &str) -> PluginResult<()> {
        let count = self.ctx.data(key).await?;
        let count = count.and_then(|count| count.as_i64()).unwrap_or_default();
        self.ctx.save_data(key, &json!(count + 1)).await
    }
}

impl Plugin for Alpha {
    fn enabled(&self) -> bool {
        flag(&self.config, "enabled")
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async {
            Ok(Form {
                conf: vec![json!({"component": "VForm", "content": [{
                    "component": "VSwitch",
                    "props": {"model": "enabled", "label": "启用插件"},
                }]})],
                model: object(json!({"enabled": false, "cron": "*/5 * * * *", "cookie": ""})),
            })
        })
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(async {
            let works = self.ctx.data("works").await?.unwrap_or(json!(0));
            Ok(vec![
                json!({"component": "div", "text": format!("执行 {works} 次")}),
            ])
        })
    }

    fn dashboards(&self) -> Option<Vec<DashboardMeta>> {
        let entry = |key: &str, name: &str| DashboardMeta {
            name: name.into(),
            key: key.into(),
        };
        Some(vec![entry("speed", "速度"), entry("none", "空")])
    }

    fn dashboard<'a>(&'a self, key: &'a str) -> BoxFuture<'a, PluginResult<Option<Dashboard>>> {
        Box::pin(async move {
            let title = if key.is_empty() { "默认" } else { key };
            Ok((key != "none").then(|| Dashboard {
                cols: object(json!({"cols": 12, "md": 6})),
                attrs: object(json!({"refresh": 10, "title": title})),
                elements: vec![json!({"component": "VCard", "text": key})],
            }))
        })
    }

    fn services(&self) -> Vec<Service> {
        let cron = self.config.get("cron").and_then(Value::as_str);
        let service = |id: String, name: String, trigger| Service {
            id,
            name,
            trigger,
            timeout: None,
        };
        let mut services = Vec::new();
        if let Some(trigger) = crontab(cron.unwrap_or("*/5 * * * *"), &self.ctx) {
            services.push(service("AlphaCron".into(), "合成甲定时".into(), trigger));
        }
        let every = ServiceTrigger::Interval(SignedDuration::from_mins(90));
        services.push(service("AlphaEvery".into(), "合成甲间隔".into(), every));
        for hour in ["9", "21"] {
            let fields = [("hour", hour), ("minute", "5")];
            if let Ok(daily) = CronTrigger::from_fields(&fields, self.ctx.timezone()) {
                services.push(service(
                    format!("AlphaDaily|{hour}:05"),
                    format!("合成甲每日 {hour}"),
                    ServiceTrigger::Daily(daily),
                ));
            }
        }
        services
    }

    fn run_service<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            self.count("works").await?;
            self.ctx
                .notify(Message {
                    mtype: Some("插件".into()),
                    title: Some("【合成甲】".into()),
                    text: Some("执行完成".into()),
                    ..Message::default()
                })
                .await;
            Ok(())
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            if event.event_type != EventKind::Broadcast(EventType::PluginAction) {
                let sites = self.ctx.data("sites").await?;
                let mut sites = sites
                    .and_then(|sites| sites.as_array().cloned())
                    .unwrap_or_default();
                sites.push(event.event_data["site_id"].clone());
                return self.ctx.save_data("sites", &json!(sites)).await;
            }
            if event.event_data["action"] != "alpha_run" {
                return Ok(());
            }
            let fields = event.event_data.as_object().into_iter().flatten();
            let seen: Map<String, Value> = fields
                .map(|(key, value)| {
                    let text = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    (key.clone(), json!((!value.is_null()).then_some(text)))
                })
                .collect();
            self.ctx
                .save_data("last_action", &Value::Object(seen))
                .await
        })
    }

    fn call_api<'a>(&'a self, request: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
        Box::pin(async {
            if request.path == "/ping" {
                return Ok(match request.get("domain") {
                    Some(domain) => ApiReply::ok(format!("已收到 {domain}")),
                    None => ApiReply::Missing("domain"),
                });
            }
            let key = request.get("key").unwrap_or("touched");
            self.ctx.save_data(key, &json!(true)).await?;
            Ok(ApiReply::fail("没有可处理的内容"))
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            let _ = self.count("stops").await;
        })
    }
}

// ---------------------------------------------------------------------------
// Beta：每个方法都出错
// ---------------------------------------------------------------------------

pub static BETA: Manifest = Manifest {
    desc: "每个方法都出错",
    icon: "https://example.invalid/beta.png",
    author: "contract,other",
    author_url: "https://example.invalid/other",
    order: 1,
    has_page: true,
    has_dashboard: true,
    events: &[Subscription {
        event: EventType::DownloadDeleted,
        method: "on_site",
    }],
    ..Manifest::new("Beta", "合成乙", "0.1")
};

struct Beta(PluginContext);

fn broken<T: Send + 'static>(text: &'static str) -> BoxFuture<'static, PluginResult<T>> {
    Box::pin(async move { Err(PluginError::new(text)) })
}

impl Plugin for Beta {
    fn enabled(&self) -> bool {
        true
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        broken("表单坏了")
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        broken("数据页坏了")
    }

    fn dashboard<'a>(&'a self, _key: &'a str) -> BoxFuture<'a, PluginResult<Option<Dashboard>>> {
        broken("仪表盘坏了")
    }

    fn services(&self) -> Vec<Service> {
        crontab("30 4 * * *", &self.0)
            .map(|trigger| Service {
                id: "BetaBroken".into(),
                name: "合成乙出错".into(),
                trigger,
                timeout: None,
            })
            .into_iter()
            .collect()
    }

    fn run_service<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        broken("任务坏了")
    }

    fn on_event<'a>(&'a self, _event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        broken("事件坏了")
    }
}

// ---------------------------------------------------------------------------
// Gamma 与 Delta：最少的实现；`boom` 时初始化失败
// ---------------------------------------------------------------------------

pub static GAMMA: Manifest = Manifest {
    desc: "按配置初始化失败",
    icon: "plain.png",
    author: "contract",
    author_url: "https://example.invalid/contract",
    order: 3,
    ..Manifest::new("Gamma", "合成丙", "2.0")
};

pub static DELTA: Manifest = Manifest {
    desc: "需要更高的认证等级",
    icon: "plain.png",
    author: "contract",
    author_url: "https://example.invalid/contract",
    order: 2,
    auth_level: 2,
    ..Manifest::new("Delta", "合成丁", "2.0")
};

struct Plain(Map<String, Value>);

impl Plugin for Plain {
    fn enabled(&self) -> bool {
        flag(&self.0, "enabled")
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async {
            Ok(Form {
                conf: Vec::new(),
                model: object(json!({"enabled": false})),
            })
        })
    }
}

async fn plain(_ctx: PluginContext, config: Map<String, Value>) -> PluginResult<Arc<dyn Plugin>> {
    if flag(&config, "boom") {
        return Err(PluginError::new("配置有误"));
    }
    Ok(Arc::new(Plain(config)))
}

/// 契约用的登记表。
pub fn registrations() -> Vec<Registration> {
    vec![
        Registration::new(&ALPHA, Alpha::create),
        Registration::new(&BETA, |ctx, _| async {
            let plugin: Arc<dyn Plugin> = Arc::new(Beta(ctx));
            Ok(plugin)
        }),
        Registration::new(&GAMMA, plain),
        Registration::new(&DELTA, plain),
    ]
}
