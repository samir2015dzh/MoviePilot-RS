//! 插件用到的业务能力：下载器与站点资源，以及接到真实实现的适配。

use std::fmt;
use std::sync::Arc;

use mp_downloader::DownloaderConf;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_resource::service::SitesApi;
use mp_runtime::event::BoxFuture;
use serde_json::Value;

/// 业务能力取不到时的原因，会写进日志，不带凭据。
pub type HostResult<T> = Result<T, String>;

/// 已配置的 qBittorrent 下载器。
pub trait Downloaders: Send + Sync {
    /// 全部 qBittorrent 配置，包括停用的，按配置次序；其他类型不列出。
    fn configs(&self) -> Vec<DownloaderConf>;
    /// 已建立的实例。
    fn instance(&self, name: &str) -> Option<Arc<Qbittorrent>>;
}

/// 索引里的一个站点。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Site {
    /// 名称。
    pub name: String,
    /// 站点地址。
    pub url: String,
}

/// 站点资源（Python `SitesHelper`）。
pub trait Sites: Send + Sync {
    /// 域名对应的站点；没有该站点时为 `None`，暂时查不了返回错误。
    fn site<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<Site>>>;
}

/// 接到站点资源；没有站点资源时等同于没有站点。
#[derive(Clone, Default)]
pub struct ResourceSites(pub Option<Arc<dyn SitesApi>>);

impl fmt::Debug for ResourceSites {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ResourceSites({})", self.0.is_some())
    }
}

impl Sites for ResourceSites {
    fn site<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<Site>>> {
        Box::pin(async move {
            let Some(sites) = &self.0 else {
                return Ok(None);
            };
            let indexer = sites
                .indexer(domain)
                .await
                .map_err(|cause| cause.to_string())?;
            let text = |key: &str| {
                let value = indexer.get(key).and_then(Value::as_str);
                value.unwrap_or_default().to_owned()
            };
            let found = indexer.as_object().is_some_and(|map| !map.is_empty());
            Ok(found.then(|| Site {
                name: text("name"),
                url: text("domain"),
            }))
        })
    }
}
