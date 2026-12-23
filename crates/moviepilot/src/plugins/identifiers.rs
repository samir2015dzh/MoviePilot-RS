//! 识别词同步两件（工单 #101）。

use std::sync::Arc;
use std::time::Duration;

use mp_api::AppState;
use mp_plugin::{PluginError, PluginResult, Registration};
use mp_plugin_identifiers::{Edit, IdentifierHost, Network};
use mp_runtime::event::BoxFuture;

use super::Runtimes;

pub fn registrations(runtimes: &Runtimes<'_>) -> Vec<Registration> {
    let host: Arc<dyn IdentifierHost> = Arc::new(Identifiers(runtimes.state.clone()));
    mp_plugin_identifiers::registrations(&host)
}

/// 识别词插件的宿主能力：经设置接口同一条写入与刷新通道改写全局识别词。
struct Identifiers(AppState);

impl IdentifierHost for Identifiers {
    fn edit(&self, edit: Edit) -> BoxFuture<'_, PluginResult<()>> {
        Box::pin(async move {
            self.0
                .edit_system_config("CustomIdentifiers", |db, current| {
                    Box::pin(async move { edit(db, current).await.map_err(|error| error.0) })
                })
                .await
                .map_err(PluginError)
        })
    }

    fn network(&self) -> Network {
        let settings = self.0.auth().map(|auth| auth.settings().clone()).ok();
        Network {
            proxy: settings.as_ref().and_then(mp_http::proxy_from_settings),
            github_headers: settings.map_or_else(Vec::new, |settings| settings.github_headers()),
            timeout: Duration::from_secs(15),
            retry_delay: Duration::from_secs(5),
        }
    }
}
