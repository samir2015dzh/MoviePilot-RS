//! 站点自动签到与站点自动更新（工单 #105）。

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_plugin::{PluginError, PluginResult, Registration};
use mp_plugin_signin::SigninHost;
use mp_runtime::event::BoxFuture;
use mp_site::SiteRecord;
use mp_site_access::SiteAccess;
use mp_sitebridge::browser::BrowserCredentials;

use super::Runtimes;

pub fn registrations(runtimes: &Runtimes<'_>) -> Vec<Registration> {
    let host = Arc::new(Sites {
        state: runtimes.state.clone(),
        auth: Arc::clone(runtimes.auth),
    });
    mp_plugin_signin::registrations(runtimes.auth.pool().clone(), host)
}

/// 站点访问与登录。
struct Sites {
    state: AppState,
    auth: Arc<AuthService>,
}

impl SigninHost for Sites {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn pause(&self, time: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(time))
    }

    fn random(&self, upper: usize) -> usize {
        let number = getrandom::u32().unwrap_or_default();
        usize::try_from(number).unwrap_or_default() % upper
    }

    fn access(&self) -> Arc<SiteAccess> {
        self.state.site_access(&self.auth)
    }

    fn ocr_host(&self) -> String {
        self.auth.settings().ocr_host.clone()
    }

    fn login(
        &self,
        site: SiteRecord,
        credentials: BrowserCredentials,
    ) -> BoxFuture<'_, PluginResult<bool>> {
        Box::pin(async {
            let done = self.state.login_site(site, credentials).await;
            done.map_err(PluginError)
        })
    }
}
