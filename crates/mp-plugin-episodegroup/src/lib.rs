//! 占位
mod config;
mod debounce;
mod form;
pub mod host;
mod image;
mod item;
mod local;
mod page;
mod plan;
mod record;
mod scrape;
mod series;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mp_downloader::pyfmt::py_str;
use mp_message::Message;
use mp_message::message::MTYPE_MANUAL;
use mp_meta::MediaType;
use mp_plugin::{
    Api, ApiAuth, ApiReply, ApiRequest, Form, Manifest, Plugin, PluginContext, PluginResult,
    Registration, Subscription,
};
use mp_runtime::event::{BoxFuture, Event, EventType};
use mp_scrape::ScrapeStorage;
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedMutexGuard, oneshot};
use tokio::time::Instant;
use tracing::{error, info, warn};

pub use config::{Config, ImageMode};
pub use form::form;
pub use page::page;

use debounce::{Debounce, Due};
use host::{EpisodeGroups, HostSettings, MediaServers};
use record::{CHOSEN, GROUPS, MEDIA, Media};
use scrape::{Report, Scraper};

/// 登记信息，照抄原插件。
pub static MANIFEST: Manifest = Manifest {
    desc: "从TMDB剧集组刮削季集的实际顺序。",
    icon: "Element_A.png",
    author: "叮叮当",
    author_url: "https://github.com/cikezhu",
    order: 29,
    auth_level: 1,
    has_page: true,
    events: &[Subscription {
        event: EventType::TransferComplete,
        method: "scrap_rt",
    }],
    apis: &[
        Api {
            path: DELETE,
            auth: ApiAuth::Superuser,
        },
        Api {
            path: START,
            auth: ApiAuth::Superuser,
        },
    ],
    ..Manifest::new("EpisodeGroupMeta", "TMDB剧集组刮削", "3.2.5")
};

const DELETE: &str = "/delete_media_database";
const START: &str = "/start_rt";
/// 系统消息的标题。
const ALERT_TITLE: &str = "剧集组刮削";
const DONE: &str = "刮削剧集组, 执行成功!";
const BUSY: &str = "正在刮削中，请稍等!";

/// 插件的业务依赖。
#[derive(Clone)]
pub struct Deps {
    /// TMDB 剧集组。
    pub groups: Arc<dyn EpisodeGroups>,
    /// 媒体服务器。
    pub servers: Arc<dyn MediaServers>,
    /// 媒体目录所在的存储。
    pub storage: Arc<dyn ScrapeStorage>,
    /// 主程序设置，用到时才读，改了就生效。
    pub settings: Arc<dyn Fn() -> HostSettings + Send + Sync>,
    /// 图片先写到这个目录再移过去。
    pub temp_dir: PathBuf,
    /// 手动执行时接口最多等多久；还没有做完就先应答，结果看系统消息。
    pub reply_within: Duration,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deps")
    }
}

/// 各次构造的插件对象共用的依赖与锁。
struct Shared {
    groups: Arc<dyn EpisodeGroups>,
    servers: Arc<dyn MediaServers>,
    storage: Arc<dyn ScrapeStorage>,
    settings: Arc<dyn Fn() -> HostSettings + Send + Sync>,
    temp_dir: PathBuf,
    reply_within: Duration,
    /// 各部剧的锁：同一部剧同时只有一个在刮削，改了配置也一样。
    running: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 改写一条数据要先读再写，期间不能有别人写。
    records: tokio::sync::Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// 一部剧的锁；没有人用的顺便清掉。
    fn running(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut running = lock(&self.running);
        running.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(running.entry(key.to_owned()).or_default())
    }

    /// 改写一部剧的数据；已经删掉的不重建。
    async fn edit_record(
        &self,
        ctx: &PluginContext,
        media: &Media,
        edit: impl FnOnce(&mut Map<String, Value>) + Send,
    ) -> PluginResult<()> {
        let _guard = self.records.lock().await;
        let key = media.key();
        let saved = ctx.data(&key).await?;
        let Some(mut saved) = saved.as_ref().and_then(record::decode) else {
            return Ok(());
        };
        edit(&mut saved);
        ctx.save_data(&key, &saved.into()).await
    }
}

/// 登记本插件。
#[must_use]
pub fn registration(deps: Deps) -> Registration {
    let shared = Arc::new(Shared {
        groups: deps.groups,
        servers: deps.servers,
        storage: deps.storage,
        settings: deps.settings,
        temp_dir: deps.temp_dir,
        reply_within: deps.reply_within,
        running: Mutex::default(),
        records: tokio::sync::Mutex::default(),
    });
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

/// 一部待刮削的剧。
#[derive(Clone)]
struct Task {
    media: Media,
    groups: Vec<Value>,
}

struct EpisodeGroupMeta(Arc<Inner>);

struct Inner {
    shared: Arc<Shared>,
    ctx: PluginContext,
    config: Arc<Config>,
    /// 等着执行的剧；改配置后重新开始，与原插件相同。
    debounce: Mutex<Debounce<Task>>,
    /// 手动模式下提醒过的剧集组。
    notified: Mutex<HashMap<String, String>>,
}

/// 按配置构造（Python `init_plugin`）。
async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    saved: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let config = Config::from_map(&saved);
    if let Err(cause) = migrate(&shared, &ctx).await {
        warn!("迁移待处理媒体身份失败：{cause}");
    }
    let debounce = Debounce::new(config.delay, config.max_wait);
    let inner = Inner {
        shared,
        ctx,
        config: Arc::new(config),
        debounce: Mutex::new(debounce),
        notified: Mutex::default(),
    };
    Ok(Arc::new(EpisodeGroupMeta(Arc::new(inner))))
}

/// 旧数据换成统一的媒体身份；新键已有数据时只删掉旧的。
async fn migrate(shared: &Shared, ctx: &PluginContext) -> PluginResult<()> {
    let _guard = shared.records.lock().await;
    let records = ctx.all_data().await?;
    for (key, value) in &records {
        let Some((new_key, value)) = record::migrate(key, value) else {
            continue;
        };
        if new_key == *key || !records.contains_key(&new_key) {
            ctx.save_data(&new_key, &value).await?;
        }
        if new_key != *key {
            ctx.delete_data(key).await?;
        }
    }
    Ok(())
}

/// 还没有执行完就中断（出错、停用）时丢掉状态，后面的入库才能重新开始。
struct Running<'a> {
    inner: &'a Inner,
    key: &'a str,
    finished: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.finished {
            lock(&self.inner.debounce).discard(self.key);
        }
    }
}

impl Inner {
    fn scraper(&self) -> Scraper {
        Scraper {
            shared: Arc::clone(&self.shared),
            ctx: self.ctx.clone(),
            config: Arc::clone(&self.config),
        }
    }

    async fn notify(&self, title: &str, task: &Task, more: &str) {
        if !self.config.notify {
            return;
        }
        let year = Some(task.media.year.as_str()).filter(|year| !year.is_empty());
        let text = format!(
            "媒体名称：{}\n发行年份: {}\n剧集组数: {}{more}",
            task.media.title,
            year.unwrap_or("None"),
            task.groups.len()
        );
        let message = Message {
            mtype: Some(MTYPE_MANUAL.into()),
            title: Some(title.into()),
            text: Some(text),
            ..Message::default()
        };
        self.ctx.notify(message).await;
    }

    /// 整理完成（Python `scrap_rt`）：记下剧集组，自动模式等入库告一段落再刮削。重复投递只是多等一会儿。
    async fn transferred(self: &Arc<Self>, event: &Value) {
        let fields = event.get("mediainfo").and_then(Value::as_object);
        let meta = event.get("meta").is_some_and(|meta| !meta.is_null());
        let Some(fields) = fields.filter(|_| meta) else {
            return;
        };
        let title = Media::new("", fields).title;
        let kind = fields.get("type").and_then(Value::as_str);
        if kind.and_then(MediaType::from_zh) != Some(MediaType::Tv) {
            warn!("{title} 非TV类型, 无需处理");
            return;
        }
        let Some(id) = record::tmdb_id(fields) else {
            warn!("{title} 没有有效的 TMDB 媒体身份, 无需处理");
            return;
        };
        if !self.config.allowlist.is_empty() && !self.config.allowlist.contains(&title) {
            warn!("{title} 不在白名单, 无需处理");
            return;
        }
        let Ok(number) = id.parse() else {
            error!("{title} 的 TMDB 编号不是数字");
            return;
        };
        let groups = match self.shared.groups.groups(number).await {
            Ok(groups) if groups.is_empty() => {
                warn!("{title} 没有剧集组, 无需处理");
                return;
            }
            Ok(groups) => groups,
            Err(reason) => {
                error!("{title} 查询剧集组失败：{reason}");
                return;
            }
        };
        let media = Media::new(&id, fields);
        info!("{} 剧集组数量: {}", media.name(), groups.len());
        let task = Task { media, groups };
        if let Err(cause) = self.save(&task, fields).await {
            error!("{title} 写入待处理数据失败：{cause}");
            return;
        }
        info!("写入待处理数据 - ok");
        if !self.config.autorun {
            warn!("{title} 未勾选自动刮削, 无需处理");
            if self.config.notify && self.is_new(&task) {
                self.notify("【待手动处理的剧集组】", &task, "").await;
            }
            return;
        }
        let key = task.media.key();
        let added = lock(&self.debounce).submit(&key, task, Instant::now());
        if added {
            warn!(
                "{title} 将在 {} 秒后开始处理..",
                self.config.delay.as_secs()
            );
            self.schedule(&key, self.config.delay);
        } else {
            info!("{title} 的新事件已合并到待处理任务，执行时间顺延");
        }
    }

    /// 写入待处理数据；分集图的记录与手动选过的剧集组接着用。
    async fn save(&self, task: &Task, fields: &Map<String, Value>) -> PluginResult<()> {
        let _guard = self.shared.records.lock().await;
        let key = task.media.key();
        let old = self.ctx.data(&key).await?;
        let mut saved = old.as_ref().and_then(record::decode).unwrap_or_default();
        saved.insert(GROUPS.into(), task.groups.clone().into());
        let fields = record::sanitize(fields, &task.media.id);
        saved.insert(MEDIA.into(), fields.into());
        self.ctx.save_data(&key, &saved.into()).await
    }

    /// 手动模式下，同一部剧的剧集组没有变化时只提醒一次。
    fn is_new(&self, task: &Task) -> bool {
        let ids: Vec<String> = task
            .groups
            .iter()
            .filter_map(Value::as_object)
            .map(|group| py_str(group.get("id").unwrap_or(&Value::Null)))
            .collect();
        let ids = ids.join(",");
        let mut notified = lock(&self.notified);
        if notified.get(&task.media.id) == Some(&ids) {
            info!("待处理提醒已发送, 跳过重复提醒: {}", task.media.id);
            return false;
        }
        notified.insert(task.media.id.clone(), ids);
        true
    }

    /// 安排一次查看；改配置、停用或停机后不再执行。
    fn schedule(self: &Arc<Self>, key: &str, wait: Duration) {
        let (inner, key) = (Arc::clone(self), key.to_owned());
        self.ctx
            .later(&format!("自动刮削 {key}"), wait, async move {
                inner.automatic(&key).await;
                Ok(())
            });
    }

    /// 等够了就刮削（Python `__debounce_worker`）。
    async fn automatic(self: &Arc<Self>, key: &str) {
        let due = lock(&self.debounce).due(key, Instant::now());
        let task = match due {
            Due::Run(task) => task,
            Due::Wait(wait) => return self.schedule(key, wait),
            Due::Nothing => return,
        };
        let mut running = Running {
            inner: self,
            key,
            finished: false,
        };
        let turn = self.shared.running(key).lock_owned().await;
        let report = self.scraper().run(&task.media, &task.groups, None).await;
        drop(turn);
        let again = lock(&self.debounce).finish(key, Instant::now());
        running.finished = true;
        drop(running);
        if again {
            // 等最后一轮再通知，一批入库只提示一次。
            self.schedule(key, self.config.delay);
        } else if report.written > 0 {
            self.notify("【已自动匹配的剧集组】", &task, "").await;
        }
    }

    /// 手动刮削的准备：参数、数据与锁；不能执行时返回应答。
    async fn prepare(
        &self,
        id: &str,
        group: &str,
    ) -> Result<(Task, OwnedMutexGuard<()>), &'static str> {
        let key = record::media_key(id);
        let saved = self.ctx.data(&key).await.map_err(|cause| {
            error!("读取待处理数据失败：{cause}");
            "读取待处理数据失败，请查看插件日志"
        })?;
        let saved = saved.ok_or("未找到待处理数据")?;
        let saved = record::decode(&saved).ok_or("解析媒体信息失败")?;
        let fields = saved.get(MEDIA).and_then(Value::as_object);
        let groups = saved.get(GROUPS).and_then(Value::as_array);
        let (Some(fields), Some(groups)) = (fields, groups) else {
            return Err("解析媒体信息失败");
        };
        let known = groups
            .iter()
            .any(|known| record::group_id(known).as_deref() == Some(group));
        if !known {
            return Err("待处理数据里没有这个剧集组，请刷新页面后再试");
        }
        let turn = self.shared.running(&key).try_lock_owned();
        let turn = turn.map_err(|_| BUSY)?;
        let task = Task {
            media: Media::new(id, fields),
            groups: groups.clone(),
        };
        Ok((task, turn))
    }

    /// 按用户选的剧集组刮削，结果发系统消息与通知（Python `go_start_rt`）。
    async fn manual(&self, task: &Task, group: &str) -> Report {
        self.ctx.alert(ALERT_TITLE, BUSY);
        let media = &task.media;
        let report = self.scraper().run(media, &task.groups, Some(group)).await;
        if report.written + report.unchanged > 0 {
            let chosen = json!(group);
            let saved = self
                .shared
                .edit_record(&self.ctx, media, |saved| {
                    saved.insert(CHOSEN.into(), chosen);
                })
                .await;
            if let Err(cause) = saved {
                error!("保存选择的剧集组失败：{cause}");
            }
        }
        if report.is_success() {
            info!("{DONE}");
            self.ctx.alert(ALERT_TITLE, DONE);
            lock(&self.notified).remove(&media.id);
            self.notify("【剧集组处理结果: 成功】", task, "").await;
        } else {
            error!("执行失败, 请查看插件日志！");
            self.ctx.alert(ALERT_TITLE, "执行失败, 请查看插件日志！");
            let more = "\n注意: 失败原因请查看日志..";
            self.notify("【剧集组处理结果: 失败】", task, more).await;
        }
        report
    }

    async fn start(self: &Arc<Self>, id: &str, group: &str) -> ApiReply {
        let (task, turn) = match self.prepare(id, group).await {
            Ok(ready) => ready,
            Err(reason) => return ApiReply::fail(reason),
        };
        info!("开始刮削: {}", task.media.name());
        let (done, finished) = oneshot::channel();
        let (inner, group) = (Arc::clone(self), group.to_owned());
        let name = format!("手动刮削 {}", task.media.key());
        // 放到后台：请求断开或等不及都不影响它做完。
        self.ctx.later(&name, Duration::ZERO, async move {
            let report = inner.manual(&task, &group).await;
            drop(turn);
            let _ = done.send(report);
            Ok(())
        });
        match tokio::time::timeout(self.shared.reply_within, finished).await {
            Ok(Ok(report)) if report.is_success() => ApiReply::ok(DONE),
            Ok(_) => ApiReply::fail("执行失败, 请查看插件日志"),
            Err(_) => ApiReply::ok("已在后台刮削，完成后会有系统消息"),
        }
    }

    async fn delete(&self, id: &str) -> PluginResult<ApiReply> {
        let _guard = self.shared.records.lock().await;
        self.ctx.delete_data(&record::media_key(id)).await?;
        lock(&self.notified).remove(id);
        Ok(ApiReply::ok("删除成功"))
    }
}

impl Plugin for EpisodeGroupMeta {
    fn enabled(&self) -> bool {
        self.0.config.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(form()) })
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(async {
            let records = self.0.ctx.all_data().await?;
            Ok(page(records.iter()))
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            // 失败只记日志，与原插件相同；重新整理任意一集会再来一次。
            self.0.transferred(&event.event_data).await;
            Ok(())
        })
    }

    fn call_api<'a>(&'a self, request: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
        Box::pin(async {
            let Some(source) = request.get("media_source") else {
                return Ok(ApiReply::Missing("media_source"));
            };
            let Some(id) = request.get("media_id") else {
                return Ok(ApiReply::Missing("media_id"));
            };
            let id = record::requested_id(source, id);
            if request.path == DELETE {
                return match id {
                    Some(id) => self.0.delete(&id).await,
                    None => Ok(ApiReply::fail("缺少有效的 TMDB 媒体身份")),
                };
            }
            let Some(group) = request.get("group_id") else {
                return Ok(ApiReply::Missing("group_id"));
            };
            match id.filter(|_| !group.is_empty()) {
                Some(id) => Ok(self.0.start(&id, group).await),
                None => Ok(ApiReply::fail("缺少重要参数")),
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            let debounce = lock(&self.0.debounce);
            let names: Vec<String> = debounce.waiting().map(|task| task.media.name()).collect();
            if !names.is_empty() {
                warn!(
                    "还有 {} 部剧等着刮削，不再执行，请到数据页手动选择剧集组，或重新整理其中一集：{}",
                    names.len(),
                    names.join("、")
                );
            }
        })
    }
}
