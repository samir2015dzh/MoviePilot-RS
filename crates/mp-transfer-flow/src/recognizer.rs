//! 整理工作流使用的媒体识别端口（Python `MediaChain().recognize_by_meta`/`recognize_media`/
//! `supplement_tmdb_info`、`obtain_images` 与 `TmdbChain().tmdb_episodes`）。
//!
//! 正式装配由 `mp-api` 基于 `mp-recognize` 识别链实现；契约测试注入按文件名查表的桩实现。

use std::future::Future;
use std::pin::Pin;

use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use serde_json::Value;

/// 装箱的 `Send` 异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 按元数据识别的请求参数（`recognize_by_meta(meta, mtype=..., media_source=..., media_id=...)`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaQuery {
    /// 限定的媒体类型。
    pub mtype: Option<MediaType>,
    /// 请求的识别来源。
    pub media_source: Option<String>,
    /// 来源原生标识（与来源成对传入）。
    pub media_id: Option<String>,
    /// 剧集组。
    pub episode_group: Option<String>,
}

/// 按来源与编号识别的请求参数（`recognize_media(mtype=..., media_source=..., media_id=..., episode_group=...)`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdQuery {
    /// 限定的媒体类型。
    pub mtype: Option<MediaType>,
    /// 来源。
    pub media_source: String,
    /// 来源原生标识。
    pub media_id: String,
    /// 剧集组。
    pub episode_group: Option<String>,
}

/// 整理识别端口。识别失败按“未识别”处理（Python 识别链内部吞掉异常后返回 `None`）。
pub trait FlowRecognizer: Send + Sync {
    /// 按元数据识别（会补全图片；元数据可能被识别模块改写）。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: MetaQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>>;

    /// 按来源与编号识别。
    fn recognize_media(&self, query: IdQuery) -> BoxFuture<'_, Option<MediaInfo>>;

    /// 显式编号识别后补充图片（`obtain_images`）；默认原样返回。
    fn obtain_images(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async move { media })
    }

    /// 为非 TMDB 主源补充 TMDB 辅助信息（`supplement_tmdb_info`）；默认原样返回。
    fn supplement_tmdb_info<'a>(
        &'a self,
        media: MediaInfo,
        meta: &'a MetaInfo,
    ) -> BoxFuture<'a, MediaInfo> {
        let _ = meta;
        Box::pin(async move { media })
    }

    /// TMDB 某季（或剧集组某组）的全部集信息；无结果时为空。
    fn tmdb_episodes<'a>(
        &'a self,
        tmdbid: i64,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>>;
}
