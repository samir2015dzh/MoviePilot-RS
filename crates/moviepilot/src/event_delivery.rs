//! 持久事件的逐处理器派发（Python `dispatch_event_handler`）。
//!
//! # 什么时候有子投递
//!
//! 持久事件（`mp_outbox::DURABLE_EVENT_TOPICS`：订阅的增、改、删、完成，添加下载，各种整理结果）与业务数据在同一个事务里写进
//! Outbox，这一条叫父事件。
//!
//! - 订阅与下载：提交后立即“先认领父事件，再发到事件总线，再结清父事件”。认领是独占的，结清了就不会再展开，所以即时投递成功时
//!   没有子投递，每个处理器只处理一次。
//! - 即时投递没有成功（总线已经停下）、进程在认领之前中断、或者父事件先被定时派发认领走（这时即时投递认领不到，不会再发）：定时派发
//!   把父事件展开成逐处理器的子投递，每个处理器一条，由本模块派发。
//! - 整理结果没有即时投递，总是走子投递。
//!
//! 新增订阅时通知与事件是一组，次序同 Python：先发通知，再发事件。总线恰好已经停下时整组重试，通知会再发一次，事件不会重复。
//!
//! 只有一种情形会处理两次：进程在“已经发到总线”与“结清父事件”之间中断，而处理器已经做完。没有办法分辨，所以事件是至少一次，
//! 处理器要能重复执行。反过来，结清之后、处理器做完之前中断的不会补发，Python 版也是这样：总线只在内存里。
//!
//! # 怎样结清
//!
//! | 情形 | 结果 |
//! | --- | --- |
//! | 处理器执行成功 | 结清 |
//! | 处理器返回错误 | 退避重试，共 5 次，之后进死信 |
//! | 插件停用、没有安装、加载失败 | 跳过并结清 |
//! | 插件正在加载、等级不够 | 不认领，不消耗次数，等它加载好 |
//! | 认领之后插件才开始重载 | 等它做完再执行，等不到就稍后重试 |
//! | 事件超过 [`MAX_AGE`] | 跳过并结清，写日志 |
//! | 处理器不是内置插件的（第三方插件留下的） | 不认领，留在表里，退回 Python 版时还能用 |
//!
//! 展开也要等插件加载好：父事件只展开一次，插件不在名单里就漏掉了。所以定时派发先等 [`ready`]，一轮进行中有插件重载时稍后再展开；等级不够的插件另外补进名单
//! （[`Targets`]），因为启动时要先联网认证，等级才够。
//!
//! # 太久以前的事件
//!
//! 切换时 Outbox 里可能有 Python 版没投完的子投递，写法与本版逐字节相同，分不出是谁写的。正常切换只会有停机前几十秒里的几条；
//! 但数据库可能是很久以前的备份，本版更早的构建也从不派发插件的子投递，留下的可能有很多。插件按事件里的内容改下载器与订阅，隔得越久，
//! 所有者越可能已经自己改过：
//!
//! - #99：任务没有分类时设置分类，任务开着自动管理时会移动文件；所有者可能是特意清掉的。
//! - #100：填订阅里空着的字段；重复的由它自己的记录挡住，但后来清空的可能又被填上。
//! - #102：添加下载时只打标签、恢复已完成而停着的任务；所有者可能是特意停的。删种由 `DownloadFileDeleted`、`DownloadDeleted` 触发，
//!   它们不是持久事件，没有子投递，所以补发不会删种。
//! - #101、#103：按当前的数据处理，迟到也不会写回旧内容，只是没有必要。
//!
//! 所以只补发一天以内的，从父事件入库算起。漏掉的由插件自己的定时补全或手动操作来补。订阅的入库进度（`subscribe_events`）不受这个
//! 限制，与原来相同。

use std::sync::Arc;
use std::time::Duration;

use jiff::SignedDuration;
use mp_api::AppState;
use mp_outbox::{
    ClaimedOutboxMessage, DURABLE_EVENT_TOPICS, EVENT_HANDLER_TOPIC_PREFIX, HandlerFailure,
    HandlerRegistry, OutboxStore, ReadyCheck, TopicSource, handler, sha256_hex,
};
use mp_runtime::clock::Clock;
use mp_runtime::event::{EventBus, EventType};
use mp_transfer_followup::outbox::HandlerIdSource;
use serde_json::Value;

/// 留给插件的子投递最多补发多久以前的事件。
const MAX_AGE: SignedDuration = SignedDuration::from_hours(24);
/// 一轮派发最多等插件这么久，超过就等下一轮。
const READY_WITHIN: Duration = Duration::from_secs(10);

/// 处理器的子投递主题。
pub fn topic(handler_id: &str) -> String {
    let digest = sha256_hex(handler_id.as_bytes());
    format!("{EVENT_HANDLER_TOPIC_PREFIX}{digest}")
}

/// 按子投递执行它指定的处理器。处理器没有登记时返回错误，停用时直接成功。
pub async fn dispatch(
    bus: &EventBus,
    message: &ClaimedOutboxMessage,
) -> Result<(), HandlerFailure> {
    let text = |key: &str| message.payload.get(key).and_then(Value::as_str);
    let kind = text("event_type").unwrap_or_default();
    let mut durable = DURABLE_EVENT_TOPICS.iter();
    let Some((kind, _)) = durable.find(|(known, _)| known.value() == kind) else {
        return Err(HandlerFailure::Error(format!("未登记的持久事件：{kind}")));
    };
    let id = text("handler_id").filter(|id| topic(id) == message.topic);
    let Some(id) = id else {
        return Err(HandlerFailure::error("子投递的处理器与主题不符"));
    };
    let payload = message.payload.get("event_payload").cloned();
    bus.send_event_strict(*kind, payload, None, Some(id))
        .await
        .map(|_| ())
        .map_err(|error| HandlerFailure::Error(error.to_string()))
}

/// 登记全部内置插件的子投递，处理器取自各插件的登记信息，包括分身。
pub fn plugins(
    registry: HandlerRegistry,
    state: &AppState,
    bus: &EventBus,
    store: OutboxStore,
    clock: Arc<dyn Clock>,
) -> HandlerRegistry {
    let source = state.clone();
    let topics: TopicSource = Arc::new(move || {
        let handlers = source
            .plugins()
            .map(mp_plugin::runtime::PluginRuntime::deliverable_handlers);
        let handlers = handlers.unwrap_or_default();
        handlers.iter().map(|id| topic(id)).collect()
    });
    let (bus, ready) = (bus.clone(), ready(state));
    let deliver = handler(move |message: ClaimedOutboxMessage| {
        let (bus, store, clock) = (bus.clone(), store.clone(), Arc::clone(&clock));
        let ready = Arc::clone(&ready);
        async move {
            let staged = store.staged_at(&message).await?;
            if staged.is_none_or(|staged| clock.now().duration_since(staged) > MAX_AGE) {
                let text = |key: &str| message.payload.get(key).and_then(Value::as_str);
                tracing::warn!(
                    "{} 的 {} 事件是一天以前的，不再补发",
                    text("handler_id").unwrap_or_default(),
                    text("event_type").unwrap_or_default()
                );
                return Ok(());
            }
            // 正在重载的插件一时是停用的，等它做完，免得当成停用跳过。
            if !ready().await {
                return Err(HandlerFailure::error("插件正在变更"));
            }
            dispatch(&bus, &message).await
        }
    });
    registry.with_source(topics, deliver)
}

/// 展开父事件时的处理器名单：总线上启用的，加上只差站点认证等级的插件。
#[derive(Clone)]
pub struct Targets {
    pub bus: EventBus,
    pub state: AppState,
}

impl HandlerIdSource for Targets {
    fn broadcast_handler_ids(&self, event_type: EventType) -> Result<Vec<String>, String> {
        let mut ids = HandlerIdSource::broadcast_handler_ids(&self.bus, event_type)?;
        if let Ok(plugins) = self.state.plugins() {
            // 一轮派发进行中才开始的变更；返回错误，父事件稍后再展开。
            if plugins.changing() {
                return Err("插件正在变更".to_owned());
            }
            for id in plugins.waiting_handlers(event_type) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }
}

/// 定时派发的准备条件：插件加载好了，也没有正在重载。
pub fn ready(state: &AppState) -> ReadyCheck {
    let state = state.clone();
    Arc::new(move || {
        let plugins = state.plugins().ok().cloned();
        Box::pin(async move {
            match plugins {
                Some(plugins) => plugins.settled(READY_WITHIN).await,
                None => false,
            }
        })
    })
}

#[cfg(test)]
mod tests;
