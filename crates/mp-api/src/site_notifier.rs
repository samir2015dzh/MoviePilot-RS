//! 站点数据刷新的去向：`SiteRefreshed` 发往事件总线；通知写日志（消息渠道尚未装配，Python 经 `post_message`
//! 发往已启用的渠道并保存消息记录）。

use mp_runtime::event::{EventBus, EventType};
use mp_site_access::site_data::SITE_MESSAGE_TYPE;
use mp_site_access::{SiteMessage, SiteNotifier};
use serde_json::{Value, json};

/// 事件总线与日志；没有事件总线时不发布事件。
pub(crate) struct BusNotifier(pub Option<EventBus>);

impl SiteNotifier for BusNotifier {
    fn site_refreshed(&self, site_id: Value) {
        if let Some(bus) = &self.0 {
            let data = json!({"site_id": site_id});
            bus.post(EventType::SiteRefreshed, Some(data), None);
        }
    }

    fn post_message(&self, message: SiteMessage) -> mp_runtime::event::BoxFuture<'_, ()> {
        Box::pin(async move {
            tracing::info!(
                "【{SITE_MESSAGE_TYPE}】{}\n{}",
                message.title,
                message.text.unwrap_or_default()
            );
        })
    }
}
