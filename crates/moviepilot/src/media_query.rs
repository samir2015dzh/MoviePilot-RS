//! 媒体查询接口的组装（工单 #77、#79）：搜索与详情、TMDB 共享关系、订阅的身份投影与媒体识别。

use std::sync::{Arc, PoisonError, RwLock};

use mp_api::AppState;
use mp_api::media::{ChainCatalog, ConverterProjector, MediaCatalog, mapping_config};
use mp_api::subscriptions::{ChainMedia, SubscriptionRuntime};
use mp_config::Settings;
use mp_recognize::mapping::client::MediaMappingClient;
use mp_recognize::mapping::lookup::MediaMappingLookup;
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_recognize::{IdentityConverter, MediaMappingPort, RecognitionChain};

/// 把媒体查询的依赖注入接口层；返回共享关系与 Seerr 通知共用的后台任务，停机时要关闭它们。
///
/// 共享关系的开关（`MEDIA_RECOGNIZE_SHARE`、`MP_SERVER_HOST`）每次调用读取当前配置，修改后立即生效；图片与来源
/// 查询沿用识别链启动时的配置。
pub fn assemble(
    state: &AppState,
    chain: &Arc<RecognitionChain>,
    settings: &Arc<RwLock<Settings>>,
) -> BackgroundTasks {
    let started = Arc::new(
        settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    );
    let catalog: Arc<dyn MediaCatalog> =
        Arc::new(ChainCatalog::from_settings(Arc::clone(chain), &started));
    state.set_media_catalog(Arc::clone(&catalog));

    let tasks = BackgroundTasks::default();
    let port: Arc<dyn MediaMappingPort> = Arc::new(MediaMappingClient::new(
        mapping_config(Arc::clone(settings)),
        tasks.clone(),
    ));
    let converter = IdentityConverter::new(Arc::clone(chain), Some(Arc::clone(&port)));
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
        media: Some(Arc::new(ChainMedia::new(Arc::clone(chain), catalog))),
        background: tasks.clone(),
        ..SubscriptionRuntime::default()
    });
    tasks
}
