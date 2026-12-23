//! 插件用到的业务能力。

use std::sync::Arc;

use mp_mediaserver::emby::Emby;
use mp_recognize::ChainHandle;
use mp_runtime::event::BoxFuture;
use serde_json::Value;

/// TMDB 剧集组。
pub trait EpisodeGroups: Send + Sync {
    /// 一部剧的全部剧集组，没有时为空列表。
    fn groups(&self, tmdb_id: i64) -> BoxFuture<'_, Result<Vec<Value>, String>>;

    /// 一个剧集组里的各季与分集。
    fn seasons<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<Vec<Value>, String>>;
}

/// 接到主程序的识别链，用它的 TMDB 客户端查询。
#[derive(Debug, Clone)]
pub struct ChainGroups(pub ChainHandle);

const NO_TMDB: &str = "没有启用 TMDB";
const BAD_ANSWER: &str = "TMDB 返回的内容不对";

impl EpisodeGroups for ChainGroups {
    fn groups(&self, tmdb_id: i64) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let chain = self.0.current();
            let client = chain.tmdb().ok_or(NO_TMDB)?.api().client();
            match client.tv_episode_groups(tmdb_id).await {
                Ok(Value::Array(groups)) => Ok(groups),
                Ok(Value::Null) => Ok(Vec::new()),
                Ok(_) => Err(BAD_ANSWER.to_owned()),
                Err(cause) => Err(cause.to_string()),
            }
        })
    }

    fn seasons<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let chain = self.0.current();
            let client = chain.tmdb().ok_or(NO_TMDB)?.api().client();
            match client.group_episodes(group_id).await {
                Ok(Value::Array(seasons)) => Ok(seasons),
                Ok(_) => Err(BAD_ANSWER.to_owned()),
                Err(cause) => Err(cause.to_string()),
            }
        })
    }
}

/// 媒体服务器。
pub trait MediaServers: Send + Sync {
    /// 全部 Emby：配置里的名称与客户端。
    fn instances(&self) -> Vec<(String, Arc<Emby>)>;
}

/// 用到的主程序设置。
#[derive(Debug, Clone, Default)]
pub struct HostSettings {
    /// TMDB 图片域名（`TMDB_IMAGE_DOMAIN`）。
    pub image_domain: String,
    /// 下载图片用的代理。
    pub proxy: Option<String>,
    /// 视频文件的后缀（`RMT_MEDIAEXT`），带点。
    pub video_extensions: Vec<String>,
}
