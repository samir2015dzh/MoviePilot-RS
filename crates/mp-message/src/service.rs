//! 消息服务：渲染、写历史、路由、排队与分发的统一入口（Python `ChainBase.post_message` 一族）。
//!
//! 业务方只调用 [`MessageService::post_message`]，渠道的快慢与失败都不影响它；Outbox 恢复调用
//! [`MessageService::post_message_strict`]，未确认送达时返回错误等待重试。

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use jiff::tz::TimeZone;
use mp_notify::config::{
    ClientDeps, InitFailure, NotificationConf, NotifyClient, build_clients,
    parse_notification_configs,
};
use mp_runtime::clock::Clock;
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::task::JoinSet;

use crate::channel::{Channel, ChannelKind, Target, resolve_target};
use crate::config::{NOTIFICATIONS_KEY, SEND_TIME_KEY, SWITCHES_KEY, TEMPLATES_KEY};
use crate::history;
use crate::message::{Message, filled};
use crate::queue::{MessageQueue, STOP_TIMEOUT, Sender};
use crate::route::{SettingsLookup, Switches, deliveries};
use crate::schedule::Schedule;
use crate::system::{Level, SystemMessage, SystemMessages};
use crate::template::{RenderContext, RenderEnv, render_message};

/// 记住多少个已送达的事件，重试时不再发给已经确认的渠道。
const DELIVERED_EVENTS: usize = 1000;

/// 消息服务的依赖。
pub struct MessageDeps {
    /// 数据库连接池。
    pub pool: PgPool,
    /// 时钟。
    pub clock: Arc<dyn Clock>,
    /// 本地时区：发送时段、登记时间与模板时间都按它计算。
    pub tz: TimeZone,
    /// 超级管理员用户名（`SUPERUSER`）。
    pub superuser: String,
    /// 事件总线；为空时不发布 `NoticeMessage`。
    pub bus: Option<EventBus>,
    /// 模板变量 `instance_name`。
    pub hostname: String,
    /// 创建渠道客户端所需的依赖。
    pub clients: ClientDeps,
}

/// 一次事件里已确认送达的 `(渠道身份, 目标)`。
type DeliveredTargets = HashSet<(String, Option<String>)>;

#[derive(Default)]
struct Channels {
    list: Vec<Channel>,
    /// 上次创建时没有建成的启用实例。
    failures: Vec<InitFailure>,
    /// 创建时用的启用配置，决定渠道的顺序。
    confs: Vec<NotificationConf>,
    /// 每次按配置重建加一；重试期间配置变了就丢弃重试结果。
    generation: u64,
}

struct Inner {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    tz: TimeZone,
    superuser: String,
    bus: Option<EventBus>,
    hostname: String,
    clients: RwLock<ClientDeps>,
    channels: RwLock<Channels>,
    queue: MessageQueue,
    system: SystemMessages,
    delivered: Mutex<VecDeque<(String, DeliveredTargets)>>,
}

/// 消息服务；克隆共享同一实例。
#[derive(Clone)]
pub struct MessageService {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for MessageService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageService").finish_non_exhaustive()
    }
}

/// 主机名（Python `socket.gethostname()`）。
#[must_use]
pub fn system_hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// `ClawBot` 登录状态的文件存储。
#[must_use]
pub fn clawbot_store(temp: &Path) -> Arc<crate::clawbot_store::FileStateStore> {
    Arc::new(crate::clawbot_store::FileStateStore::new(temp))
}

/// 用户表里的通知绑定。
struct UserSettings<'a>(&'a PgPool);

impl SettingsLookup for UserSettings<'_> {
    fn settings<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<Option<Map<String, Value>>, String>> {
        Box::pin(async move {
            let row: Option<Option<String>> = sqlx::query_scalar(
                "SELECT settings::text FROM \"user\" WHERE name = $1 ORDER BY id LIMIT 1",
            )
            .bind(username)
            .fetch_optional(self.0)
            .await
            .map_err(|error| format!("读取用户通知设置失败：{error}"))?;
            Ok(row.map(
                |settings| match settings.map(|text| serde_json::from_str(&text)) {
                    Some(Ok(Value::Object(settings))) => settings,
                    _ => Map::new(),
                },
            ))
        })
    }
}

/// 渠道分发，由发送队列调用。
struct Dispatcher(std::sync::Weak<Inner>);

impl Sender for Dispatcher {
    fn send(&self, message: Message) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(inner) = self.0.upgrade() {
                MessageService { inner }.dispatch(message).await;
            }
        })
    }
}

impl MessageService {
    /// 创建服务；渠道与发送时段要再调用 [`Self::start`] 才会载入。
    #[must_use]
    pub fn new(deps: MessageDeps) -> Self {
        let queue = MessageQueue::new(
            Arc::clone(&deps.clock),
            deps.tz.clone(),
            Schedule::default(),
        );
        let system = SystemMessages::new(Arc::clone(&deps.clock), deps.tz.clone());
        Self {
            inner: Arc::new(Inner {
                pool: deps.pool,
                clock: deps.clock,
                tz: deps.tz,
                superuser: deps.superuser,
                bus: deps.bus,
                hostname: deps.hostname,
                clients: RwLock::new(deps.clients),
                channels: RwLock::default(),
                queue,
                system,
                delivered: Mutex::default(),
            }),
        }
    }

    /// 载入发送时段与渠道并启动发送队列。
    ///
    /// # Errors
    ///
    /// 读取配置失败；此时队列不启动。
    pub async fn start(&self) -> Result<(), sqlx::Error> {
        self.reload_schedule().await?;
        self.reload_channels(None).await?;
        self.inner
            .queue
            .start(Arc::new(Dispatcher(Arc::downgrade(&self.inner))));
        Ok(())
    }

    /// 停止发送队列并清空实时消息；返回是否在时限内停止。
    pub async fn stop(&self) -> bool {
        let stopped = self.inner.queue.stop(STOP_TIMEOUT).await;
        self.inner.system.close();
        stopped
    }

    async fn config(&self, key: &str) -> Result<Value, sqlx::Error> {
        let value: Option<Option<String>> = sqlx::query_scalar(
            "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
        )
        .bind(key)
        .fetch_optional(&self.inner.pool)
        .await?;
        Ok(value
            .flatten()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null))
    }

    /// 重新读取发送时段；排队中的消息按新的时段发送。
    ///
    /// # Errors
    ///
    /// 读取配置失败，时段保持不变。
    pub async fn reload_schedule(&self) -> Result<(), sqlx::Error> {
        let schedule = Schedule::parse(&self.config(SEND_TIME_KEY).await?);
        self.inner.queue.set_schedule(schedule);
        Ok(())
    }

    /// 按当前配置重建全部渠道实例；`clients` 不为空时同时换用新的客户端依赖（代理、域名等）。
    ///
    /// 新实例全部建好后整体替换；正在发送的消息用旧实例发完。
    ///
    /// # Errors
    ///
    /// 读取配置失败，渠道保持不变。
    pub async fn reload_channels(&self, clients: Option<ClientDeps>) -> Result<(), sqlx::Error> {
        let config = self.config(NOTIFICATIONS_KEY).await?;
        let deps = clients.unwrap_or_else(|| self.client_deps());
        let mut confs = parse_notification_configs(&config, &deps.env);
        confs.retain(|conf| {
            conf.enabled
                && conf
                    .kind
                    .as_deref()
                    .and_then(ChannelKind::from_type)
                    .is_some()
        });
        // 同类型的同名配置以最后一条为准（Python 以名称为键）。
        let mut seen = HashSet::new();
        let mut unique = Vec::with_capacity(confs.len());
        for conf in confs.into_iter().rev() {
            if seen.insert((conf.kind.clone(), conf.name.clone())) {
                unique.push(conf);
            }
        }
        unique.reverse();
        let built = build_clients(&unique, &deps).await;
        let list = built
            .instances
            .into_iter()
            .filter_map(|instance| Channel::new(Arc::new(instance)))
            .collect();
        let failures = built.failures;
        *self
            .inner
            .clients
            .write()
            .unwrap_or_else(PoisonError::into_inner) = deps;
        let mut channels = self
            .inner
            .channels
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *channels = Channels {
            list,
            failures,
            confs: unique,
            generation: channels.generation + 1,
        };
        Ok(())
    }

    /// 重试因网络等原因没有建成的渠道，已建成的渠道不受影响；返回是否有渠道恢复。
    pub async fn retry_failed_channels(&self) -> bool {
        let same = |failure: &InitFailure, conf: &NotificationConf| {
            conf.kind.as_deref() == Some(failure.kind.as_str()) && conf.name == failure.name
        };
        let (pending, generation) = {
            let channels = self
                .inner
                .channels
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let failures = channels.failures.iter().filter(|f| f.retryable);
            let pending: Vec<_> = failures
                .filter_map(|failure| channels.confs.iter().find(|conf| same(failure, conf)))
                .cloned()
                .collect();
            (pending, channels.generation)
        };
        if pending.is_empty() {
            return false;
        }
        let built = build_clients(&pending, &self.client_deps()).await;
        let recovered: Vec<_> = built
            .instances
            .into_iter()
            .filter_map(|instance| Channel::new(Arc::new(instance)))
            .collect();
        let mut channels = self
            .inner
            .channels
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if channels.generation != generation {
            return false;
        }
        channels.failures.retain(|failure| !failure.retryable);
        channels.failures.extend(built.failures);
        if recovered.is_empty() {
            return false;
        }
        for channel in &recovered {
            tracing::info!("通知渠道 {} 已恢复", channel.name());
        }
        channels.list.extend(recovered);
        let Channels { list, confs, .. } = &mut *channels;
        list.sort_by_key(|channel| {
            let conf = &channel.instance.conf;
            confs
                .iter()
                .position(|item| item.kind == conf.kind && item.name == conf.name)
        });
        true
    }

    /// 是否有启用的渠道没有建成，重新保存相同配置时据此重试。
    #[must_use]
    pub fn has_init_errors(&self) -> bool {
        !self.init_failures().is_empty()
    }

    /// 没有建成的启用渠道。
    #[must_use]
    pub fn init_failures(&self) -> Vec<InitFailure> {
        self.inner
            .channels
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .failures
            .clone()
    }

    /// 当前的渠道实例。
    #[must_use]
    pub fn channels(&self) -> Vec<Channel> {
        self.inner
            .channels
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .clone()
    }

    /// 创建渠道客户端的依赖。
    #[must_use]
    pub fn client_deps(&self) -> ClientDeps {
        self.inner
            .clients
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 网页实时消息。
    #[must_use]
    pub fn system(&self) -> &SystemMessages {
        &self.inner.system
    }

    /// 发送队列。
    #[must_use]
    pub fn queue(&self) -> &MessageQueue {
        &self.inner.queue
    }

    /// 当前的通知开关。
    ///
    /// # Errors
    ///
    /// 读取配置失败。
    pub async fn switches(&self) -> Result<Switches, sqlx::Error> {
        Ok(Switches::parse(&self.config(SWITCHES_KEY).await?))
    }

    /// 当前本地时间文本。
    fn local_time(&self) -> String {
        let now = self.inner.clock.now();
        now.to_zoned_datetime(self.inner.tz.clone())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string()
    }

    /// 补充海报并按模板渲染（`MessageTemplateHelper.render`）；失败时消息保持原样。
    ///
    /// 需要在提交业务数据之前冻结内容的调用方先渲染，再保存或发送。
    pub async fn render(&self, mut message: Message, context: RenderContext) -> Message {
        let written = filled(message.title.as_deref()).or(filled(message.text.as_deref()));
        let templates = if written.is_none() && filled(message.ctype.as_deref()).is_some() {
            self.config(TEMPLATES_KEY).await.unwrap_or_else(|error| {
                tracing::warn!("读取通知模板失败：{error}");
                Value::Null
            })
        } else {
            Value::Null
        };
        let env = RenderEnv {
            now: self.inner.clock.now(),
            tz: self.inner.tz.clone(),
            hostname: self.inner.hostname.clone(),
        };
        let original = message.clone();
        // 模板由用户配置：放在阻塞线程里渲染，意外崩溃也只影响这一条消息。
        let rendered = tokio::task::spawn_blocking(move || {
            render_message(&mut message, &templates, &context, &env);
            message
        })
        .await;
        rendered.unwrap_or_else(|error| {
            tracing::error!("渲染通知模板时出现错误：{error}");
            original
        })
    }

    /// 发送通知（`post_message`）：渲染、写历史、按开关路由后交给发送队列，不等待渠道。
    ///
    /// 失败只记日志，不影响触发通知的业务。
    pub async fn post_message(&self, message: Message, context: RenderContext) {
        self.post(message, context, false).await;
    }

    /// 发送有持久记录的通知：同 [`Self::post_message`]，但可以立即发送的不经队列，发完再返回。
    ///
    /// 调用方返回后就把记录标为完成。只入队的话，还排在内存里的通知在进程被强行结束时就丢了；Python 也是当场发完才标记。
    /// 渠道报错只记日志，不重发，与 Python 相同。
    pub async fn post_message_settled(&self, message: Message, context: RenderContext) {
        self.post(message, context, true).await;
    }

    async fn post(&self, message: Message, context: RenderContext, settled: bool) {
        let message = self.render(message, context).await;
        if message.save_history
            && let Err(error) = history::add(&self.inner.pool, &message, &self.local_time()).await
        {
            tracing::error!("保存消息记录失败：{error}");
        }
        match self.route(message).await {
            Ok(items) => {
                for item in items {
                    // 候选列表只是交互的一部分，Python 也不为它发布通知事件。
                    if item.message.cards.is_none() {
                        self.announce(&item.message);
                    }
                    if !settled {
                        self.inner.queue.submit(item);
                    } else if let Some(message) = self.inner.queue.admit(item) {
                        self.dispatch(message).await;
                    }
                }
            }
            Err(error) => tracing::error!("通知未发送：{error}"),
        }
    }

    /// 记录一条收到的用户消息（`action = 0`），不发送。
    ///
    /// # Errors
    ///
    /// 数据库写入失败。
    pub async fn record_incoming(&self, message: &Message) -> Result<(), sqlx::Error> {
        let message = Message {
            action: Some(0),
            ..message.clone()
        };
        history::add(&self.inner.pool, &message, &self.local_time()).await
    }

    /// 已启用的渠道实例；没有同名实例或渠道已停用时为 `None`。
    #[must_use]
    pub fn find_channel(&self, kind: ChannelKind, source: &str) -> Option<Channel> {
        self.channels()
            .into_iter()
            .find(|channel| channel.kind == kind && channel.name() == source)
    }

    /// 更新原交互消息（`edit_message`）；只有 Telegram 支持，未更新成功时由调用方改发新消息。
    pub async fn edit_message(&self, kind: ChannelKind, message: &Message) -> bool {
        let (Some(source), Some(chat), Some(id)) = (
            message.source.as_deref(),
            filled(message.original_chat_id.as_deref()),
            crate::channel::original_id(&message.original_message_id),
        ) else {
            return false;
        };
        let Some(channel) = self.find_channel(kind, source) else {
            return false;
        };
        let NotifyClient::Telegram(client) = &channel.instance.client else {
            return false;
        };
        let text = message.text.as_deref().unwrap_or_default();
        let mode = message.parse_mode.as_deref();
        client
            .edit_msg(
                chat,
                id,
                message.title.as_deref(),
                text,
                message.buttons.as_ref(),
                mode,
            )
            .await
            == Some(true)
    }

    /// 把命令清单注册为渠道菜单（`register_commands`）；一个渠道失败不影响其他渠道。
    ///
    /// 企业微信只有配置了回调凭据才能收到菜单点击；`ClawBot` 没有菜单。
    pub async fn register_commands(&self, commands: &Map<String, Value>) {
        for channel in self.channels() {
            match &channel.instance.client {
                NotifyClient::Telegram(client) => {
                    if let Err(error) = client.register_commands(commands).await {
                        tracing::error!("渠道 {} 注册命令菜单失败：{error}", channel.name());
                    }
                }
                NotifyClient::Wechat(client) => {
                    let config = channel.instance.conf.config.as_ref();
                    let ready = ["WECHAT_ENCODING_AESKEY", "WECHAT_TOKEN"]
                        .iter()
                        .all(|key| {
                            config
                                .and_then(|config| config.get(*key))
                                .is_some_and(mp_notify::py::truthy)
                        });
                    if ready {
                        client.create_menus(commands).await;
                    } else {
                        tracing::debug!("缺少消息解密参数，跳过菜单初始化");
                    }
                }
                NotifyClient::WechatClawBot(_) => {}
            }
        }
    }

    /// 持久通知的投递（`post_message_strict`）：不经发送队列，返回前确认渠道已收到。
    ///
    /// 历史按 `outbox:{event_key}` 只写一次。同一事件重试时跳过已确认的渠道与目标，不会重复发送；这份记录只在内存里，
    /// 进程在“渠道已收到”与“事件标记完成”之间退出时仍会再发一次。
    ///
    /// # Errors
    ///
    /// 数据库不可用，或有渠道未确认送达。
    pub async fn post_message_strict(
        &self,
        mut message: Message,
        event_key: &str,
    ) -> Result<(), String> {
        let durable = filled(message.source.as_deref()).is_none();
        if durable {
            message.source = Some(format!("outbox:{event_key}"));
        }
        let mut message = self.render(message, RenderContext::default()).await;
        if message.save_history {
            let source = message.source.as_deref().unwrap_or_default();
            let saved = async {
                if !durable || !history::exists_by_source(&self.inner.pool, source).await? {
                    history::add(&self.inner.pool, &message, &self.local_time()).await?;
                }
                Ok::<_, sqlx::Error>(())
            };
            saved
                .await
                .map_err(|error| format!("保存消息记录失败：{error}"))?;
        }
        if durable {
            message.source = None;
        }
        let mut failures = Vec::new();
        for item in self.route(message).await? {
            self.announce(&item.message);
            failures.extend(self.send_all(&item.message, Some(event_key)).await);
        }
        match summarize(&failures)
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
        {
            texts if texts.is_empty() => Ok(()),
            texts => Err(texts.join("；")),
        }
    }

    async fn route(&self, mut message: Message) -> Result<Vec<crate::route::Delivery>, String> {
        message.clear_internal_userid();
        let switches = self
            .switches()
            .await
            .map_err(|error| format!("读取通知开关失败：{error}"))?;
        let action = switches.route_action(&message);
        let lookup = UserSettings(&self.inner.pool);
        deliveries(&message, action, &self.inner.superuser, &lookup).await
    }

    /// 广播 `NoticeMessage`。
    fn announce(&self, message: &Message) {
        let Some(bus) = &self.inner.bus else { return };
        let mut data = message.model_dump();
        data.shift_remove("save_history");
        data.insert("type".into(), json!(message.mtype));
        bus.post(EventType::NoticeMessage, Some(Value::Object(data)), None);
    }

    /// 队列发出的消息：渠道失败记日志并提示到网页。
    async fn dispatch(&self, message: Message) {
        let failures = self.send_all(&message, None).await;
        for (kind, error) in summarize(&failures) {
            let (module, name) = kind.module();
            tracing::error!("运行模块 {module}.post_message 出错：{error}");
            self.inner.system.put(SystemMessage::system(
                &format!("{name}运行失败"),
                &format!("{module}.post_message：{error}"),
                Level::Error,
            ));
            if let Some(bus) = &self.inner.bus {
                let data = json!({
                    "type": "module", "module_id": module, "module_name": name,
                    "module_method": "post_message", "error": error, "traceback": "",
                });
                bus.post(EventType::SystemError, Some(data), None);
            }
        }
    }

    /// 符合条件的渠道实例；接收人没有写明渠道、却有多种渠道会接收时一个都不选。
    ///
    /// 用户标识只在一种渠道内有意义，拿到另一种渠道去发可能落到别人那里（Python 会发往全部渠道）。
    fn recipients(&self, message: &Message) -> Vec<Channel> {
        let mut channels = self.channels();
        channels.retain(|channel| channel.accepts(message));
        let ambiguous = message.userid_text().is_some()
            && filled(message.channel.as_deref()).is_none()
            && channels.windows(2).any(|pair| pair[0].kind != pair[1].kind);
        if ambiguous {
            tracing::warn!("通知指定了接收用户但没有写明渠道，为避免发给其他人，未发送");
            channels.clear();
        }
        channels
    }

    /// 同时发往全部符合条件的渠道，一个渠道变慢、失败或崩溃都不影响其他渠道；返回未确认的渠道。
    async fn send_all(&self, message: &Message, event_key: Option<&str>) -> Vec<Channel> {
        let mut tasks = JoinSet::new();
        let mut pending = Vec::new();
        for channel in self.recipients(message) {
            let target = match resolve_target(message, channel.kind) {
                Target::User(userid) => Some(userid),
                Target::Default | Target::Missing => None,
            };
            let receipt = (channel.id().to_owned(), target);
            if event_key.is_some_and(|key| self.is_delivered(key, &receipt)) {
                tracing::info!("渠道 {} 已收到该通知，不重复发送", channel.name());
                continue;
            }
            let index = pending.len();
            pending.push(Some((channel.clone(), receipt)));
            let message = message.clone();
            tasks.spawn(async move { (index, channel.send(&message).await) });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((index, true)) => {
                    if let Some((_, receipt)) = pending[index].take()
                        && let Some(key) = event_key
                    {
                        self.mark_delivered(key, receipt);
                    }
                }
                Ok((_, false)) => {}
                Err(error) => tracing::error!("发送通知的任务异常结束：{error}"),
            }
        }
        pending
            .into_iter()
            .flatten()
            .map(|(channel, _)| channel)
            .collect()
    }

    fn is_delivered(&self, key: &str, receipt: &(String, Option<String>)) -> bool {
        let delivered = self
            .inner
            .delivered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        delivered
            .iter()
            .any(|(event, receipts)| event == key && receipts.contains(receipt))
    }

    fn mark_delivered(&self, key: &str, receipt: (String, Option<String>)) {
        let mut delivered = self
            .inner
            .delivered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, receipts)) = delivered.iter_mut().find(|(event, _)| event == key) {
            receipts.insert(receipt);
            return;
        }
        if delivered.len() >= DELIVERED_EVENTS {
            delivered.pop_front();
        }
        delivered.push_back((key.to_owned(), HashSet::from([receipt])));
    }

    /// 等到没有立即发送的消息在途（测试与停机前使用）。
    pub async fn settle(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.inner.queue.settle())
            .await
            .is_ok()
    }

    /// 分页读取消息历史（`MessageQueryService`）。
    ///
    /// # Errors
    ///
    /// 数据库读取失败。
    pub async fn history(
        &self,
        viewer: &history::Viewer,
        clear: Option<&history::ClearBefore>,
        page: i64,
        count: i64,
    ) -> Result<Vec<Value>, sqlx::Error> {
        history::page(&self.inner.pool, viewer, clear, page, count).await
    }

    /// 服务使用的时区。
    #[must_use]
    pub fn time_zone(&self) -> &TimeZone {
        &self.inner.tz
    }

    /// 服务使用的时钟。
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }
}

/// 按渠道类型汇总未确认的实例。
fn summarize(failures: &[Channel]) -> Vec<(ChannelKind, String)> {
    let kinds = [
        ChannelKind::Telegram,
        ChannelKind::Wechat,
        ChannelKind::WechatClawBot,
    ];
    kinds
        .into_iter()
        .filter_map(|kind| {
            let names: Vec<&str> = failures
                .iter()
                .filter(|channel| channel.kind == kind)
                .map(Channel::name)
                .collect();
            let text = format!("{} 通知发送未确认：{}", kind.module().1, names.join(", "));
            (!names.is_empty()).then_some((kind, text))
        })
        .collect()
}
