//! 媒体服务器运行时与媒体存在性来源的组合（工单 #76）。

use std::sync::{Arc, PoisonError};

use mp_auth::service::AuthService;
use mp_download::existence::MediaServerItemCache;
use mp_library::{IdentityRecognizer, LibraryExistence, LocalLibrary, MediaServerRuntime};
use mp_mediaserver::emby::ClientDeps;
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use serde_json::Value;

use crate::AppState;
use crate::recognize::{BoxFuture, MediaRecognizer};
use crate::response::ApiError;
use crate::routes::system::system_config;
use crate::routes::transfer::{Naming, directory_helper};

/// 按当前系统配置 `MediaServers` 装配并连接各实例。
///
/// # Errors
///
/// 读取系统配置失败。
pub async fn assemble(service: &Arc<AuthService>) -> Result<MediaServerRuntime, sqlx::Error> {
    let configs = crate::store::system_config(service.pool(), "MediaServers").await?;
    let settings = Arc::clone(service.settings_handle());
    let superuser = Arc::new(move || {
        let settings = settings.read().unwrap_or_else(PoisonError::into_inner);
        Some(settings.superuser.clone())
    });
    Ok(MediaServerRuntime::assemble(configs, superuser, ClientDeps::default()).await)
}

/// 以识别服务实现的按编号识别。
struct Recognizer(Arc<dyn MediaRecognizer>);

impl IdentityRecognizer for Recognizer {
    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0
            .recognize_media(mtype, media_source, media_id, episode_group)
    }
}

/// 以当前配置组合媒体存在性来源。
pub(crate) async fn existence(
    state: &AppState,
    service: &Arc<AuthService>,
) -> Result<LibraryExistence, ApiError> {
    let naming = Naming::load(state, service).await?;
    let storages = system_config(service, "Storages")
        .await?
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let enabled = service.settings().local_exists_search;
    let local = LocalLibrary {
        enabled,
        directories: directory_helper(service, naming.resolver.clone()).await?,
        storages,
        storage: state.storage(service),
        options: naming.recognizer.parse_options(),
        settings: naming.settings,
        resolver: naming.resolver,
    };
    Ok(LibraryExistence::new(
        state.mediaserver(service).await?,
        MediaServerItemCache::new(service.pool().clone()),
        local,
        Arc::new(Recognizer(naming.recognizer)),
    ))
}
