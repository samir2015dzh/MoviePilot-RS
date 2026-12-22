//! 豆瓣模块的识别入口（Python `DoubanModule.async_recognize_media` 与 `_project_video_recognition`）。
//!
//! 匹配与详情查询由 [`mp_media::DoubanModule::recognize_media`] 完成，这里把结果投影为 [`MediaInfo`]，
//! 并把模块回写的媒体类型同步到调用方的元数据。

use mp_media::DoubanModule;
use mp_media::text::py_str;
use mp_media::tmdb::MatchMeta;
use mp_meta::{MediaType, MetaInfo};

use crate::error::ModuleError;
use crate::identity::{self, DOUBAN};
use crate::media_info::MediaInfo;
use crate::projection::ProjectionContext;

/// 豆瓣识别模块。
#[derive(Debug)]
pub struct DoubanRecognizer {
    module: DoubanModule,
    projection: ProjectionContext,
}

impl DoubanRecognizer {
    /// 由豆瓣模块与投影配置构造。
    #[must_use]
    pub fn new(module: DoubanModule, projection: ProjectionContext) -> Self {
        Self { module, projection }
    }

    /// 底层模块。
    #[must_use]
    pub fn module(&self) -> &DoubanModule {
        &self.module
    }

    /// 媒体信息投影配置。
    #[must_use]
    pub fn projection(&self) -> &ProjectionContext {
        &self.projection
    }

    /// `async_recognize_media`：来源不是豆瓣时返回 `None`；指定豆瓣标识时直接查详情，否则按名称匹配
    /// （名称识别受 `RECOGNIZE_SOURCE` 约束）。豆瓣详情 `type_name` 无效时投影出错（Python `ValueError`）。
    pub async fn recognize_media(
        &self,
        meta: Option<&mut MetaInfo>,
        mtype: Option<MediaType>,
        media_source: Option<&str>,
        media_id: Option<&str>,
    ) -> Result<Option<MediaInfo>, ModuleError> {
        let source = match media_source.filter(|s| !s.is_empty()) {
            None => None,
            Some(DOUBAN) => identity::builtin_source(DOUBAN),
            Some(_) => return Ok(None),
        };
        let mut match_meta = meta.as_deref().map(MatchMeta::from);
        let info = self
            .module
            .recognize_media(match_meta.as_mut(), mtype, source, media_id)
            .await?;
        if let (Some(meta), Some(match_meta)) = (meta, match_meta.as_ref()) {
            meta.media_type = match_meta.media_type;
            return self.project(info, Some(&meta.name()), media_id);
        }
        self.project(info, None, media_id)
    }

    fn project(
        &self,
        info: Option<mp_media::Record>,
        name: Option<&str>,
        media_id: Option<&str>,
    ) -> Result<Option<MediaInfo>, ModuleError> {
        let Some(info) = info.filter(|info| !info.is_empty()) else {
            return Ok(None);
        };
        let media = MediaInfo::from_douban(&info, &self.projection)?;
        let media_type = media.media_type().map_or("", MediaType::as_str);
        if let Some(name) = name {
            tracing::info!(
                "{name} 豆瓣识别结果：{media_type} {} {}",
                py_str(&media.title_year()),
                media.get("douban_id").map(py_str).unwrap_or_default()
            );
        } else {
            tracing::info!(
                "{} 豆瓣识别结果：{media_type} {}",
                media_id.unwrap_or_default(),
                py_str(&media.title_year())
            );
        }
        Ok(Some(media))
    }
}
