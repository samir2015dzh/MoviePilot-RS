//! 站点数据刷新的去向：`SiteRefreshed` 发往事件总线，通知经消息服务发送。

use mp_runtime::event::{EventBus, EventType};
use mp_site_access::site_data::SITE_MESSAGE_TYPE;
use mp_site_access::{SiteMessage, SiteNotifier};
use serde_json::{Value, json};

use crate::messaging::Messenger;

/// 事件总线与通知端口；没有事件总线时不发布事件，没有消息服务时通知只写日志。
pub(crate) struct BusNotifier {
    pub(crate) bus: Option<EventBus>,
    pub(crate) messenger: Option<Messenger>,
}

impl SiteNotifier for BusNotifier {
    fn site_refreshed(&self, site_id: Value) {
        if let Some(bus) = &self.bus {
            let data = json!({"site_id": site_id});
            bus.post(EventType::SiteRefreshed, Some(data), None);
        }
    }

    fn post_message(&self, message: SiteMessage) -> mp_runtime::event::BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(messenger) = &self.messenger {
                messenger.post_site(message).await;
            } else {
                tracing::info!("【{SITE_MESSAGE_TYPE}】{}", message.title);
            }
        })
    }
}
