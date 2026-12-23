//! 站点数据统计（工单 #104）。

use std::sync::Arc;

use jiff::Timestamp;
use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_plugin::{PluginError, PluginResult, Registration};
use mp_plugin_sitestatistic::{Refreshed, SiteHost};
use mp_runtime::event::BoxFuture;
use serde_json::Value;

use super::Runtimes;

/// 定时服务里的「站点数据刷新」，见 [`crate::site_data`]。
const REFRESH_JOB: &str = "sitedata_refresh";

pub fn registration(runtimes: &Runtimes<'_>) -> Registration {
    let host = Arc::new(Sites {
        state: runtimes.state.clone(),
        auth: Arc::clone(runtimes.auth),
    });
    mp_plugin_sitestatistic::registration(runtimes.auth.pool().clone(), host)
}

/// 站点资源与站点数据刷新。
struct Sites {
    state: AppState,
    auth: Arc<AuthService>,
}

impl SiteHost for Sites {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn refresh_all(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            match self.state.scheduler() {
                Some(scheduler) => scheduler.start(REFRESH_JOB, None).await,
                None => false,
            }
        })
    }

    fn refresh<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, PluginResult<Refreshed>> {
        Box::pin(async move {
            let sites = self.state.sites_api().map_err(|e| PluginError(e.message))?;
            let site = sites.indexer(domain).await;
            let site = site.map_err(|e| PluginError(format!("站点资源不可用：{e}")))?;
            if site.as_object().is_none_or(serde_json::Map::is_empty) {
                return Ok(Refreshed::Unknown);
            }
            let data = self.state.site_data(&self.auth);
            // 另起一个任务，插件停用或请求中断时也刷新到底：未读消息已在站点标记已读，不能丢掉通知。
            let done = tokio::spawn(async move { data.refresh(&site).await });
            let done = done.await.map_err(PluginError::new)?.map_err(PluginError)?;
            let Some(data) = done else {
                return Ok(Refreshed::Failed(String::new()));
            };
            // 没有用户标识就是没有登录成功，数据没有保存。
            let user = data.get("userid").unwrap_or(&Value::Null);
            if user.is_null() || user == "" || user == 0 {
                let reason = data.get("err_msg").and_then(Value::as_str);
                return Ok(Refreshed::Failed(reason.unwrap_or_default().to_owned()));
            }
            Ok(Refreshed::Done(data))
        })
    }
}
