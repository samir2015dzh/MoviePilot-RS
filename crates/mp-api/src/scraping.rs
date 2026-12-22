//! 刮削链的组装：手动刮削接口（#90）与整理后自动刮削（#113）共用。

use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_scrape::{
    HttpImageFetcher, LocalScrapeStorage, ScrapeDeps, ScrapeSettings, ScrapingChain, ScrapingConfig,
};
use mp_transfer_flow::scrape::event_from_payload;
use serde_json::Value;

use crate::AppState;
use crate::media::MediaCatalog;
use crate::response::ApiError;
use crate::routes::system::system_config;

/// 刮削开关。
const SCRAPING_SWITCHES_KEY: &str = "ScrapingSwitchs";

/// 按当前配置组成刮削链；目录占用与停机状态全进程共用。
///
/// # Errors
///
/// 媒体查询服务不支持刮削，或刮削开关读取失败、内容无效。
pub async fn chain(
    state: &AppState,
    service: &Arc<AuthService>,
    catalog: &dyn MediaCatalog,
) -> Result<ScrapingChain, ApiError> {
    let sources = catalog
        .scrape_sources()
        .ok_or_else(|| ApiError::internal(&"媒体查询服务不支持刮削"))?;
    let switches = system_config(service, SCRAPING_SWITCHES_KEY).await?;
    let policies =
        ScrapingConfig::from_value(Some(&switches)).map_err(|error| ApiError::internal(&error))?;
    let settings = service.settings().clone();
    let scrape_settings = ScrapeSettings::from_settings(&settings);
    let deps = ScrapeDeps {
        storage: Arc::new(LocalScrapeStorage::new(state.storage(service))),
        modules: sources.modules,
        fetcher: Arc::new(HttpImageFetcher::from_settings(&settings)),
        recognizer: sources.recognizer,
        settings: Arc::new(move || scrape_settings.clone()),
        parse_options: sources.parse_options,
        temp_dir: std::env::temp_dir(),
    };
    Ok(ScrapingChain::new(deps, policies).with_control(state.scrape_control().clone()))
}

/// 处理一个 `metadata.scrape` 事件（Python `ScrapingChain.scrape_metadata_event`）：按当前的刮削开关与部署配置
/// 执行，已有文件只在事件要求时覆盖。单个文件或图片失败只记日志；调用方负责逐个处理事件。
///
/// # Errors
///
/// 刮削链组装失败，或刮削中断。
pub async fn scrape_event(
    state: &AppState,
    service: &Arc<AuthService>,
    payload: &Value,
) -> Result<(), ApiError> {
    let event = event_from_payload(payload);
    let catalog = state.media_catalog()?;
    let chain = chain(state, service, catalog.as_ref()).await?;
    chain
        .scrape_metadata_event(event)
        .await
        .map_err(|error| ApiError::internal(&error))
}
