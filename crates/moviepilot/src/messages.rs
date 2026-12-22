//! 消息服务的启动装配（工单 #87；Python 的消息队列、三个通知渠道模块与 `MessageHelper`）。

use std::sync::Arc;

use mp_api::AppState;
use mp_api::messaging::{Messenger, compose};
use mp_auth::service::AuthService;
use mp_message::system::{Level, SystemMessage};
use mp_runtime::clock::Clock;
use mp_runtime::event::EventBus;
use mp_runtime::scheduler::Scheduler;

/// 载入渠道与发送时段、启动发送队列，并注入接口状态。
///
/// # Errors
///
/// 读取通知配置失败。
pub async fn assemble(
    state: &AppState,
    auth: &Arc<AuthService>,
    bus: &EventBus,
    clock: &Arc<dyn Clock>,
) -> Result<Messenger, Box<dyn std::error::Error>> {
    let messages = compose(state, auth, Some(bus.clone()), Arc::clone(clock))
        .await
        .map_err(|error| error.message)?;
    messages.start().await?;
    state.set_messages(auth, messages);
    state
        .messenger()
        .cloned()
        .ok_or_else(|| "消息服务没有注入".into())
}

/// 定时任务与事件处理器的失败放入网页实时消息（Python `_handle_job_error`、`notify_event_error`）。
pub fn attach(messenger: &Messenger, scheduler: &Scheduler, bus: &EventBus) {
    let system = messenger.service().system().clone();
    let put = Arc::new(move |title: &str, message: &str| {
        system.put(SystemMessage::system(title, message, Level::Error));
    });
    scheduler.set_message_sink(Some(put.clone()));
    bus.set_error_notifier(Some(put));
}

#[cfg(test)]
mod tests;
