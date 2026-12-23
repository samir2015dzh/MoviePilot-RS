//! 内置插件：站点数据统计（工单 #104），原 `jxxghp/MoviePilot-Plugins` 的 `SiteStatistic` 1.9.7（234c794）。
//!
//! 把 `siteuserdata` 里各站点每天的上传、下载等读数做成数据页与仪表盘；全部站点刷新完后发一条统计通知；另有一个接口刷新单个站点。
//! 读数由站点数据刷新（`mp-site-access` 的 `SiteData`）写入，这里只读。标识、表单、配置键与数据键 `last_notify` 同原插件，Python 版
//! 存下的配置与数据直接沿用，也能退回去。
//!
//! | 模块 | 内容 |
//! | --- | --- |
//! | `snapshot` | 每个站点用哪一天的读数、与哪一天比，哪些读数疑似舍入过 |
//! | `amount` | 单位换算与舍入 |
//! | `view` | 表单、数据页、仪表盘 |
//! | `notice` | 通知正文 |
//!
//! 用哪一天：每个启用的站点取自己最近一次成功的读数，不要求是今天；与前一天比，前一天没有或失败时再往前找，最多七天。增量因此可能
//! 跨了几天。
//!
//! # 与原插件不同
//!
//! 修正的（会得出错误的数字，或告诉调用方错误的结果）：
//!
//! | 原来的情形 | 现在 |
//! | --- | --- |
//! | 按名称对应站点，两个站点同名时拿对方的读数来减，通知与图表里还会少一个 | 同名时各用各的 |
//! | 同一站点同一天有两条读数时，合计里算两次 | 只算最新的一条；当天失败的那条也不算 |
//! | 通知按上传量去重：累计量约 9T 以上时，上传量相同的两个站点只剩一个，汇总里却有它 | 都列出来 |
//! | 接口刷新时没有登录成功，仍回“刷新成功”，其实什么都没有保存 | 回失败与原因 |
//!
//! 其他：
//!
//! - “立即运行一次”启动的是定时服务里的「站点数据刷新」，正在执行时不再重复；原插件另外刷新一遍，两边同时刷新会重复通知未读消息，
//!   还会留下同一天的两条读数。
//! - 接口只核对一次密钥，放在 `X-API-KEY` 头里也可以；原插件还要求在地址里再写一遍，否则回 422。
//! - 没有名称的站点显示域名；无穷与非数当作没有读数。原插件遇到时整页打不开。
//! - 日期按程序配置的时区。
//!
//! 照搬的：
//!
//! - 改了站点名称后，当天到再次刷新出新名称的读数之前没有增量。
//! - 上一次读数里只有一个方向是 0 时，图表不算这个方向的增量，通知仍把累计值当作增量（1.9.7 只改了图表）。
//! - 往前七天都没有成功的读数、前一天有失败的读数时，用失败的那条。
//! - 做种数带 `.0`；单位在整数边界上不进位（1048575 字节是 `1024.0K`）。

mod amount;
mod notice;
mod snapshot;
mod view;

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use mp_message::Message;
use mp_message::message::MTYPE_SITE;
use mp_plugin::{
    Api, ApiAuth, ApiReply, ApiRequest, Dashboard, Form, Manifest, Plugin, PluginContext,
    PluginResult, Registration, Subscription,
};
use mp_runtime::event::{BoxFuture, Event, EventType};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::{debug, info};

/// 登记信息。
pub static MANIFEST: Manifest = Manifest {
    desc: "站点统计数据图表。",
    icon: "statistic.png",
    author: "lightolly,jxxghp",
    author_url: "https://github.com/lightolly",
    order: 1,
    auth_level: 2,
    has_page: true,
    has_dashboard: true,
    events: &[Subscription {
        event: EventType::SiteRefreshed,
        method: "send_msg",
    }],
    apis: &[Api {
        path: "/refresh_by_domain",
        auth: ApiAuth::ApiKey,
    }],
    ..Manifest::new("SiteStatistic", "站点数据统计", "1.9.7")
};

/// 最近一次通知的记录，键与内容同原插件。
const LAST_NOTIFY: &str = "last_notify";
/// 保存配置后过多久“立即运行一次”。
const ONCE_DELAY: Duration = Duration::from_secs(3);

/// 刷新一个站点的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Refreshed {
    /// 没有这个站点，或站点认证不支持它。
    Unknown,
    /// 没有取到数据：站点没有对应的解析器（原因为空），或没有登录成功。
    Failed(String),
    /// 已保存的用户数据。
    Done(Map<String, Value>),
}

/// 插件要用的宿主能力。
pub trait SiteHost: Send + Sync {
    /// 当前时刻。
    fn now(&self) -> Timestamp;
    /// 刷新全部站点，等它结束；已经在刷新时不重复执行，返回 `false`。
    fn refresh_all(&self) -> BoxFuture<'_, bool>;
    /// 按域名刷新一个站点。调用方中途取消时也要刷新到底：未读消息已在站点标记已读。
    fn refresh<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, PluginResult<Refreshed>>;
}

struct Shared {
    pool: PgPool,
    host: Arc<dyn SiteHost>,
    /// 比较、发送与记录通知要连着做完，重载前后的两个对象也要互相排队。
    notifying: Mutex<()>,
}

/// 登记插件；`pool` 用来读取站点与用户数据。
#[must_use]
pub fn registration(pool: PgPool, host: Arc<dyn SiteHost>) -> Registration {
    let shared = Arc::new(Shared {
        pool,
        host,
        notifying: Mutex::default(),
    });
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

struct SiteStatistic {
    ctx: PluginContext,
    shared: Arc<Shared>,
    enabled: bool,
    /// `today`、`total` 或 `all`。
    dashboard: String,
    /// 空为不发送，`inc` 为增量，其余为累计值。
    notify: String,
}

/// 配置里的开关，按 Python 的真值判断。
fn flag(config: &Map<String, Value>, key: &str) -> bool {
    match config.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn choice(config: &Map<String, Value>, key: &str) -> String {
    let value = config.get(key).and_then(Value::as_str);
    value.unwrap_or_default().to_owned()
}

async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    mut config: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    if flag(&config, "onlyonce") {
        config.insert("onlyonce".to_owned(), json!(false));
        ctx.save_config(&config).await?;
        let (host, stopping) = (Arc::clone(&shared.host), ctx.clone());
        ctx.later("站点数据统计服务", ONCE_DELAY, async move {
            // 刷新由定时服务执行，停用插件时不用等它。
            tokio::select! {
                () = stopping.stopped() => {}
                started = host.refresh_all() => if !started {
                    info!("站点数据刷新正在执行，或定时服务没有运行，不重复启动");
                },
            }
            Ok(())
        });
    }
    let dashboard = match choice(&config, "dashboard_type") {
        kind if kind.is_empty() => "today".to_owned(),
        kind => kind,
    };
    Ok(Arc::new(SiteStatistic {
        ctx,
        shared,
        enabled: flag(&config, "enabled"),
        dashboard,
        notify: choice(&config, "notify_type"),
    }))
}

impl SiteStatistic {
    /// 全部站点刷新后发通知；内容与当天上一次相同的不再发。
    async fn send(&self) -> PluginResult<()> {
        debug!(
            "收到站点数据刷新事件，开始计算 {} 数据通知 ...",
            self.notify
        );
        let now = self
            .shared
            .host
            .now()
            .to_zoned_datetime(self.ctx.timezone());
        let today = now.strftime("%Y-%m-%d").to_string();
        let snapshot = snapshot::load(&self.shared.pool).await?;
        let increment = self.notify == "inc";
        let Some(notice) = notice::compose(&snapshot.sites, increment, &today) else {
            return Ok(());
        };
        let fingerprint = hex::encode(Sha256::digest(notice.text.as_bytes()));
        let [upload, download] = [notice.upload, notice.download].map(|b| amount::size(Some(b)));

        let _turn = self.shared.notifying.lock().await;
        let last = self.ctx.data(LAST_NOTIFY).await?.unwrap_or_default();
        if last["date"] == today
            && last["type"] == self.notify
            && last["fingerprint"] == fingerprint
        {
            info!(
                "站点数据统计通知内容未变化，跳过本次重复通知（{today}）：上传 {upload}，下载 {download}"
            );
            return Ok(());
        }
        let message = Message {
            mtype: Some(MTYPE_SITE.to_owned()),
            title: Some("站点数据统计".to_owned()),
            text: Some(notice.text),
            ..Message::default()
        };
        self.ctx.notify(message).await;
        let time = now.strftime("%H:%M:%S").to_string();
        let sent = json!({
            "date": today, "type": self.notify, "fingerprint": fingerprint, "time": time,
        });
        self.ctx.save_data(LAST_NOTIFY, &sent).await?;
        info!("站点数据统计通知发送完成（{today}），总上传 {upload}，总下载 {download}");
        Ok(())
    }
}

impl Plugin for SiteStatistic {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(view::form()) })
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(async { Ok(view::page(&snapshot::load(&self.shared.pool).await?)) })
    }

    fn dashboard<'a>(&'a self, _: &'a str) -> BoxFuture<'a, PluginResult<Option<Dashboard>>> {
        Box::pin(async {
            let snapshot = snapshot::load(&self.shared.pool).await?;
            Ok(Some(Dashboard {
                cols: Map::from_iter([("cols".to_owned(), json!(12))]),
                attrs: Map::new(),
                elements: view::dashboard(&snapshot, &self.dashboard),
            }))
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            // 单个站点刷新时也有这个事件，只处理全部刷新完的。
            if self.notify.is_empty() || event.event_data["site_id"] != "*" {
                return Ok(());
            }
            self.send().await
        })
    }

    fn call_api<'a>(&'a self, request: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
        Box::pin(async {
            let Some(domain) = request.get("domain") else {
                return Ok(ApiReply::Missing("domain"));
            };
            Ok(match self.shared.host.refresh(domain).await? {
                Refreshed::Unknown => ApiReply::fail(format!("站点 {domain} 不存在")),
                Refreshed::Failed(reason) if reason.is_empty() => {
                    ApiReply::fail(format!("站点 {domain} 刷新数据失败，未获取到数据"))
                }
                Refreshed::Failed(reason) => {
                    ApiReply::fail(format!("站点 {domain} 刷新数据失败：{reason}"))
                }
                Refreshed::Done(data) => ApiReply::Reply {
                    success: true,
                    message: format!("站点 {domain} 刷新成功"),
                    data: Value::Object(data),
                },
            })
        })
    }
}
