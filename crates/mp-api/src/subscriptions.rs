//! 订阅用例在接口层的装配（工单 #72、#75、#78）。

use std::sync::Arc;
use std::time::Duration;

use mp_auth::service::AuthService;
use mp_runtime::clock::{Clock, SystemClock};
use mp_search::ports::StopFlag;
use mp_subscribe::SubscriptionService;
use mp_subscribe::lookup::{IdentityProjector, NoProjection};
use mp_subscribe::query::SubscriptionQuery;
use mp_subscribe::service::PublishEvent;
use mp_subscribe::view::ExecutionStatusSource;
use mp_subscribe_queue::{ExecutionStatus, SearchQueue};
use serde_json::Value;

use crate::AppState;

/// 订阅日志实时流的时间参数。
#[derive(Debug, Clone, Copy)]
pub struct LogStreamTiming {
    /// 两次读取日志的间隔，每次附带一个心跳。
    pub poll: Duration,
    /// 重新核对令牌与订阅归属的间隔。
    pub recheck: Duration,
}

impl Default for LogStreamTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(500),
            recheck: Duration::from_secs(5),
        }
    }
}

/// 订阅接口的可替换依赖。
#[derive(Clone)]
pub struct SubscriptionRuntime {
    /// 时刻来源。
    pub clock: Arc<dyn Clock>,
    /// 跨来源身份投影；正式服务注入 [`crate::media::ConverterProjector`]，未注入时只按原生身份与标题查找。
    pub projector: Arc<dyn IdentityProjector>,
    /// 订阅列表附带的执行状态；为 `None` 时读取搜索队列的任务表。
    pub execution: Option<Arc<dyn ExecutionStatusSource>>,
    /// 提交后的事件发布；为 `None` 时发往事件总线。
    pub publish: Option<PublishEvent>,
    /// 日志实时流的时间参数。
    pub logs: LogStreamTiming,
    /// 停止标志；服务关闭时置位，日志实时流随即结束。
    pub stop: StopFlag,
}

impl std::fmt::Debug for SubscriptionRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionRuntime")
            .finish_non_exhaustive()
    }
}

impl Default for SubscriptionRuntime {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            projector: Arc::new(NoProjection),
            execution: None,
            publish: None,
            logs: LogStreamTiming::default(),
            stop: StopFlag::default(),
        }
    }
}

impl AppState {
    /// 注入订阅接口的依赖（只生效一次）。
    pub fn set_subscriptions(&self, runtime: SubscriptionRuntime) {
        let _ = self.subscriptions.set(runtime);
    }

    /// 订阅接口的依赖；未注入时为系统时钟，没有身份投影。
    #[must_use]
    pub fn subscriptions(&self) -> SubscriptionRuntime {
        self.subscriptions
            .get_or_init(SubscriptionRuntime::default)
            .clone()
    }

    /// 一次请求的订阅查询。
    pub(crate) fn subscription_query(&self, service: &Arc<AuthService>) -> SubscriptionQuery {
        SubscriptionQuery::new(service.pool().clone(), self.subscriptions().projector)
    }

    /// 搜索批次与执行状态的读取。
    pub(crate) fn execution_status(service: &Arc<AuthService>) -> ExecutionStatus {
        ExecutionStatus::new(service.pool().clone())
    }

    /// 订阅列表附带的执行状态。
    pub(crate) fn execution_source(
        &self,
        service: &Arc<AuthService>,
    ) -> Arc<dyn ExecutionStatusSource> {
        self.subscriptions()
            .execution
            .unwrap_or_else(|| Arc::new(Self::execution_status(service)))
    }

    /// 订阅搜索的持久队列。
    pub(crate) fn search_queue(&self, service: &Arc<AuthService>) -> SearchQueue {
        SearchQueue::new(service.pool().clone(), self.subscriptions().clock)
    }

    /// 订阅写命令：提交后的事件发往事件总线，分类引用按活动策略解析。分类运行时不可用只影响带分类的修改。
    pub(crate) async fn subscription_service(
        &self,
        service: &Arc<AuthService>,
    ) -> SubscriptionService {
        let classification = self.classification(service).await.ok();
        let runtime = self.subscriptions();
        let publish = runtime.publish.unwrap_or_else(|| {
            let bus = self.event_bus().cloned();
            Arc::new(move |kind, payload| {
                if let Some(bus) = &bus {
                    bus.post(kind, Some(Value::Object(payload.clone())), None);
                }
                Ok(())
            })
        });
        SubscriptionService::new(
            service.pool().clone(),
            runtime.clock,
            publish,
            Arc::new(move || classification.as_ref()?.runtime.active().ok()),
        )
    }
}
