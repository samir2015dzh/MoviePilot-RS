//! 辅助进程替身回调的宿主实现：读部署配置（[`mp_sitebridge::settings_value`]）、读站点表（#60 的站点仓储）、
//! 用 `mp-http` 发请求（[`mp_sitebridge::send_with_mp_http`]）。
//!
//! 站点表只开放扩展会用到的读方法（2026-12-21 用真资源包确认的是 `list_active` 与 `get_by_domain`，另给
//! `list`、`list_order_by_pri`、`get`、`get_by_name`）；写方法一律返回“未实现”，替身转成 `NotImplementedError`
//! 并在主进程留警告日志，便于发现扩展的新调用。

use std::sync::{Arc, PoisonError, RwLock};

use mp_config::Settings;
use mp_site::{SiteFilter, SiteRecord, repository};
use mp_sitebridge::{
    BoxFuture, HostError, HostErrorKind, HostServices, HttpRequest, HttpResponse, SiteOperReply,
    send_with_mp_http, settings_value,
};
use serde_json::{Map, Value};
use sqlx::PgPool;

/// 站点行（Python ORM `Site` 的全部列）。
#[must_use]
pub fn site_row(site: &SiteRecord) -> Map<String, Value> {
    let mut row = match site.to_schema() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    row.insert(
        "lst_mod_date".into(),
        site.lst_mod_date.clone().map_or(Value::Null, Value::String),
    );
    row
}

/// 生产用宿主能力。
#[derive(Debug, Clone)]
pub struct PgHostServices {
    settings: Arc<RwLock<Settings>>,
    pool: PgPool,
    app_version: String,
}

impl PgHostServices {
    /// `app_version` 为带前缀的发布版本（`USER_AGENT` 用）。
    #[must_use]
    pub fn new(settings: Arc<RwLock<Settings>>, pool: PgPool, app_version: String) -> Self {
        Self {
            settings,
            pool,
            app_version,
        }
    }

    async fn site_oper_inner(
        &self,
        method: &str,
        args: &[Value],
        kwargs: &Map<String, Value>,
    ) -> Result<SiteOperReply, HostError> {
        let arg = |index: usize, name: &str| args.get(index).or_else(|| kwargs.get(name));
        let db = |e: &dyn std::fmt::Display| HostError::new(HostErrorKind::Other, e.to_string());
        let mut conn = self.pool.acquire().await.map_err(|e| db(&e))?;
        let rows =
            |sites: Vec<SiteRecord>| SiteOperReply::Sites(sites.iter().map(site_row).collect());
        let one = |site: Option<SiteRecord>| SiteOperReply::Site(site.as_ref().map(site_row));
        match method {
            "list" => Ok(rows(repository::list(&mut conn).await.map_err(|e| db(&e))?)),
            "list_active" => Ok(rows(
                repository::list_active(&mut conn)
                    .await
                    .map_err(|e| db(&e))?,
            )),
            "list_order_by_pri" => Ok(rows(
                repository::list_ordered(&mut conn, &SiteFilter::default(), None)
                    .await
                    .map_err(|e| db(&e))?,
            )),
            "get" => {
                let id = arg(0, "sid").and_then(Value::as_i64).unwrap_or(-1);
                Ok(one(repository::get(&mut conn, id)
                    .await
                    .map_err(|e| db(&e))?))
            }
            "get_by_domain" => {
                let domain = arg(0, "domain").and_then(Value::as_str).unwrap_or_default();
                Ok(one(repository::get_by_domain(&mut conn, domain)
                    .await
                    .map_err(|e| db(&e))?))
            }
            "get_by_name" => {
                let name = arg(0, "name").and_then(Value::as_str).unwrap_or_default();
                Ok(one(repository::get_by_name(&mut conn, name)
                    .await
                    .map_err(|e| db(&e))?))
            }
            _ => {
                tracing::warn!("站点资源扩展调用了未实现的 SiteOper.{method}");
                Err(HostError::unsupported(method))
            }
        }
    }
}

impl HostServices for PgHostServices {
    fn config(&self, name: &str) -> Option<Value> {
        let settings = self.settings.read().unwrap_or_else(PoisonError::into_inner);
        settings_value(&settings, &self.app_version, name)
    }

    fn site_oper<'a>(
        &'a self,
        method: &'a str,
        args: &'a [Value],
        kwargs: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<SiteOperReply, HostError>> {
        Box::pin(self.site_oper_inner(method, args, kwargs))
    }

    fn http(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, HostError>> {
        Box::pin(send_with_mp_http(request))
    }
}
