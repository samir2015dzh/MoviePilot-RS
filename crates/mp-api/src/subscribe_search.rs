//! 订阅搜索的组合（工单 #82）：把当前配置下的订阅链、搜索链与持久队列接到 `mp-subscribe-search`。

use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_auth::service::AuthService;
use mp_subscribe_queue::admission::ExecutionAdmission;
use mp_subscribe_search::consumer::{process_monotonic, random_jitter};
use mp_subscribe_search::{
    LogNotifier, Monotonic, SearchNotifier, SearchScheduler, SubscriptionSearch,
};

use crate::AppState;
use crate::response::ApiError;

/// 全进程共用的搜索状态。
#[derive(Clone)]
pub struct SearchShared {
    /// 订阅执行权；资源匹配（#81）必须使用同一份，同一订阅的搜索与匹配才不会同时提交下载。
    pub admission: ExecutionAdmission,
    /// 队列的消费权，同一时间只有一个消费者。
    pub consumer: Arc<tokio::sync::Mutex<()>>,
    /// 手动搜索的结果提示；系统消息接入之前只写日志。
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
            admission: ExecutionAdmission::default(),
            consumer: Arc::default(),
            notifier: Arc::new(LogNotifier),
            monotonic: process_monotonic(),
        }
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
            admission: runtime.search.admission,
            consumer: runtime.search.consumer,
            notifier: runtime.search.notifier,
            jitter: Arc::new(random_jitter),
        })
    }
}
