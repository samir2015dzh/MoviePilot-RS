//! 插件用到的业务能力：下载器、站点资源与媒体识别，以及接到真实实现的适配。

use std::fmt;
use std::sync::Arc;

use mp_downloader::qbittorrent::Qbittorrent;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::{ChainHandle, RecognizeRequest};
use mp_resource::service::SitesApi;
use mp_runtime::event::BoxFuture;
use serde_json::Value;

/// 业务能力取不到时的原因，会写进日志，不带凭据。
pub type HostResult<T> = Result<T, String>;

/// 已配置的 qBittorrent 下载器。
pub trait Downloaders: Send + Sync {
    /// 启用的下载器名称，用作配置页选项。
    fn names(&self) -> Vec<String>;
    /// 已建立的实例，按配置次序。
    fn instances(&self) -> Vec<(String, Arc<Qbittorrent>)>;
}

/// 站点资源（Python `SitesHelper`）。
pub trait Sites: Send + Sync {
    /// 全部可用站点的名称。
    fn names(&self) -> BoxFuture<'_, HostResult<Vec<String>>>;
    /// 域名对应的站点名称；没有该站点时为 `None`。
    fn name_of<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<String>>>;
}

/// 识别出的标题与别名。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Titles {
    /// 标准标题。
    pub title: String,
    /// 别名。
    pub names: Vec<String>,
}

/// 媒体识别。
pub trait Media: Send + Sync {
    /// 当前的标题识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;
    /// 按解析出的元数据识别；`Ok(None)` 表示确认查无此片，暂时性失败返回错误。
    fn recognize<'a>(&'a self, meta: &'a mut MetaInfo)
    -> BoxFuture<'a, HostResult<Option<Titles>>>;
    /// TMDB 剧集的类型编号；查无此剧时为 `None`。
    fn tv_genres<'a>(&'a self, tmdb_id: &'a str) -> BoxFuture<'a, HostResult<Option<Vec<i64>>>>;
}

/// 随主程序设置变化的取值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostSettings {
    /// 算作动漫的 TMDB 类型编号（`ANIME_GENREIDS`）。
    pub anime_genres: Vec<i64>,
    /// 系统标签（`TORRENT_TAG`，逗号分隔）；“已整理”始终算在内。
    pub torrent_tag: String,
}

/// 接到站点资源；没有站点资源时等同于没有站点。
#[derive(Clone, Default)]
pub struct ResourceSites(pub Option<Arc<dyn SitesApi>>);

impl fmt::Debug for ResourceSites {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ResourceSites({})", self.0.is_some())
    }
}

fn site_name(indexer: &Value) -> Option<String> {
    let name = indexer.get("name")?.as_str()?;
    (!name.is_empty()).then(|| name.to_owned())
}

impl Sites for ResourceSites {
    fn names(&self) -> BoxFuture<'_, HostResult<Vec<String>>> {
        Box::pin(async {
            let Some(sites) = &self.0 else {
                return Ok(Vec::new());
            };
            let indexers = sites.indexers().await.map_err(|cause| cause.to_string())?;
            Ok(indexers.iter().filter_map(site_name).collect())
        })
    }

    fn name_of<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<String>>> {
        Box::pin(async move {
            let Some(sites) = &self.0 else {
                return Ok(None);
            };
            let indexer = sites
                .indexer(domain)
                .await
                .map_err(|cause| cause.to_string())?;
            Ok(site_name(&indexer))
        })
    }
}

/// 接到主程序的识别链。
#[derive(Debug, Clone)]
pub struct ChainMedia(pub ChainHandle);

impl Media for ChainMedia {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(self.0.current().parse_options())
    }

    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, HostResult<Option<Titles>>> {
        Box::pin(async move {
            let chain = self.0.current();
            let request = RecognizeRequest {
                mtype: Some(meta.media_type),
                ..RecognizeRequest::default()
            };
            let media = chain
                .recognize_media(Some(meta), request)
                .await
                .map_err(|cause| cause.to_string())?;
            let title = media.as_ref().and_then(|media| media.title()?.as_str());
            if let Some(title) = title.filter(|title| !title.is_empty()) {
                let names = media.as_ref().and_then(|media| media.get("names"));
                let names = names.and_then(Value::as_array);
                return Ok(Some(Titles {
                    title: title.to_owned(),
                    names: names
                        .into_iter()
                        .flatten()
                        .filter_map(|name| name.as_str().map(str::to_owned))
                        .collect(),
                }));
            }
            // 识别链把各来源的失败记进日志后同样返回“没有结果”；TMDB 只在确认查无此片时写未命中缓存，以此区分。
            let confirmed = chain
                .tmdb()
                .is_some_and(|tmdb| !tmdb.cache().get(meta).is_empty());
            if confirmed {
                Ok(None)
            } else {
                Err("识别服务暂时没有给出确定结果".to_owned())
            }
        })
    }

    fn tv_genres<'a>(&'a self, tmdb_id: &'a str) -> BoxFuture<'a, HostResult<Option<Vec<i64>>>> {
        Box::pin(async move {
            let Ok(id) = tmdb_id.parse::<i64>() else {
                return Ok(None);
            };
            let chain = self.0.current();
            let Some(tmdb) = chain.tmdb() else {
                return Err("没有启用 TMDB".to_owned());
            };
            let info = tmdb
                .api()
                .get_info(Some(MediaType::Tv), id, true)
                .await
                .map_err(|cause| cause.to_string())?;
            Ok(info.map(|info| genre_ids(info.get("genre_ids"))))
        })
    }
}

/// 读取类型编号列表。
pub(crate) fn genre_ids(value: Option<&Value>) -> Vec<i64> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}
