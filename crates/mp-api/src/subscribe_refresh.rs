//! 订阅刷新的组合（工单 #81）：把当前配置下的订阅链、种子缓存与排程快照接到 `mp-subscribe-refresh`。

use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_runtime::scheduler::SchedulerConfig;
use mp_subscribe::round::ActivityService;
use mp_subscribe_refresh::{MatchRound, RefreshService, RefreshSites};

use crate::AppState;
use crate::response::ApiError;

impl AppState {
    /// 按当前配置组合的订阅刷新；媒体识别未注入时为 503。
    ///
    /// 执行准入与轮次锁取自 [`crate::subscriptions::SubscriptionRuntime::matching`]，全进程共用。
    pub async fn subscribe_refresh(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<RefreshService, ApiError> {
        let runtime = self.subscriptions();
        let chain = self.subscribe_chain_with_library(service).await?;
        let torrents = self.torrents_chain(service);
        let timezone = SchedulerConfig::from_settings(&service.settings()).timezone;
        let kind = torrents.current_kind();
        let store = Arc::new(torrents.cache.clone());
        let sites: Arc<dyn RefreshSites> = Arc::new(torrents);
        Ok(RefreshService {
            round: MatchRound {
                chain,
                activity: ActivityService::new(service.pool().clone(), Arc::clone(&runtime.clock)),
                shared: runtime.matching,
                sites: Arc::clone(&sites),
                kind,
            },
            kind,
            store,
            sites,
            clock: runtime.clock,
            timezone,
        })
    }
}
