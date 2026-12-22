//! 订阅搜索的组合（工单 #82）：把当前配置下的订阅链、搜索链与持久队列接到 `mp-subscribe-search`。

use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_auth::service::AuthService;
use mp_message::system::{Level, SystemMessage};
use mp_subscribe_search::consumer::{process_monotonic, random_jitter};
use mp_subscribe_search::{
    LogNotifier, Monotonic, SearchNotifier, SearchScheduler, SubscriptionSearch,
};

use crate::AppState;
use crate::messaging::Messenger;
use crate::response::ApiError;

/// 全进程共用的搜索状态；订阅执行准入不在这里，见 [`AppState::subscription_search`]。
#[derive(Clone)]
pub struct SearchShared {
    /// 队列的消费权，同一时间只有一个消费者。
    pub consumer: Arc<tokio::sync::Mutex<()>>,
    /// 消息服务未注入时手动搜索的结果提示；注入后改为页面上的系统消息。
    pub notifier: Arc<dyn SearchNotifier>,
    /// 计算执行时间片的单调时钟。
    pub monotonic: Monotonic,
}

impl std::fmt::Debug for SearchShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchShared").finish_non_exhaustive()
    }
}

impl Default for SearchShared {
    fn default() -> Self {
        Self {
            consumer: Arc::default(),
            notifier: Arc::new(LogNotifier),
            monotonic: process_monotonic(),
        }
    }
}

/// 手动搜索的页面提示：普通提示不带级别，业务类型为订阅（同 Python）。
fn search_notice(message: &str, warning: bool) -> SystemMessage {
    SystemMessage {
        mtype: Some("订阅".to_owned()),
        level: warning.then_some(Level::Warning),
        ..SystemMessage::system("订阅搜索", message, Level::Info)
    }
}

impl SearchNotifier for Messenger {
    fn notify(&self, message: &str, warning: bool) {
        self.service().system().put(search_notice(message, warning));
    }
}

impl AppState {
    /// 只写队列的搜索入口，供接口与新增订阅使用。
    #[must_use]
    pub fn search_scheduler(&self, service: &AuthService) -> SearchScheduler {
        let clock = self.subscriptions().clock;
        // 订阅的添加时间按系统时区写入
        SearchScheduler::new(service.pool().clone(), clock, TimeZone::system())
    }

    /// 按当前配置组合的订阅搜索；媒体识别未注入或分类运行时不可用时出错。
    ///
    /// 执行准入取自 [`crate::subscriptions::SubscriptionRuntime::matching`]，与刷新匹配（#81）共用，同一订阅不会被两边
    /// 同时处理。
    ///
    /// # Errors
    ///
    /// 依赖尚未启动或配置无法读取。
    pub async fn subscription_search(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<SubscriptionSearch, ApiError> {
        let runtime = self.subscriptions();
        Ok(SubscriptionSearch {
            chain: self.subscribe_chain_with_library(service).await?,
            search: self.search_chain(service).await?,
            clock: runtime.clock,
            monotonic: runtime.search.monotonic,
            admission: runtime.matching.admission,
            consumer: runtime.search.consumer,
            notifier: match self.messenger() {
                Some(messenger) => Arc::new(messenger.clone()),
                None => runtime.search.notifier,
            },
            jitter: Arc::new(random_jitter),
        })
    }
}

#[cfg(test)]
mod tests {
    use mp_message::system::SystemMessages;
    use mp_runtime::clock::ManualClock;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn manual_search_notices_match_python() {
        let clock = ManualClock::new("2026-01-02T03:04:05Z".parse().unwrap());
        let queue = SystemMessages::new(Arc::new(clock), TimeZone::UTC);
        queue.put(search_notice("示例剧集 搜索完成！", false));
        queue.put(search_notice("没有找到订阅！", true));
        let sent: Vec<Value> = queue
            .drain()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect();
        let expected = |text: &str, level: Value| {
            json!({"type": "system", "title": "订阅搜索", "text": text, "date": "2026-01-02 03:04:05",
                   "note": null, "mtype": "订阅", "level": level})
        };
        assert_eq!(
            sent,
            [
                expected("示例剧集 搜索完成！", Value::Null),
                expected("没有找到订阅！", json!("warning")),
            ]
        );
    }
}
