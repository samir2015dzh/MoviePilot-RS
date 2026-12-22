//! 媒体服务器查询（Python `MediaServerChain`）。返回给前端的图片地址都带代理签名；模块失败时没有结果。

use mp_mediaserver::emby::ItemsCursor;
use mp_mediaserver::{
    MediaServerItem, MediaServerLibrary, MediaServerPlayItem, MediaServerQueryOptions,
    MediaServerSeasonInfo, StrOrInt,
};
use serde_json::Value;
use tracing::error;

use crate::runtime::MediaServerRuntime;
use crate::sign::sign_url;

/// 媒体服务器处理链；`secret` 为图片签名密钥（`RESOURCE_SECRET_KEY`）。
#[derive(Debug, Clone)]
pub struct MediaServerChain {
    runtime: MediaServerRuntime,
    secret: String,
}

/// `str(item.item_id or item.id or "")`。
fn item_key(item: &MediaServerItem) -> String {
    match (&item.item_id, &item.id) {
        (Some(id), _) if !id.is_empty() => id.clone(),
        (_, Some(StrOrInt::Str(id))) => id.clone(),
        (_, Some(StrOrInt::Int(id))) if *id != 0 => id.to_string(),
        _ => String::new(),
    }
}

impl MediaServerChain {
    /// 组合。
    #[must_use]
    pub fn new(runtime: MediaServerRuntime, secret: impl Into<String>) -> Self {
        Self {
            runtime,
            secret: secret.into(),
        }
    }

    fn sign_optional(&self, image: &mut Option<String>) {
        if let Some(url) = image {
            *url = sign_url(url, &self.secret);
        }
    }

    fn sign_items(
        &self,
        items: Option<Vec<MediaServerPlayItem>>,
        server: &str,
    ) -> Option<Vec<MediaServerPlayItem>> {
        let mut items = items?;
        for item in &mut items {
            if !server.is_empty() && item.server.as_ref().is_none_or(String::is_empty) {
                item.server = Some(server.to_owned());
            }
            self.sign_optional(&mut item.image);
        }
        Some(items)
    }

    /// `librarys`：全部媒体库。
    pub async fn librarys(
        &self,
        server: &str,
        username: Option<&str>,
        hidden: bool,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerLibrary>> {
        let result = self
            .runtime
            .module()
            .mediaserver_librarys(Some(server), username, hidden, query)
            .await;
        let mut libraries = match result {
            Ok(libraries) => libraries?,
            Err(err) => {
                error!("运行模块 mediaserver_librarys 出错：{}", err.message);
                return None;
            }
        };
        for library in &mut libraries {
            self.sign_optional(&mut library.image);
            if let Some(images) = &mut library.image_list {
                images.retain(|image| !image.is_empty());
                for image in images {
                    *image = sign_url(image, &self.secret);
                }
            }
        }
        Some(libraries)
    }

    /// `items`：枚举媒体库条目；没有对应服务器时为 `None`。
    #[must_use]
    pub fn items(
        &self,
        server: &str,
        library_id: Value,
        query: Option<MediaServerQueryOptions>,
    ) -> Option<ItemsCursor> {
        self.runtime
            .module()
            .mediaserver_items(Some(server), library_id, Some(0), Some(-1), query)
    }

    /// `items_count`：媒体库可同步的条目总数。
    pub async fn items_count(&self, server: &str, library_id: &Value) -> Option<i64> {
        self.runtime
            .module()
            .mediaserver_items_count(Some(server), library_id)
            .await
    }

    /// `find_item`：在指定（缺省为全部已启用）的媒体服务器中查找条目，返回所属服务器与条目。
    pub async fn find_item(
        &self,
        item_id: &str,
        server: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<(String, MediaServerItem)> {
        if item_id.is_empty() {
            return None;
        }
        let servers = match server.filter(|s| !s.is_empty()) {
            Some(server) => vec![server.to_owned()],
            None => self.runtime.server_names(),
        };
        for server in servers {
            let item = self
                .runtime
                .module()
                .mediaserver_iteminfo(Some(&server), item_id, query)
                .await;
            if let Some(item) = item
                && item_key(&item) == item_id
            {
                return Some((server, item));
            }
        }
        None
    }

    /// `episodes`：剧集的季与集号。
    pub async fn episodes(
        &self,
        server: &str,
        item_id: &str,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerSeasonInfo>> {
        self.runtime
            .module()
            .mediaserver_tv_episodes(Some(server), &Value::from(item_id), query)
            .await
    }

    /// `get_season_episode_ids`：一季的集号与条目编号。
    pub async fn season_episode_ids(
        &self,
        server: &str,
        item_id: &str,
        season: i64,
    ) -> Vec<(i64, String)> {
        self.runtime
            .module()
            .mediaserver_season_episode_ids(Some(server), &Value::from(item_id), season, None)
            .await
            .unwrap_or_default()
    }

    /// `playing`：继续观看。
    pub async fn playing(
        &self,
        server: &str,
        count: Option<i64>,
        username: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerPlayItem>> {
        let items = self
            .runtime
            .module()
            .mediaserver_playing(Some(server), count, username, query)
            .await;
        self.sign_items(items, server)
    }

    /// `latest`：最新入库。
    pub async fn latest(
        &self,
        server: &str,
        count: Option<i64>,
        username: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerPlayItem>> {
        let items = self
            .runtime
            .module()
            .mediaserver_latest(Some(server), count, username, query)
            .await;
        self.sign_items(items, server)
    }
}
