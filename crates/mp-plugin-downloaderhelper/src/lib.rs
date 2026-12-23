//! 内置插件“下载器助手”（工单 #102，原插件 `DownloaderHelper` 4.0.9）。
//!
//! 给 qBittorrent 任务自动打标签、自动做种、自动删种，另有活动种子与实时速率两类仪表盘。标识与配置键和原插件相同，切换后接着用，
//! 也能退回 Python 版。只支持 qBittorrent：Transmission 的选项、标签页与仪表盘不再显示，旧配置里它的项原样留着，不影响加载。
//!
//! | 触发 | 标签 | 做种 | 删种 | Python |
//! | --- | --- | --- | --- | --- |
//! | 定时服务 `DownloaderHelperTimerService` | 是 | 是 | 丢失文件 | `__try_run` |
//! | “立即运行一次”（保存后 3 秒） | 是 | 是 | 丢失文件，插件总开关打开时 | `__async_try_run` |
//! | `DownloadAdded`，开了“监听下载事件” | 该任务 | 该任务 | 否 | `listen_download_added_event` |
//! | `DownloadFileDeleted`，开了“监听源文件事件”（3 秒后） | 否 | 否 | 源文件对应的任务 | `listen_download_file_deleted_event` |
//! | `DownloadDeleted`，开了“监听源文件事件”（3 秒后） | 否 | 否 | 同一份数据的辅种 | `listen_download_deleted_event` |
//!
//! 每一项还要该下载器的“任务开关”与对应开关都打开。同一时刻只跑一轮：定时与手动的遇到正在跑的就跳过，事件的排队等。
//!
//! # 自动删种
//!
//! 默认关闭。要删一个任务，下面三个开关必须都由所有者打开：插件总开关、该下载器的任务开关、该下载器的自动删种开关；由事件触发的还要
//! 打开“监听源文件事件”。
//!
//! ## 删除条件
//!
//! | 触发 | 任务状态 | 怎样算是这个任务 | 本机的数据文件 | 结果 |
//! | --- | --- | --- | --- | --- |
//! | 定时、立即运行 | `missingFiles`，相隔至少 10 分钟的两轮都是 | — | 已经没有 | 删任务，不删数据 |
//! | 源文件删除事件 | 已完成，或 `missingFiles` | 名称是源文件路径里的一级，而且源文件就是任务的内容路径或在它下面 | 已经没有 | 删任务；还有残留时连残留一起删 |
//! | 源文件删除事件，“提前删种” | 同上 | 同上 | 还有 | 删任务，不删数据 |
//! | 下载任务删除事件 | 同上 | 名称、总大小、数据路径都与事件里的某一个任务相同 | 已经没有 | 删任务；还有残留时连残留一起删 |
//!
//! 其余一律不删。所有情况还要同时满足：
//!
//! - 没有排除标签（本轮刚加上的标签也算）。
//! - 有正常的哈希、添加时间、保存路径与内容路径。路径按下载器的路径映射换成本机路径后，必须是绝对路径，不能是根目录，不能含 `..`。
//! - 事件触发的，任务要在事件发生 1 分钟以前就已添加；事件里的源文件现在确实不存在。
//! - 删除前重新查询一次这个任务，按新的状态、标签、路径与添加时间再判断一遍，文件也重新检查；查询失败、任务不在了、重新添加过，都不删。
//!
//! “已经没有”指：保存目录在本机存在、读得出来而且不是空的；内容路径不存在，或者里面只剩残留，即未下载完的 `*.!qB`、`.unwanted` 目录与空目录。
//! 读任何一级目录出错都按“还有”处理。符号链接本身算一个文件。文件直接放在保存目录里的任务（内容路径就是保存目录）分不清，不删。
//!
//! 每删一个都记日志：名称、哈希、原因、是否连数据一起删。看起来相关但不能确认的也记日志，写明为什么没有删。
//!
//! ## 原插件会误删的地方与改法
//!
//! 1. **丢失文件**：数据盘没挂上、掉线或下载器刚启动时，会有一批任务同时变成 `missingFiles`，原插件把它们全部删掉，连由别的任务的事件触发的
//!    运行也会删。现在只在定时与手动运行时处理；要相隔至少 10 分钟的两轮都丢失（中间恢复过、查询失败过、重启过都重新算），而且本机也
//!    看不到它的文件、保存目录可见且非空。一个下载器里丢失文件的任务超过总数的一成（至少按 3 个、至多按 10 个算），或者全部任务都丢失，就
//!    一个都不删，在网页上提醒一次，开了通知的再发一次通知。
//! 2. **源文件删除事件**：原插件只要路径在本机不存在就连数据一起删。现在要保存目录在本机可见、可读、非空。
//! 3. **同名任务**：原插件只比名称，保存目录不同的同名任务会一起删。现在还要数据路径相同。
//! 4. **下载任务删除事件**：原插件按名称加大小匹配，连数据一起删；整季的任务只删了一集的源文件，辅种会把其余各集的数据全删掉。
//!    现在要数据路径相同，而且数据文件确实已经没有。还有文件时不处理，由“事件删种策略”在源文件删除事件里决定。事件里没有路径的任务分不清，
//!    不删。事件里有几个任务（同一个哈希在几个下载器里）时原插件只看第一个，现在都看。
//! 5. **过时的判断**：原插件按几秒到几分钟前查到的列表删。现在删除前重新查询并重新判断；同一个事件重复投递时按第一次收到的时刻算，
//!    之后重新添加的同名任务不受影响。
//! 6. **匹配范围**：名称、路径都按原文逐级比较，`[`、`*` 没有特殊含义；空名称、空路径、不是哈希的编号（空文本、`all`）一律不处理。
//!
//! 另外两处也更严：原插件遇到移动中、出错、分配空间、启动校验、完成后校验的任务照删，现在不删；只有本机确实还有残留时才让下载器删数据，
//! 内容路径已经不存在时只删任务，这样即使路径映射配错、下载器那边其实还有文件，也不会丢数据。
//!
//! 代价是少删：保存目录里最后一个任务的文件删掉之后，目录是空的或者已被主程序清理，分不清是不是没挂载，任务会留着，要手动删。
//!
//! # 标签
//!
//! 只写三种标签：`BT` 或 `PT`、`站点标签前缀 + 站点名称或域名关键字`、非全选标签（默认“非全”）。标签不受排除标签限制（与原插件相同）。
//!
//! 只有两种情况会移除标签：
//!
//! | 移除什么 | 条件 |
//! | --- | --- |
//! | 站点标签的其他写法 | 设置了前缀；等于前缀加上同一站点的名称或域名关键字，而不是这次应有的；新标签已在任务上或刚添加成功 |
//! | 非全选标签 | 任务现在选了全部文件 |
//!
//! `TORRENT_TAG` 的各项、“已整理”、`BT`、`PT` 与排除标签在任何情况下都不移除；其余标签当作用户或别的插件的，也不移除。原插件还会移除不带前缀的
//! 站点名与域名关键字，那可能是用户自己写的，也是“下载任务分类与标签”（#99）没有设置前缀时写的，两边会反复改来改去，所以不再移除；
//! 没有设置前缀时完全不移除站点标签。
//!
//! 与 #99 同时处理一个下载器时：两边前缀相同，本插件不移除“前缀加站点名称”；本插件没有前缀而 #99 有，#99 会把不带前缀的站点名当作旧写法移除，
//! 所以本插件不添加它。#99 只移除不带前缀的站点名与剧名，不碰本插件的其他标签。
//!
//! # 自动做种
//!
//! 恢复已完成而且停着的任务（`pausedUP`、`stoppedUP`），有排除标签的除外。与原插件相同，用户手动停下的、达到分享率后停下的也会恢复；
//! 不想恢复的要加排除标签。
//!
//! # 与原插件其他不同
//!
//! - “立即运行一次”在插件总开关关着时仍然打标签、做种，但不删种。
//! - 先加新标签再移除旧标签。原插件先删后加，中途失败会丢标签。
//! - 单个任务失败只跳过它，连续 5 个失败才停止这个下载器；原插件一个失败就全部中止。原插件给没有 Tracker 的任务或 BT 任务移除非全选标签时会出错，
//!   使整个下载器的做种、删种都不执行，这里正常移除。
//! - 查询站点或 Tracker 失败时不打相应的标签。原插件查不到站点时会改用域名关键字。
//! - 没有哈希的 `DownloadAdded` 不处理，原插件会处理全部任务。
//! - 配置里数字、cron 写错时只忽略这一项，原插件会加载失败或没有定时服务。
//! - Tracker 地址里的账号不当作域名。
//!
//! 照搬的原有行为：没有 DHT、PeX、LSD 被禁用的记录就算 BT；匹配不到站点时用域名关键字；源文件删除事件 10 秒内共用一次查询结果；剩余空间 30 分钟查一次；
//! 仪表盘不列有排除标签的任务。

pub mod config;
mod dashboard;
mod disk;
pub mod fields;
mod form;
pub mod host;
mod removal;
mod run;
mod sites;
mod tagging;
mod torrent;

use std::collections::VecDeque;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_plugin::{
    Dashboard, DashboardMeta, Form, Manifest, Plugin, PluginContext, PluginResult, Registration,
    Service, ServiceTrigger, Subscription,
};
use mp_runtime::clock::Clock;
use mp_runtime::event::{BoxFuture, Event, EventKind, EventType};
use mp_runtime::scheduler::CronTrigger;
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

pub use form::form;
pub use removal::{MISSING_WAIT, missing_limit};

use config::Config;
use host::{Downloaders, Sites};
use removal::{Sightings, Trigger};
use run::Job;
use torrent::text;

/// 登记信息，照抄原插件。
pub static MANIFEST: Manifest = Manifest {
    desc: "自动标签、自动做种、自动删种。",
    icon: "https://raw.githubusercontent.com/hotlcc/MoviePilot-Plugins-Third/main/icons/DownloaderHelper.png",
    author: "hotlcc",
    author_url: "https://github.com/hotlcc",
    order: 66,
    auth_level: 1,
    has_dashboard: true,
    events: &[
        Subscription {
            event: EventType::DownloadAdded,
            method: "listen_download_added_event",
        },
        Subscription {
            event: EventType::DownloadFileDeleted,
            method: "listen_download_file_deleted_event",
        },
        Subscription {
            event: EventType::DownloadDeleted,
            method: "listen_download_deleted_event",
        },
    ],
    ..Manifest::new("DownloaderHelper", "下载器助手", "4.0.9")
};

/// 定时服务的标识。
pub const SERVICE: &str = "DownloaderHelperTimerService";
/// 一次性任务与删除事件等多久再执行。
pub const DELAY: Duration = Duration::from_secs(3);
/// 记住最近多少个删除事件的收到时刻。
const REMEMBERED_EVENTS: usize = 256;

/// 插件的业务依赖。
#[derive(Clone)]
pub struct Deps {
    /// 下载器。
    pub downloaders: Arc<dyn Downloaders>,
    /// 站点资源。
    pub sites: Arc<dyn Sites>,
    /// 主程序自己用的标签（`TORRENT_TAG`，逗号分隔），用到时才读。
    pub system_tags: Arc<dyn Fn() -> String + Send + Sync>,
    /// 时钟。
    pub clock: Arc<dyn Clock>,
    /// 一次性任务与删除事件等多久再执行，正式使用时为 [`DELAY`]。
    pub delay: Duration,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deps")
    }
}

/// 各次构造的插件对象共用的依赖与状态。
struct Shared {
    downloaders: Arc<dyn Downloaders>,
    sites: Arc<dyn Sites>,
    system_tags: Arc<dyn Fn() -> String + Send + Sync>,
    clock: Arc<dyn Clock>,
    delay: Duration,
    /// 正在运行。
    running: Mutex<()>,
    sightings: Sightings,
    listings: run::Listings,
    /// 最近的删除事件与第一次收到它的时刻。
    received: std::sync::Mutex<VecDeque<(String, Timestamp)>>,
}

impl Shared {
    /// 第一次收到这个事件的时刻；重复投递时不变。
    fn received_at(&self, event: &str) -> Timestamp {
        let mut received = self.received.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, at)) = received.iter().find(|(known, _)| known == event) {
            return *at;
        }
        let now = self.clock.now();
        received.push_back((event.to_owned(), now));
        if received.len() > REMEMBERED_EVENTS {
            received.pop_front();
        }
        now
    }
}

/// 登记本插件。
#[must_use]
pub fn registration(deps: Deps) -> Registration {
    let shared = Arc::new(Shared {
        downloaders: deps.downloaders,
        sites: deps.sites,
        system_tags: deps.system_tags,
        clock: deps.clock,
        delay: deps.delay,
        running: Mutex::default(),
        sightings: Sightings::default(),
        listings: run::Listings::default(),
        received: std::sync::Mutex::default(),
    });
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

struct DownloaderHelper(Arc<Inner>);

struct Inner {
    shared: Arc<Shared>,
    ctx: PluginContext,
    config: Config,
    spaces: dashboard::Spaces,
}

/// 按配置构造（Python `init_plugin`）。
async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    saved: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let mut fixed = config::fixed(&saved);
    let config = Config::from_map(&fixed);
    let once = config.run_once;
    if once {
        fixed.insert("run_once".to_owned(), false.into());
    }
    if fixed != saved
        && let Err(cause) = ctx.save_config(&fixed).await
    {
        error!("写回配置失败：{cause}");
    }
    let inner = Arc::new(Inner {
        shared,
        ctx,
        config,
        spaces: dashboard::Spaces::default(),
    });
    if once {
        if inner.any_task() {
            let again = Arc::clone(&inner);
            let delay = inner.shared.delay;
            inner.ctx.later("立即运行一次", delay, async move {
                again.round().await;
                info!("立即运行一次完成");
                Ok(())
            });
        } else {
            warn!("任务配置无效，立即运行一次未执行");
        }
    }
    Ok(Arc::new(DownloaderHelper(inner)))
}

impl Inner {
    /// 有没有启用任何一个下载器的任务。
    fn any_task(&self) -> bool {
        let configs = self.shared.downloaders.configs();
        configs.iter().any(|conf| {
            let name = conf.name.as_deref().unwrap_or_default();
            conf.is_enabled() && self.config.task(name).active()
        })
    }

    /// 定时或手动运行一轮；正在运行时跳过。
    async fn round(&self) {
        let Ok(_running) = self.shared.running.try_lock() else {
            info!("已有进行中的任务，本次不执行");
            return;
        };
        if !self.config.enabled {
            info!("插件没有启用，这一次只打标签、做种，不删种");
        }
        let job = Job {
            tagging: true,
            seeding: true,
            delete: self.config.enabled,
            only: None,
            trigger: Trigger::Round,
        };
        run::run(&self.ctx, &self.shared, &self.config, &job).await;
    }

    /// 执行由事件触发的一次；正在运行时等它结束。
    async fn wait_and_run(&self, job: &Job) {
        let _running = self.shared.running.lock().await;
        run::run(&self.ctx, &self.shared, &self.config, job).await;
    }

    async fn added(&self, data: &Value) {
        let hash = text(data, "hash");
        if hash.is_empty() {
            warn!("下载添加事件没有任务哈希，忽略事件");
            return;
        }
        let job = Job {
            tagging: true,
            // 辅种跳过校验添加进来时已经完成，但停着。
            seeding: true,
            delete: false,
            only: Some(hash),
            trigger: Trigger::Round,
        };
        self.wait_and_run(&job).await;
    }

    /// 由删除事件得到要做的事；事件信息不全时为 `None`。
    fn deletion(&self, kind: &EventKind, event: &Event) -> Option<Trigger> {
        let data = &event.event_data;
        let at = self.shared.received_at(&event.event_id);
        if *kind == EventKind::Broadcast(EventType::DownloadFileDeleted) {
            let src = text(data, "src");
            return (!src.is_empty()).then_some(Trigger::SourceFile { src, at });
        }
        let tasks = data.get("torrents").and_then(Value::as_array)?;
        let tasks: Vec<Value> = tasks
            .iter()
            .filter(|task| task.is_object())
            .cloned()
            .collect();
        (!tasks.is_empty()).then_some(Trigger::TaskDeleted { tasks, at })
    }
}

/// 定时服务；没有填写或写错 cron 时没有。
#[must_use]
pub fn service(config: &Config, tz: TimeZone) -> Option<Service> {
    if config.cron.is_empty() {
        return None;
    }
    match CronTrigger::from_crontab(&config.cron, tz) {
        Ok(cron) => Some(Service {
            id: SERVICE.to_owned(),
            name: format!("{}定时服务", MANIFEST.name),
            trigger: ServiceTrigger::Crontab(cron),
            timeout: None,
        }),
        Err(cause) => {
            error!("定时执行周期 {} 无效：{cause}", config.cron);
            None
        }
    }
}

impl Plugin for DownloaderHelper {
    fn enabled(&self) -> bool {
        let config = &self.0.config;
        let runs = !config.cron.is_empty() || config.listen_download || config.listen_source_file;
        let widgets = config.active_widget.enabled || config.speed_widget.enabled;
        config.enabled && (widgets || (runs && self.0.any_task()))
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        let configs = self.0.shared.downloaders.configs();
        let names: Vec<String> = configs.into_iter().filter_map(|conf| conf.name).collect();
        Box::pin(async move { Ok(form(&names)) })
    }

    fn dashboards(&self) -> Option<Vec<DashboardMeta>> {
        Some(dashboard::metas(&self.0.shared, &self.0.config))
    }

    fn dashboard<'a>(&'a self, key: &'a str) -> BoxFuture<'a, PluginResult<Option<Dashboard>>> {
        Box::pin(async move {
            let inner = &self.0;
            if !self.enabled() {
                return Ok(None);
            }
            let tz = inner.ctx.timezone();
            Ok(dashboard::show(&inner.shared, &inner.config, &inner.spaces, &tz, key).await)
        })
    }

    fn services(&self) -> Vec<Service> {
        service(&self.0.config, self.0.ctx.timezone())
            .into_iter()
            .collect()
    }

    fn run_service<'a>(&'a self, _: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            self.0.round().await;
            Ok(())
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            let inner = &self.0;
            let kind = &event.event_type;
            if *kind == EventKind::Broadcast(EventType::DownloadAdded) {
                if inner.config.listen_download {
                    inner.added(&event.event_data).await;
                }
                return Ok(());
            }
            if !inner.config.listen_source_file {
                return Ok(());
            }
            let Some(trigger) = inner.deletion(kind, event) else {
                warn!("删除事件的信息不全，忽略事件");
                return Ok(());
            };
            let job = Job {
                tagging: false,
                seeding: false,
                delete: true,
                only: None,
                trigger,
            };
            let again = Arc::clone(inner);
            inner
                .ctx
                .later("处理删除事件", inner.shared.delay, async move {
                    again.wait_and_run(&job).await;
                    info!("删除事件处理完成");
                    Ok(())
                });
            Ok(())
        })
    }
}
