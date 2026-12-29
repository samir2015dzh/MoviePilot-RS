//! 接收渠道消息（工单 #88；Python 各渠道模块的 `message_parser`、`Telegram._run_polling`、
//! `WechatClawBot._poll_loop` 与 `forward_message_to_host`）。
//!
//! Telegram 与 `ClawBot` 用长轮询接收，企业微信由平台回调本服务的接口；三者都交给 [`Receiver::accept`] 解析、去重，再交给
//! [`IncomingHandler`]。
//!
//! 与 Python 不同：
//!
//! - 轮询到的消息在进程内直接处理；Python 经本机 HTTP 回到自己的 `POST /message/`。
//! - 渠道配置里的旧管理员名单与白名单不参与判断：Python 解析前后各判断一次，这里统一由 `mp-authorization` 按当前状态决定。
//! - 企业微信与 Telegram 按平台的投递标识去重；Python 只有 `ClawBot` 去重，平台重试时同一条消息会执行两次。
//! - 配置重载后 Telegram 从已处理的位置继续，停止时向平台确认；Python 从头拉取，会再执行一次最后一批消息。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use mp_notify::clawbot::bot::WechatClawBot;
use mp_notify::clawbot::parse::MessageDedup;
use mp_notify::config::NotifyClient;
use mp_notify::incoming::IncomingMessage;
use mp_notify::py::JsonMap;
use mp_notify::telegram::client::{MessageForwarder, Telegram};
use mp_runtime::event::BoxFuture;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::channel::Channel;
use crate::service::MessageService;

/// Telegram 单次长轮询的等待秒数。
const TELEGRAM_POLL_SECONDS: u64 = 30;
/// Telegram 拉取失败后的首次等待，之后逐次翻倍。
const TELEGRAM_RETRY_BASE: Duration = Duration::from_secs(3);
/// Telegram 拉取失败后的最长等待。
const TELEGRAM_RETRY_MAX: Duration = Duration::from_mins(1);
/// 停止时向 Telegram 确认进度的上限。
const TELEGRAM_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// 向 Telegram 确认进度失败后的等待。
const TELEGRAM_CONFIRM_RETRY: Duration = Duration::from_millis(200);
/// `ClawBot` 拉取失败后的等待秒数。
const CLAWBOT_BACKOFF: [u64; 5] = [1, 2, 5, 10, 30];
/// `ClawBot` 连续失败多少次后清除登录。
const CLAWBOT_MAX_FAILURES: usize = 10;
/// 没有登录时多久看一次是否已扫码。
const CLAWBOT_LOGIN_INTERVAL: Duration = Duration::from_secs(2);
/// 停止接收时等待分发中消息的上限。
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 同时处理的消息上限，超出的不处理。
const MAX_IN_FLIGHT: usize = 256;

/// 旧的渠道管理员名单与白名单，不再参与授权。
const LEGACY_ACCESS_KEYS: [&str; 4] = [
    "TELEGRAM_USERS",
    "TELEGRAM_ADMINS",
    "WECHAT_ADMINS",
    "WECHATCLAWBOT_ADMINS",
];

/// 处理一条已验明来源的渠道消息。
pub trait IncomingHandler: Send + Sync + 'static {
    /// 处理；失败由实现自行记录。
    fn handle(&self, message: IncomingMessage) -> BoxFuture<'_, ()>;
}

/// 在途任务：停止后不再接收新任务，限时等待已开始的任务结束。
#[derive(Clone)]
pub struct InFlight {
    tasks: Arc<Mutex<Option<JoinSet<()>>>>,
    limit: usize,
}

impl std::fmt::Debug for InFlight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InFlight").finish_non_exhaustive()
    }
}

impl Default for InFlight {
    fn default() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(Some(JoinSet::new()))),
            limit: MAX_IN_FLIGHT,
        }
    }
}

impl InFlight {
    fn tasks(&self) -> MutexGuard<'_, Option<JoinSet<()>>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 启动任务；已停止或在途过多时丢弃并返回 `false`。
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut guard = self.tasks();
        let Some(tasks) = guard.as_mut() else {
            return false;
        };
        while let Some(result) = tasks.try_join_next() {
            log_panic(result);
        }
        if tasks.len() >= self.limit {
            return false;
        }
        tasks.spawn(task);
        true
    }

    /// 停止接收新任务，等待在途任务结束；超时的任务被取消，返回是否全部自行结束。
    pub async fn drain(&self, timeout: Duration) -> bool {
        let Some(mut tasks) = self.tasks().take() else {
            return true;
        };
        let finished = tokio::time::timeout(timeout, async {
            while let Some(result) = tasks.join_next().await {
                log_panic(result);
            }
        })
        .await
        .is_ok();
        if !finished {
            tasks.shutdown().await;
        }
        finished
    }

    /// 等到没有在途任务（测试使用）。
    pub async fn settle(&self) {
        while self.tasks().as_mut().is_some_and(|tasks| {
            while tasks.try_join_next().is_some() {}
            !tasks.is_empty()
        }) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn log_panic(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result
        && error.is_panic()
    {
        tracing::error!("处理消息的任务异常结束：{error}");
    }
}

/// 一个正在运行的接收循环。
struct Loop {
    name: String,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

struct Inner {
    service: MessageService,
    handler: Arc<dyn IncomingHandler>,
    in_flight: InFlight,
    dedup: MessageDedup,
    /// 各 Telegram 渠道已处理到的位置，配置重载后继续。
    offsets: Mutex<HashMap<String, i64>>,
    loops: Mutex<Vec<Loop>>,
    /// 重载与停止依次进行，避免同一渠道同时有两个循环。
    switching: tokio::sync::Mutex<bool>,
    /// 已停止，不再受理回调。
    stopped: AtomicBool,
}

/// 渠道消息的接收端；克隆共享同一实例。
#[derive(Clone)]
pub struct Receiver {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Receiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receiver").finish_non_exhaustive()
    }
}

/// 把一个渠道轮询到的报文交回接收端。
struct Forward {
    receiver: Receiver,
    channel: Channel,
}

impl MessageForwarder for Forward {
    fn forward(&self, payload: Value) -> bool {
        let (receiver, channel) = (self.receiver.clone(), self.channel.clone());
        self.receiver.inner.in_flight.spawn(async move {
            let body = payload.to_string();
            if let Some(message) = receiver.parse(&channel, &body, &JsonMap::new()).await {
                receiver.inner.handler.handle(message).await;
            }
        })
    }
}

impl Receiver {
    /// 创建接收端；调用 [`Self::reload`] 后才开始轮询。
    #[must_use]
    pub fn new(service: MessageService, handler: Arc<dyn IncomingHandler>) -> Self {
        Self {
            inner: Arc::new(Inner {
                service,
                handler,
                in_flight: InFlight::default(),
                dedup: MessageDedup::default(),
                offsets: Mutex::default(),
                loops: Mutex::default(),
                switching: tokio::sync::Mutex::new(false),
                stopped: AtomicBool::new(false),
            }),
        }
    }

    /// 在途的消息处理任务。
    #[must_use]
    pub fn in_flight(&self) -> &InFlight {
        &self.inner.in_flight
    }

    /// 平台回调或接口提交的报文：按来源找到启用的渠道，后台解析并处理；已停止或在途过多时返回 `false`。
    ///
    /// `source` 是渠道实例名称；没有写明来源的报文无法确定用哪套凭据验证，不处理（同 Python）。
    #[must_use]
    pub fn accept(&self, source: Option<&str>, body: String, args: JsonMap) -> bool {
        if self.inner.stopped.load(Ordering::Acquire) {
            return false;
        }
        let Some(source) = source.filter(|source| !source.is_empty()) else {
            tracing::info!("消息没有来源，未处理");
            return true;
        };
        let receiver = self.clone();
        let source = source.to_owned();
        self.inner.in_flight.spawn(async move {
            for channel in receiver.inner.service.channels() {
                if channel.name() != source {
                    continue;
                }
                if let Some(message) = receiver.parse(&channel, &body, &args).await {
                    receiver.inner.handler.handle(message).await;
                    return;
                }
            }
            tracing::info!("消息链路未识别到有效消息: source={source}");
        })
    }

    /// 解析一条报文；验签失败、格式不符或重复投递时为 `None`。
    async fn parse(
        &self,
        channel: &Channel,
        body: &str,
        args: &JsonMap,
    ) -> Option<IncomingMessage> {
        let source = channel.name();
        let mut config = channel.instance.conf.config.clone().unwrap_or_default();
        for key in LEGACY_ACCESS_KEYS {
            config.remove(key);
        }
        let deps = self.inner.service.client_deps();
        let hooks = deps.env.hooks.as_ref();
        let parsed = match &channel.instance.client {
            NotifyClient::Telegram(client) => {
                mp_notify::telegram::parse::parse_message(source, &config, body, client.as_ref())
                    .await
            }
            NotifyClient::Wechat(_) => Ok(mp_notify::wechat::parse::parse_message(
                source, &config, body, args, None,
            )
            .await),
            NotifyClient::WechatClawBot(_) => {
                let dedup = &self.inner.dedup;
                mp_notify::clawbot::parse::parse_message(source, &config, body, dedup, hooks, None)
                    .await
            }
        };
        let mut message = match parsed {
            Ok(message) => message?,
            Err(error) => {
                tracing::error!("解析渠道 {source} 的消息失败：{error}");
                return None;
            }
        };
        // 名单已从配置中去掉，解析结果里的管理员标记没有意义。
        message.is_channel_admin = None;
        if let Some(id) = &message.delivery_id {
            let key = format!("{}:{source}", channel.kind.value());
            let id = Value::String(id.clone());
            if self.inner.dedup.check_and_insert(hooks, &key, &id) {
                tracing::info!("渠道 {source} 重复投递同一条消息，已忽略");
                return None;
            }
        }
        Some(message)
    }

    /// 按当前渠道重新开始轮询：先停掉旧循环，再为每个启用的渠道启动新循环；停止之后不再启动。
    pub async fn reload(&self) {
        let stopped = self.inner.switching.lock().await;
        if *stopped {
            return;
        }
        self.stop_loops().await;
        let mut loops = Vec::new();
        for channel in self.inner.service.channels() {
            let (stop, stopping) = watch::channel(false);
            let name = channel.name().to_owned();
            let forward = Forward {
                receiver: self.clone(),
                channel: channel.clone(),
            };
            let receiver = self.clone();
            let task = match &channel.instance.client {
                NotifyClient::Telegram(_) => {
                    tokio::spawn(async move { receiver.poll_telegram(&forward, stopping).await })
                }
                NotifyClient::WechatClawBot(_) => {
                    tokio::spawn(async move { poll_clawbot(&forward, stopping).await })
                }
                NotifyClient::Wechat(_) => continue,
            };
            loops.push(Loop { name, stop, task });
        }
        *self.loops() = loops;
    }

    fn loops(&self) -> MutexGuard<'_, Vec<Loop>> {
        self.inner
            .loops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn stop_loops(&self) {
        let loops = std::mem::take(&mut *self.loops());
        for item in &loops {
            item.stop.send_replace(true);
        }
        let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
        for mut item in loops {
            if tokio::time::timeout_at(deadline, &mut item.task)
                .await
                .is_err()
            {
                tracing::warn!("渠道 {} 的消息接收未在时限内停止", item.name);
                item.task.abort();
            }
        }
    }

    /// 停止接收：不再轮询，也不再受理回调；已开始的处理由 [`Self::drain`] 等待。
    pub async fn stop(&self) {
        self.inner.stopped.store(true, Ordering::Release);
        let mut stopped = self.inner.switching.lock().await;
        *stopped = true;
        self.stop_loops().await;
    }

    /// 等待在途消息处理完；返回是否在时限内全部结束。
    pub async fn drain(&self, timeout: Duration) -> bool {
        let finished = self.inner.in_flight.drain(timeout).await;
        if !finished {
            tracing::warn!("部分消息在 {} 秒内未处理完，已取消", timeout.as_secs());
        }
        finished
    }

    fn offset(&self, key: &str) -> Option<i64> {
        let offsets = self.inner.offsets.lock();
        offsets
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
    }

    fn set_offset(&self, key: &str, offset: i64) {
        let offsets = self.inner.offsets.lock();
        offsets
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_owned(), offset);
    }

    /// `polling`：串行分发更新；失败时指数退避。
    async fn poll_telegram(&self, forward: &Forward, mut stopping: watch::Receiver<bool>) {
        let NotifyClient::Telegram(client) = &forward.channel.instance.client else {
            return;
        };
        let name = forward.channel.name();
        let Some(key) = client.bot_id().map(str::to_owned) else {
            return;
        };
        let mut delay = TELEGRAM_RETRY_BASE;
        let mut failures = 0_u32;
        loop {
            let updates = tokio::select! {
                biased;
                _ = stopping.wait_for(|stop| *stop) => break,
                updates = client.poll_updates(self.offset(&key), TELEGRAM_POLL_SECONDS) => updates,
            };
            match updates {
                None => return,
                Some(Ok(updates)) => {
                    if failures > 0 {
                        tracing::info!("渠道 {name} 的消息拉取已恢复（此前连续{failures}次失败）");
                    }
                    (delay, failures) = (TELEGRAM_RETRY_BASE, 0);
                    if !updates.is_empty() {
                        client.ensure_identity().await;
                    }
                    self.dispatch_updates(client, forward, &key, &updates, &stopping)
                        .await;
                }
                Some(Err(error)) => {
                    failures += 1;
                    let seconds = delay.as_secs();
                    // 网络长时间不通时每次失败都告警只会刷屏。
                    if failures == 1 || failures.is_multiple_of(10) {
                        tracing::warn!(
                            "渠道 {name} 的消息拉取失败，将自动重试（连续{failures}次，{seconds}秒后重试）：{error}"
                        );
                    }
                    tokio::select! {
                        _ = stopping.wait_for(|stop| *stop) => break,
                        () = tokio::time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(TELEGRAM_RETRY_MAX);
                }
            }
        }
        // 平台在收到更大的位置之前会重发这批更新，下次启动就会再执行一次。
        if let Some(offset) = self.offset(&key) {
            let confirm = async {
                while let Some(Err(_)) = client.poll_updates(Some(offset), 0).await {
                    tokio::time::sleep(TELEGRAM_CONFIRM_RETRY).await;
                }
            };
            if tokio::time::timeout(TELEGRAM_CONFIRM_TIMEOUT, confirm)
                .await
                .is_err()
            {
                tracing::warn!("渠道 {name} 没有确认已处理的消息，下次启动可能会再处理一次");
            }
        }
    }

    async fn dispatch_updates(
        &self,
        client: &Telegram,
        forward: &Forward,
        key: &str,
        updates: &[Value],
        stopping: &watch::Receiver<bool>,
    ) {
        for update in updates {
            // 停止后不再分发，未确认的更新由平台在下次启动时重新投递。
            if *stopping.borrow() {
                return;
            }
            let Some(id) = update.get("update_id").and_then(Value::as_i64) else {
                continue;
            };
            self.set_offset(key, id + 1);
            if let Err(error) = client.handle_update_with(update, Some(forward)).await {
                tracing::error!("处理Telegram更新失败：{error}");
            }
        }
    }
}

/// `_poll_loop`：未登录时等待扫码；平台连续拒绝过多时清除登录。
///
/// 断网、超时这类没有拿到平台答复的失败只重试：清掉登录就得重新扫码，网络恢复了也收不到消息。
async fn poll_clawbot(forward: &Forward, mut stopping: watch::Receiver<bool>) {
    let NotifyClient::WechatClawBot(client) = &forward.channel.instance.client else {
        return;
    };
    let client: &WechatClawBot = client;
    let name = forward.channel.name();
    let mut failures = 0_usize;
    let mut rejections = 0_usize;
    loop {
        let wait = if client.get_state() {
            let result = tokio::select! {
                biased;
                _ = stopping.wait_for(|stop| *stop) => return,
                result = client.poll_once(forward) => result,
            };
            match result {
                Ok(_) => {
                    (failures, rejections) = (0, 0);
                    continue;
                }
                Err(error) => {
                    failures += 1;
                    rejections = if error.rejected { rejections + 1 } else { 0 };
                    let seconds = CLAWBOT_BACKOFF[(failures - 1).min(CLAWBOT_BACKOFF.len() - 1)];
                    tracing::warn!("渠道 {name} 轮询异常，{seconds}s 后重试：{error}");
                    if rejections >= CLAWBOT_MAX_FAILURES {
                        tracing::error!("渠道 {name} 轮询连续失败，已清理登录状态");
                        client.logout();
                        (failures, rejections) = (0, 0);
                        continue;
                    }
                    Duration::from_secs(seconds)
                }
            }
        } else {
            (failures, rejections) = (0, 0);
            CLAWBOT_LOGIN_INTERVAL
        };
        tokio::select! {
            _ = stopping.wait_for(|stop| *stop) => return,
            () = tokio::time::sleep(wait) => {}
        }
    }
}
