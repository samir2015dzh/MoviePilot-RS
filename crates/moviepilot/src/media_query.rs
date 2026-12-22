//! 媒体查询接口的组装（工单 #77、#79）：搜索与详情、TMDB 共享关系、订阅的身份投影与媒体识别。

use std::sync::{Arc, PoisonError, RwLock};

use mp_api::AppState;
use mp_api::media::{ChainCatalog, ConverterProjector, mapping_config};
use mp_api::subscriptions::SubscriptionRuntime;
use mp_config::Settings;
use mp_recognize::mapping::client::MediaMappingClient;
use mp_recognize::mapping::lookup::MediaMappingLookup;
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_recognize::{ChainHandle, IdentityConverter, MediaMappingPort};

/// 把媒体查询的依赖注入接口层；返回共享关系与 Seerr 通知共用的后台任务，停机时要关闭它们。
///
/// 共享关系的开关（`MEDIA_RECOGNIZE_SHARE`、`MP_SERVER_HOST`）每次调用读取当前配置，修改后立即生效；图片与来源
/// 查询随识别链在配置变更时重建（见 [`crate::config_reload`]）。
pub fn assemble(
    state: &AppState,
    chain: &ChainHandle,
    settings: &Arc<RwLock<Settings>>,
) -> BackgroundTasks {
    let started = Arc::new(
        settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    );
    state.set_media_catalog(Arc::new(ChainCatalog::from_settings(
        chain.current(),
        &started,
    )));

    let tasks = BackgroundTasks::default();
    let port: Arc<dyn MediaMappingPort> = Arc::new(MediaMappingClient::new(
        mapping_config(Arc::clone(settings)),
        tasks.clone(),
    ));
    let converter = IdentityConverter::new(chain.clone(), Some(Arc::clone(&port)));
    let matcher = converter.clone();
    state.set_media_mapping_lookup(Arc::new(MediaMappingLookup::new(
        Some(Arc::clone(&port)),
        Arc::new(move |query| {
            let matcher = matcher.clone();
            Box::pin(async move { Ok(matcher.match_mapping(&query).await) })
        }),
        tasks.clone(),
    )));
    state.set_media_mapping(port);
    state.set_subscriptions(SubscriptionRuntime {
        projector: Arc::new(ConverterProjector(converter)),
        media: Some(state.chain_media(chain.clone())),
        background: tasks.clone(),
        ..SubscriptionRuntime::default()
    });
    tasks
}
