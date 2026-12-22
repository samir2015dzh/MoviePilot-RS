//! 图片代理的配置组合（工单 #91）。

use std::sync::{Arc, PoisonError};

use mp_auth::service::AuthService;
use mp_config::{NORMAL_USER_AGENT, Settings};
use mp_image::ImageConfig;
use mp_image::url::{normalize_image_domain, trusted_hosts};
use mp_library::MediaServerRuntime;

use crate::AppState;
use crate::response::ApiError;

/// 部署配置与已启用媒体服务器决定的部分，足够宿主自己发起的抓取使用（通知海报，工单 #87）。
#[must_use]
pub fn internal_config(settings: &Settings, mediaserver: &MediaServerRuntime) -> ImageConfig {
    let servers = mediaserver.configs(false);
    ImageConfig {
        allowed_domains: Vec::new(),
        allowed_private_ranges: settings.image_proxy_allowed_private_ranges.clone(),
        trusted_hosts: trusted_hosts(servers.iter().map(|server| server.config.as_ref())),
        secret: settings.resource_secret_key.clone(),
        proxy: mp_http::proxy_from_settings(settings),
        github_proxy: settings.github_proxy.clone(),
        user_agent: NORMAL_USER_AGENT.to_owned(),
    }
}

/// 图片代理接口的配置：另外允许 `SECURITY_IMAGE_DOMAINS`、全部站点地址与 `TMDB_IMAGE_DOMAIN`。
///
/// 站点地址每次读库，站点删除后立即失去授权（Python 缓存 60 秒并在写入时失效）。
pub(crate) async fn config(
    state: &AppState,
    service: &Arc<AuthService>,
) -> Result<ImageConfig, ApiError> {
    let mediaserver = state.mediaserver(service).await?;
    let mut conn = service.pool().acquire().await?;
    let sites = mp_site::repository::list(&mut conn)
        .await
        .map_err(|error| ApiError::internal(&error))?;
    drop(conn);
    let settings = service
        .settings_handle()
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let mut config = internal_config(&settings, &mediaserver);
    config
        .allowed_domains
        .clone_from(&settings.security_image_domains);
    let addresses = sites
        .iter()
        .flat_map(|site| [site.domain.as_deref(), Some(site.url.as_str())])
        .flatten()
        .chain([settings.tmdb_image_domain.as_str()]);
    config
        .allowed_domains
        .extend(addresses.filter_map(normalize_image_domain));
    Ok(config)
}
