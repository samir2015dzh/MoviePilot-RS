//! 站点自动签到（工单 #105）。

use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_plugin::Registration;
use mp_plugin_signin::SigninHost;
use mp_runtime::event::BoxFuture;
use mp_site_access::SiteAccess;

use super::Runtimes;

pub fn registrations(runtimes: &Runtimes<'_>) -> Vec<Registration> {
    let host = Arc::new(Sites {
        state: runtimes.state.clone(),
        auth: Arc::clone(runtimes.auth),
    });
    mp_plugin_signin::registrations(runtimes.auth.pool().clone(), host)
}

/// 站点访问。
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
}
