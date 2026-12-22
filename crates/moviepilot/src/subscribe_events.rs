//! 订阅监听的事件（工单 #80；Python `app/chain/subscribe/facade.py` 的三个事件处理器）。
//!
//! - `SiteDeleted`：清理默认订阅站点与全部订阅里的站点引用；
//! - `ConfigChanged`：规则组定义变更后清理默认配置与订阅里已不存在的规则组；
//! - `TransferComplete`：整理成功后同步订阅的入库进度。该事件由 Outbox 按处理器展开成持久子投递，[`outbox`] 登记本
//!   处理器那一条的派发，失败时只重试这一条。

use std::sync::Arc;

use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_outbox::{
    ClaimedOutboxMessage, EVENT_HANDLER_TOPIC_PREFIX, HandlerFailure, HandlerRegistry, handler,
    sha256_hex,
};
use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};
use serde_json::Value;

use crate::transfer_runtime::changed_keys;

const CLASS: &str = "app.chain.subscribe.SubscribeChain";
const REMOVE_SITE: &str = "app.chain.subscribe.SubscribeChain.remove_site";
const RULE_GROUPS: &str = "app.chain.subscribe.SubscribeChain.reconcile_rule_group_references";
const TRANSFER: &str = "app.chain.subscribe.SubscribeChain.sync_library_progress_after_transfer";

fn failed(error: impl std::fmt::Display) -> HandlerError {
    HandlerError::new(error.to_string())
}

/// 登记三个事件处理器。
pub fn register(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    register_site_deleted(state, auth, bus);
    register_rule_groups(state, auth, bus);
    register_transfer_complete(state, auth, bus);
}

fn register_site_deleted(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let (state, auth) = (state.clone(), Arc::clone(auth));
    let listener = EventHandler::asynchronous(REMOVE_SITE, move |event| {
        let (state, auth) = (state.clone(), Arc::clone(&auth));
        let site_id = event.event_data["site_id"].clone();
        Box::pin(async move {
            if !mp_runtime::progress::truthy(&site_id) {
                return Ok(());
            }
            let service = state.subscription_service(&auth).await;
            let changed = service
                .remove_site_references(&site_id)
                .await
                .map_err(failed)?;
            tracing::info!(
                "站点 {site_id} 已删除，清理 {} 条订阅的站点引用",
                changed.len()
            );
            Ok(())
        })
    })
    .with_class(CLASS);
    bus.add_listener(EventType::SiteDeleted, listener, None);
}

fn register_rule_groups(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let (state, auth) = (state.clone(), Arc::clone(auth));
    let listener = EventHandler::asynchronous(RULE_GROUPS, move |event| {
        let (state, auth) = (state.clone(), Arc::clone(&auth));
        let changed = changed_keys(event)
            .iter()
            .any(|key| key == "UserFilterRuleGroups");
        let definitions = event.event_data["value"].clone();
        Box::pin(async move {
            if !changed {
                return Ok(());
            }
            let service = state.subscription_service(&auth).await;
            service
                .reconcile_rule_groups(&definitions)
                .await
                .map(|_| ())
                .map_err(failed)
        })
    })
    .with_class(CLASS);
    bus.add_listener(EventType::ConfigChanged, listener, None);
}

fn register_transfer_complete(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let (state, auth) = (state.clone(), Arc::clone(auth));
    let listener = EventHandler::asynchronous(TRANSFER, move |event| {
        let (state, auth) = (state.clone(), Arc::clone(&auth));
        let data = event.event_data.clone();
        Box::pin(async move {
            let chain = state
                .subscribe_chain(&auth)
                .await
                .map_err(|error| failed(error.message))?;
            chain.sync_library_progress(&data).await;
            Ok(())
        })
    })
    .with_class(CLASS);
    bus.add_listener(EventType::TransferComplete, listener, None);
}

/// 登记整理完成事件中本处理器子投递的派发（Python `dispatch_event_handler`）。
pub fn outbox(registry: HandlerRegistry, bus: &EventBus) -> HandlerRegistry {
    let topic = format!(
        "{EVENT_HANDLER_TOPIC_PREFIX}{}",
        sha256_hex(TRANSFER.as_bytes())
    );
    let bus = bus.clone();
    registry.with_topic(
        topic,
        handler(move |message: ClaimedOutboxMessage| {
            let bus = bus.clone();
            async move { dispatch(&bus, &message).await }
        }),
    )
}

async fn dispatch(bus: &EventBus, message: &ClaimedOutboxMessage) -> Result<(), HandlerFailure> {
    let kind = message.payload.get("event_type").and_then(Value::as_str);
    if kind != Some(EventType::TransferComplete.value()) {
        return Err(HandlerFailure::Error(format!(
            "未登记的持久事件：{}",
            kind.unwrap_or_default()
        )));
    }
    let payload = message.payload.get("event_payload").cloned();
    bus.send_event_strict(EventType::TransferComplete, payload, None, Some(TRANSFER))
        .await
        .map(|_| ())
        .map_err(|error| HandlerFailure::Error(error.to_string()))
}
