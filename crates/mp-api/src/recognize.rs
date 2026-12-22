//! 媒体识别服务：整理命名接口与递归重命名用到的识别入口（Python `MediaChain.recognize_by_path`、
//! `MediaChain.recognize_by_meta` 与 `TheMovieDbModule.tmdb_episodes`）。
//!
//! 处理函数只依赖 [`MediaRecognizer`]，正式服务注入 [`ChainRecognizer`]（`mp-recognize` 识别链），
//! 契约测试注入按名称查表的桩实现。识别选项（自定义识别词、制作组、占位符、内容变体与媒体扩展名）
//! 用 [`load_parse_options`] 从系统配置与部署配置读取。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use mp_meta::{MediaType, MetaInfo, ParseOptions, ParseOptionsInput};
use mp_recognize::{
    ChainFlavor, ChainHandle, MediaInfo, MetaRequest, RecognitionChain, RecognizeRequest,
};
use serde_json::Value;
use sqlx::PgPool;

/// 装箱的 `Send` 异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `recognize_by_meta` 的请求级参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaQuery {
    /// 限定的媒体类型。
    pub mtype: Option<MediaType>,
    /// 请求的识别来源（已规范化）。
    pub media_source: Option<String>,
    /// 已识别的来源原生标识（与来源成对传入）。
    pub media_id: Option<String>,
    /// 剧集组。
    pub episode_group: Option<String>,
}

/// 媒体识别服务。
pub trait MediaRecognizer: Send + Sync + std::fmt::Debug {
    /// 解析标题与路径用的识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;

    /// `recognize_by_path`：按文件路径解析元数据并识别；返回元数据与识别结果。
    fn recognize_by_path<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>>;

    /// `recognize_by_meta`：按已解析的元数据识别（元数据可能被识别模块改写）。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;

    /// `run_module("clear_cache")` 中 TMDB 与豆瓣的部分：清空接口响应缓存与识别缓存（会写识别缓存文件，在阻塞
    /// 线程上调用）；默认没有缓存。
    fn clear_cache(&self) {}

    /// `tmdb_episodes`：TMDB 某季（或剧集组某组）的全部集信息；无结果或查询失败时为空。
    fn tmdb_episodes<'a>(
        &'a self,
        tmdbid: Option<i64>,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>>;

    /// `MediaChain().async_recognize_media(media_source, media_id, mtype)`：按来源与编号读取完整媒体
    /// 详情（分类影响分析重新读取历史媒体用）；默认没有结果。
    fn recognize_by_id<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        mtype: MediaType,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let _ = (media_source, media_id, mtype);
        Box::pin(async { Ok(None) })
    }

    /// `MediaChain().recognize_media(meta=…, mtype=…, media_source=…, media_id=…, episode_group=…)`：带元数据的
    /// 显式身份识别（未给剧集组时取元数据的，元数据可能被识别模块改写）；默认忽略元数据，按
    /// [`Self::recognize_media`] 识别。
    fn recognize_media_with_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let episode_group = episode_group
            .map(str::to_owned)
            .or_else(|| meta.episode_group.clone());
        Box::pin(async move {
            self.recognize_media(mtype, media_source, media_id, episode_group.as_deref())
                .await
        })
    }

    /// `MediaChain().recognize_media(mtype=…, media_source=…, media_id=…, episode_group=…)`：整理工作流按
    /// 显式身份或下载记录身份识别；默认没有结果。
    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let _ = (mtype, media_source, media_id, episode_group);
        Box::pin(async { Ok(None) })
    }

    /// `MediaChain().async_supplement_media_info(mediainfo)`：补充其他来源的别名与标准字段；默认没有补充。
    fn supplement_media_info<'a>(
        &'a self,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let _ = media;
        Box::pin(async { Ok(None) })
    }
}

/// 基于 `mp-recognize` 识别链的实现；每次调用取当前的识别链，配置变更后换链即生效。
#[derive(Debug)]
pub struct ChainRecognizer {
    chain: ChainHandle,
}

impl ChainRecognizer {
    /// 包装识别链。
    #[must_use]
    pub fn new(chain: impl Into<ChainHandle>) -> Self {
        Self {
            chain: chain.into(),
        }
    }

    /// 按部署配置与识别选项装配识别链（TMDB、豆瓣、识别缓存与共享识别）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, parse_options: Arc<ParseOptions>) -> Self {
        Self::new(RecognitionChain::from_settings(
            settings,
            crate::catalog::app_version(),
            parse_options,
        ))
    }

    /// 可替换的识别链。
    #[must_use]
    pub fn chain(&self) -> &ChainHandle {
        &self.chain
    }
}

impl MediaRecognizer for ChainRecognizer {
    fn clear_cache(&self) {
        let chain = self.chain.current();
        if let Some(tmdb) = chain.tmdb() {
            tracing::info!("开始清除TMDB缓存 ...");
            tmdb.api().clear_cache();
            tmdb.cache().clear();
            tracing::info!("TMDB缓存清除完成");
        }
        if let Some(douban) = chain.douban() {
            douban.module().clear_cache();
        }
    }

    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(self.chain.current().parse_options())
    }

    fn recognize_by_path<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async move {
            self.chain
                .current()
                .recognize_by_path(path, MetaRequest::default())
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            let request = MetaRequest {
                mtype: query.mtype,
                media_source: query.media_source.as_deref(),
                media_id: query.media_id.as_deref(),
                episode_group: query.episode_group.as_deref(),
            };
            self.chain
                .current()
                .recognize_by_meta(meta, request)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn recognize_by_id<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        mtype: MediaType,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            self.chain
                .current()
                .recognize_media(
                    None,
                    RecognizeRequest {
                        mtype: Some(mtype),
                        media_source: Some(media_source),
                        media_id: Some(media_id),
                        flavor: ChainFlavor::Media,
                        ..RecognizeRequest::default()
                    },
                )
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            self.chain
                .current()
                .recognize_media(
                    None,
                    RecognizeRequest {
                        mtype,
                        media_source: Some(media_source),
                        media_id: Some(media_id),
                        episode_group,
                        flavor: ChainFlavor::Media,
                        ..RecognizeRequest::default()
                    },
                )
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn recognize_media_with_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            self.chain
                .current()
                .recognize_media(
                    Some(meta),
                    RecognizeRequest {
                        mtype,
                        media_source: Some(media_source),
                        media_id: Some(media_id),
                        episode_group,
                        flavor: ChainFlavor::Media,
                        ..RecognizeRequest::default()
                    },
                )
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn supplement_media_info<'a>(
        &'a self,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            Ok(Some(
                self.chain
                    .current()
                    .supplement_media_info(media.clone())
                    .await,
            ))
        })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        tmdbid: Option<i64>,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let chain = self.chain.current();
            let Some(tmdb) = chain.tmdb() else {
                return Vec::new();
            };
            let detail = match (episode_group.filter(|g| !g.is_empty()), tmdbid) {
                (Some(group), _) => tmdb.api().get_tv_group_detail(group, season).await,
                (None, Some(tmdbid)) => tmdb.api().get_tv_season_detail(tmdbid, season).await,
                (None, None) => return Vec::new(),
            };
            match detail.get("episodes") {
                Some(Value::Array(episodes)) => episodes
                    .iter()
                    .filter(|episode| episode.is_object())
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            }
        })
    }
}

/// 识别选项的原始配置（系统配置 `CustomIdentifiers`、`CustomReleaseGroups`、`Customization`、
/// `ContentVariantRules` 的值）。
#[derive(Debug, Clone, Default)]
pub struct ParseConfig {
    /// `CustomIdentifiers`。
    pub custom_identifiers: Value,
    /// `CustomReleaseGroups`。
    pub custom_release_groups: Value,
    /// `Customization`。
    pub customization: Value,
    /// `ContentVariantRules`。
    pub content_variant_rules: Value,
}

impl ParseConfig {
    /// 从系统配置读取。
    pub async fn load(pool: &PgPool) -> Result<Self, sqlx::Error> {
        Ok(Self {
            custom_identifiers: crate::store::system_config(pool, "CustomIdentifiers").await?,
            custom_release_groups: crate::store::system_config(pool, "CustomReleaseGroups").await?,
            customization: crate::store::system_config(pool, "Customization").await?,
            content_variant_rules: crate::store::system_config(pool, "ContentVariantRules").await?,
        })
    }

    /// 按 Python `_rust_default_parse_options` 的口径组装识别选项；媒体扩展名为
    /// `RMT_MEDIAEXT + RMT_SUBEXT + RMT_AUDIOEXT`。
    #[must_use]
    pub fn parse_options(&self, settings: &mp_config::Settings) -> Arc<ParseOptions> {
        let strings = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        // 制作组：列表去掉空项；历史文本值按一条规则处理。
        let release_groups = match &self.custom_release_groups {
            Value::String(text) if !text.is_empty() => vec![text.clone()],
            other => strings(other)
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
        };
        // 自定义占位符：历史文本值按换行、`|`、`;` 拆分。
        let customization = match &self.customization {
            Value::String(text) => mp_meta::normalize_customization_str(text),
            other => strings(other),
        };
        // 内容变体：历史文本值按换行、`;` 拆分；去空白、跳过空行与 `#` 注释。
        let variant_items: Vec<String> = match &self.content_variant_rules {
            Value::String(text) => text
                .replace('\n', ";")
                .split(';')
                .map(str::to_owned)
                .collect(),
            Value::Array(items) => items
                .iter()
                .map(|item| match item {
                    Value::String(s) => s.clone(),
                    Value::Null => "None".to_owned(),
                    Value::Bool(true) => "True".to_owned(),
                    Value::Bool(false) => "False".to_owned(),
                    other => other.to_string(),
                })
                .collect(),
            _ => Vec::new(),
        };
        let content_variant_rules = variant_items
            .into_iter()
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty() && !item.starts_with('#'))
            .collect();
        let media_exts = settings
            .rmt_mediaext
            .iter()
            .chain(&settings.rmt_subext)
            .chain(&settings.rmt_audioext)
            .cloned()
            .collect();
        ParseOptions::from_input(ParseOptionsInput {
            global_custom_words: strings(&self.custom_identifiers),
            media_exts: Some(media_exts),
            video_exts: Some(settings.rmt_mediaext.clone()),
            custom_release_groups: release_groups,
            customization_patterns: customization,
            content_variant_rules,
            streaming_platforms: None,
        })
    }
}

/// 读取系统配置并组装识别选项。
pub async fn load_parse_options(
    pool: &PgPool,
    settings: &mp_config::Settings,
) -> Result<Arc<ParseOptions>, sqlx::Error> {
    Ok(ParseConfig::load(pool).await?.parse_options(settings))
}
