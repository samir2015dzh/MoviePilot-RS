//! 内置插件“订阅规则自动填充”（工单 #100，原插件 `SubscribeGroup` 3.0.0）。
//!
//! 标识、配置键与 `history`、`history_handle` 数据和原插件相同，切换后接着用，也能退回 Python 版。
//!
//! # 什么时候填
//!
//! ## 添加订阅之后（`SubscribeAdded`，电影、电视剧都处理）
//!
//! 打开“二级分类自定义填充”、分类有对应规则、订阅还在时，逐个字段判断：
//!
//! | 字段当前的内容 | 处理 |
//! | --- | --- |
//! | 空 | 写规则的值 |
//! | 与规则的值相同 | 不变 |
//! | 与默认订阅设置里的值相同 | 换成规则的值 |
//! | 其他：添加订阅时自己填的 | 保留（原插件覆盖） |
//! | 与事件里带的新增时的值不同：之后又改过，包括清空 | 保留（原插件覆盖） |
//!
//! 自己填的值恰好与默认订阅设置相同时分不出来，会换成规则的值。
//!
//! ## 添加下载之后（`DownloadAdded`，只处理电视剧）
//!
//! 打开“种子下载自定义填充”、有下载历史与媒体身份、这部剧没有处理过时，找到同身份的订阅（下载的是单独一季时只找这一季），
//! 逐个字段判断：勾选了、订阅里空着、种子有这项信息、写进去的规则能匹配到这个种子（站点则要在订阅站点范围内），全部满足才写。
//! 已有内容的一律不动。写过任何一个订阅，这部剧就记为已处理，后面的下载不再填。
//!
//! # 重复投递
//!
//! 事件可能投递多次。值都是由规则或种子信息整个算出来的，不在已有内容后面拼接；判断与写入在同一个行锁里，订阅、已处理标记与历史
//! 在同一个事务里提交，中途停机不会只写一半。添加下载用原插件的 `history_handle`，添加订阅另存 `subscribe_handle`（原插件没有这一项，会忽略），重复的事件也不再记历史。
//!
//! # 只改数据
//!
//! 与原插件相同，写回不发 `SubscribeModified` 事件，不触发重新搜索，不会与监听订阅修改的插件（#101 同步识别词）来回触发。
//! 差别是订阅活动里会多一条修改记录，原插件不记。
//!
//! # 与原插件有意不同
//!
//! - 二级分类规则不覆盖自己填写的字段，见上表；配置页上“会强制覆盖”的说明随之改了。
//! - 没有写入任何字段时不记历史，原插件会记一条空的。
//! - 由种子信息写成的规则先用主程序的过滤逻辑检查能不能匹配这个种子。原插件直接写识别结果，`DV.HDR` 会写成 `HDR DV`，
//!   `ANi&LoliHouse` 写成 `ANi@LoliHouse`，之后一个资源都匹配不到。这里换成能匹配的写法，都不行就不填；特殊字符转义。
//! - 规则里写错的正则、不存在的站点和规则组记日志后跳过；规则组名称去掉两边的空格，重复的站点只写一次。
//! - 站点名在添加订阅时才查，改了站点不用重新保存配置。
//! - `{name}` 没有年份时只写名称，原插件写成 `名称 (None)`。
//! - 原插件 2.x 按 TMDB 编号记的已处理项也认。
//! - 识别不到媒体时返回错误，由事件框架按投递方式决定是否重试。
//! - 数据页遇到写坏的历史不报错。
//!
//! 照搬的原有行为：已处理按剧记，不分季，后面的季不再填；同身份的订阅不分用户、不分状态都填；历史不设上限；添加订阅后的第一次
//! 搜索可能早于规则写入；剧名里有 `/` 时 `{name}` 会成为两级目录。

pub mod config;
pub mod fill;
mod form;
pub mod history;
pub mod host;
mod notice;
pub mod pattern;

use std::sync::Arc;

use mp_plugin::{Form, Manifest, Plugin, PluginContext, PluginResult, Registration, Subscription};
use mp_runtime::event::{BoxFuture, Event, EventKind, EventType};
use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

pub use form::form;

use config::Config;
use host::Categories;
use notice::{DOWNLOAD_HANDLED, HISTORY, Notice};

/// 登记信息，照抄原插件。
pub static MANIFEST: Manifest = Manifest {
    desc: "电视剧下载后自动添加官组等信息到订阅；添加订阅后根据二级分类名称自定义订阅规则。",
    icon: "teamwork.png",
    author: "thsrite",
    author_url: "https://github.com/thsrite",
    order: 26,
    auth_level: 2,
    has_page: true,
    events: &[
        Subscription {
            event: EventType::SubscribeAdded,
            method: "subscribe_notice",
        },
        Subscription {
            event: EventType::DownloadAdded,
            method: "download_notice",
        },
    ],
    ..Manifest::new("SubscribeGroup", "订阅规则自动填充", "3.0.0")
};

/// 插件的业务依赖。
#[derive(Clone)]
pub struct Deps {
    /// 主库连接池。
    pub pool: PgPool,
    /// 媒体识别。
    pub categories: Arc<dyn Categories>,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deps")
    }
}

/// 各次构造的插件对象共用的依赖与锁。
struct Shared {
    pool: PgPool,
    categories: Arc<dyn Categories>,
    /// 正在写订阅与插件数据：历史与标记都是读出来改完再存。
    writing: Mutex<()>,
}

/// 登记本插件。
#[must_use]
pub fn registration(deps: Deps) -> Registration {
    let shared = Arc::new(Shared {
        pool: deps.pool,
        categories: deps.categories,
        writing: Mutex::default(),
    });
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

struct SubscribeGroup(Notice);

/// 按配置构造（Python `init_plugin`）。
async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    saved: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let config = Config::parse(&saved);
    for problem in &config.problems {
        warn!("{problem}");
    }
    if !config.rules.is_empty() {
        info!("获取到二级分类自定义配置 {} 个", config.rules.len());
    }
    if config.clear || config.clear_handle {
        let writing = shared.writing.lock().await;
        if let Err(cause) = clear(&ctx, &config).await {
            error!("清理记录失败：{cause}");
        }
        drop(writing);
    }
    Ok(Arc::new(SubscribeGroup(Notice {
        shared,
        ctx,
        config: Arc::new(config),
    })))
}

/// 清理记录，并把开关复位。
async fn clear(ctx: &PluginContext, config: &Config) -> PluginResult<()> {
    if config.clear_handle {
        ctx.delete_data(DOWNLOAD_HANDLED).await?;
        info!("已处理历史清理完成");
    }
    if config.clear {
        ctx.delete_data(HISTORY).await?;
        info!("历史记录清理完成");
    }
    ctx.save_config(&config.cleared()).await
}

impl Plugin for SubscribeGroup {
    fn enabled(&self) -> bool {
        self.0.config.enabled || self.0.config.category
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(form()) })
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(async { Ok(history::page(self.0.ctx.data(HISTORY).await?)) })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            match event.event_type {
                EventKind::Broadcast(EventType::SubscribeAdded) => {
                    self.0.subscribed(&event.event_data).await
                }
                EventKind::Broadcast(EventType::DownloadAdded) => {
                    self.0.downloaded(&event.event_data).await
                }
                _ => Ok(()),
            }
        })
    }
}
