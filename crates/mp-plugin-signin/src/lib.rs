//! 占位

mod evidence;
mod refresh;
mod signin;
mod web;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use mp_plugin::{PluginContext, PluginError, PluginResult, Registration};
use mp_runtime::event::BoxFuture;
use mp_site::SiteRecord;
use mp_site_access::SiteAccess;
use mp_sitebridge::browser::BrowserCredentials;
use serde_json::{Map, Value};
use sqlx::PgPool;

/// 插件要用的宿主能力。
pub trait SigninHost: Send + Sync {
    /// 当前时刻。
    fn now(&self) -> Timestamp;
    /// 等一段时间再重试。
    fn pause(&self, time: Duration) -> BoxFuture<'_, ()>;
    /// 小于 `upper` 的随机数；`upper` 大于 0。
    fn random(&self, upper: usize) -> usize;
    /// 站点访问：站点资源、HTTP、浏览器仿真与访问统计。
    fn access(&self) -> Arc<SiteAccess>;
    /// 验证码识别服务的地址。
    fn ocr_host(&self) -> String;
    /// 用账号登录站点并保存 Cookie 与 UA，成功时为 `true`。只提交一次密码，登录页不在站点自己的主机上时不填写；调用方中途取消时
    /// 也要做完，应答与错误里不能有账号。
    fn login(
        &self,
        site: SiteRecord,
        credentials: BrowserCredentials,
    ) -> BoxFuture<'_, PluginResult<bool>>;
}

/// 按站点的锁。
#[derive(Default)]
struct Locks(Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>);

impl Locks {
    fn of(&self, site: i64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(site).or_default())
    }
}

/// 两个插件共用、重新加载后仍然保留的部分。
struct Shared {
    pool: PgPool,
    host: Arc<dyn SigninHost>,
    guard: refresh::Guard,
    known: refresh::Known,
    /// 正在自动登录的站点。
    logins: Locks,
    /// 正在签到的站点；接口与定时任务互相排队。
    visits: Locks,
    /// 一次只执行一轮。
    rounds: tokio::sync::Mutex<()>,
}

impl Shared {
    /// 程序时区的今天。
    fn today(&self, ctx: &PluginContext) -> String {
        let now = self.host.now().to_zoned_datetime(ctx.timezone());
        now.strftime("%Y-%m-%d").to_string()
    }
}

/// 登记两个插件。
#[must_use]
pub fn registrations(pool: PgPool, host: Arc<dyn SigninHost>) -> Vec<Registration> {
    let shared = Arc::new(Shared {
        guard: refresh::Guard::new(pool.clone()),
        pool,
        host,
        known: refresh::Known::default(),
        logins: Locks::default(),
        visits: Locks::default(),
        rounds: tokio::sync::Mutex::default(),
    });
    vec![
        signin::registration(Arc::clone(&shared)),
        refresh::registration(shared),
    ]
}

/// 配置里的开关，按 Python 的真值判断。
fn flag(config: &Map<String, Value>, key: &str) -> bool {
    config.get(key).is_some_and(web::truthy)
}

/// 放进独立任务里做完：插件停用时等待的一方会被取消，已经开始的操作不会。
async fn finish<T: Send + 'static>(
    work: impl Future<Output = PluginResult<T>> + Send + 'static,
) -> PluginResult<T> {
    use tracing::Instrument as _;
    let done = tokio::spawn(work.in_current_span()).await;
    done.map_err(|_| PluginError::new("内部错误"))?
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// 从原插件导出的契约，来源见 `tests/signin/contract.rs`。
    pub(crate) fn contract() -> Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/signin/scenarios.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }
}
