//! 刮削链（Python `app/chain/scraping.py` 的 `ScrapingChain`）：为电影、电视剧、季与单集生成 NFO，下载并
//! 落盘海报、背景图等图片，以及处理整理后的元数据刮削事件（`MetadataScrape`）。
//!
//! 流程与 Python 相同：
//! - [`ScrapingChain::scrape_metadata`] 校验路径（文件必须是视频）、按路径识别元数据与媒体信息，再按媒体类型
//!   分派。电影文件写 NFO（`init_folder` 时再写目录图片）；电影目录逐个刮削视频文件（失败即中止），
//!   原盘目录只写目录级 NFO；电视剧目录递归刮削视频文件与季目录（`Specials` 等特别篇目录、能识别出季号的
//!   目录），再按目录名写季或整剧元数据；单集文件按文件名识别集号并重新识别单集信息。
//! - 每项元数据先查开关（跳过/仅缺失/覆盖），文件已存在且不覆盖时跳过；图片“已存在”包括同目录的同类别名
//!   文件（如 `fanart.png` 视为背景图已存在）。
//! - 同一图片地址只下载一次：校验并规范格式（见 [`crate::artwork`]）后写到全部目标，后续目标优先硬链接。
//! - 写文件都先落到本地临时文件，再经存储上传（本地存储为原子复制）。
//!
//! 保存 NFO 失败（上传无结果或临时文件写入失败）对应 Python 的 `OSError`：当前层返回失败与错误消息，
//! 嵌套的子项失败会中止上层目录的刮削。识别链抛出的异常不在此处理，原样返回给调用方。

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use indexmap::IndexMap;
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo, parse_metainfo_path};
use mp_recognize::{ChainFlavor, MediaInfo, MetaRequest, RecognitionChain, RecognizeRequest};
use mp_storage::FileItem;
use mp_storage::pathutil;
use serde_json::Value;

use crate::artwork::normalize_artwork;
use crate::error::PyError;
use crate::fetch::{self, ImageFetcher};
use crate::layout::{self, DirectoryCache, Target};
use crate::policy::{ScrapingConfig, ScrapingMetadata, ScrapingOption, ScrapingTarget};
use crate::settings::{ScrapeSettings, SettingsProvider};
use crate::sources::MetadataModules;
use crate::storage::{BoxFuture, ScrapeStorage};

/// 识别端口（Python `MediaChain().recognize_by_meta` 与 `recognize_media`）。
pub trait ScrapeRecognizer: Send + Sync {
    /// 按元数据识别（会更新 `meta`）。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>>;

    /// 按完整身份识别单集所属媒体（`MediaChain` 风格，可带剧集组）。
    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>>;
}

impl ScrapeRecognizer for RecognitionChain {
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>> {
        Box::pin(async move {
            RecognitionChain::recognize_by_meta(self, meta, MetaRequest::default())
                .await
                .map_err(|err| PyError {
                    class: err.class,
                    message: err.message,
                })
        })
    }

    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>> {
        Box::pin(async move {
            RecognitionChain::recognize_media(
                self,
                Some(meta),
                RecognizeRequest {
                    media_source: Some(media_source),
                    media_id: Some(media_id),
                    episode_group,
                    flavor: ChainFlavor::Media,
                    ..RecognizeRequest::default()
                },
            )
            .await
            .map_err(|err| PyError {
                class: err.class,
                message: err.message,
            })
        })
    }
}

/// 刮削结果（Python `(success, message)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapeOutcome {
    /// 是否成功
    pub success: bool,
    /// 消息
    pub message: String,
}

impl ScrapeOutcome {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
        }
    }
}

/// 一次刮削请求（Python `scrape_metadata` 的参数）。
#[derive(Debug, Clone)]
pub struct ScrapeRequest {
    /// 文件或目录
    pub fileitem: FileItem,
    /// 元数据；缺省时按路径识别
    pub meta: Option<MetaInfo>,
    /// 媒体信息；缺省时按元数据识别
    pub mediainfo: Option<MediaInfo>,
    /// 是否刮削目录级元数据与图片（默认真）
    pub init_folder: bool,
    /// 父目录项（缺省时按需查询）
    pub parent: Option<FileItem>,
    /// 是否覆盖已有文件（默认假）
    pub overwrite: bool,
    /// 目录是否递归刮削子项（默认真）
    pub recursive: bool,
}

impl ScrapeRequest {
    /// 对 `fileitem` 的默认请求。
    #[must_use]
    pub fn new(fileitem: FileItem) -> Self {
        Self {
            fileitem,
            meta: None,
            mediainfo: None,
            init_folder: true,
            parent: None,
            overwrite: false,
            recursive: true,
        }
    }
}

/// 元数据刮削事件（`EventType.MetadataScrape` 的数据）。
#[derive(Debug, Clone, Default)]
pub struct MetadataScrapeEvent {
    /// 刮削根（文件或目录）
    pub fileitem: Option<FileItem>,
    /// 本次整理产生的文件（为空时刮削整个目录）
    pub file_list: Vec<String>,
    /// 元数据
    pub meta: Option<MetaInfo>,
    /// 媒体信息
    pub mediainfo: Option<MediaInfo>,
    /// 是否覆盖
    pub overwrite: bool,
}

/// 处理器内部的中止原因：`Os` 对应 Python 的 `OSError`（当前层转为失败结果），`Fatal` 原样上抛。
enum Abort {
    Os(String),
    Fatal(PyError),
}

impl From<PyError> for Abort {
    fn from(err: PyError) -> Self {
        Self::Fatal(err)
    }
}

type Flow = Result<(), Abort>;

/// 刮削链的依赖。
#[derive(Clone)]
pub struct ScrapeDeps {
    /// 存储端口
    pub storage: Arc<dyn ScrapeStorage>,
    /// 数据源模块
    pub modules: MetadataModules,
    /// 图片下载
    pub fetcher: Arc<dyn ImageFetcher>,
    /// 识别
    pub recognizer: Arc<dyn ScrapeRecognizer>,
    /// 运行配置
    pub settings: SettingsProvider,
    /// 元数据解析选项
    pub parse_options: Arc<ParseOptions>,
    /// 临时文件目录（Python `tempfile.gettempdir()`）
    pub temp_dir: PathBuf,
}

/// 刮削链。
pub struct ScrapingChain {
    deps: ScrapeDeps,
    policies: RwLock<ScrapingConfig>,
    lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ScrapingChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrapingChain").finish_non_exhaustive()
    }
}

/// 一次刮削调用期间不变的上下文。
struct Ctx {
    settings: ScrapeSettings,
    policies: ScrapingConfig,
}

fn path_of(item: &FileItem) -> PathBuf {
    pathutil::py_path(item.path_os())
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn is_file(item: &FileItem) -> bool {
    item.kind.as_deref() == Some("file")
}

fn has_storage_and_path(item: &FileItem) -> bool {
    item.storage.as_deref().is_some_and(|s| !s.is_empty())
        && item.path.as_ref().is_some_and(|p| !p.is_empty())
}

/// `contains_bluray_subdirectories`：有名为 `BDMV` 或 `CERTIFICATE` 的子目录。
fn contains_bluray_subdirectories(items: &[FileItem]) -> bool {
    items.iter().any(|item| {
        item.kind.as_deref() == Some("dir")
            && item
                .name
                .as_deref()
                .is_some_and(|name| name == "BDMV" || name == "CERTIFICATE")
    })
}

/// `_should_scrape`：跳过策略不刮削；文件不存在时刮削；存在时只有覆盖策略或全局覆盖才刮削。
#[must_use]
pub fn should_scrape(option: &ScrapingOption, exists: bool, overwrite: bool) -> bool {
    if option.is_skip() {
        tracing::info!(
            "{} {} 刮削策略 {}",
            option.target.value(),
            option.metadata.value(),
            option.policy.value()
        );
        return false;
    }
    if !exists {
        return true;
    }
    if option.is_overwrite() || overwrite {
        tracing::info!(
            "{} {} 文件存在，{}",
            option.target.value(),
            option.metadata.value(),
            if option.is_overwrite() {
                "配置为覆盖"
            } else {
                "配置为全局覆盖"
            }
        );
        true
    } else {
        tracing::info!(
            "{} {} 文件已存在，跳过",
            option.target.value(),
            option.metadata.value()
        );
        false
    }
}

impl ScrapingChain {
    /// 创建刮削链；`policies` 为系统配置 `ScrapingSwitchs` 解析出的开关表。
    #[must_use]
    pub fn new(deps: ScrapeDeps, policies: ScrapingConfig) -> Self {
        Self {
            deps,
            policies: RwLock::new(policies),
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 刮削开关变更（Python `on_config_changed`）。
    pub fn set_policies(&self, policies: ScrapingConfig) {
        *self
            .policies
            .write()
            .unwrap_or_else(PoisonError::into_inner) = policies;
    }

    fn context(&self) -> Ctx {
        Ctx {
            settings: (self.deps.settings)(),
            policies: self
                .policies
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }

    fn storage(&self) -> &dyn ScrapeStorage {
        self.deps.storage.as_ref()
    }

    /// `MetaInfoPath(path)`。
    fn meta_of_path(&self, path: &Path) -> MetaInfo {
        parse_metainfo_path(&path_text(path), None, &self.deps.parse_options)
    }

    /// `MetaInfo(title, custom_words=...)`。
    fn meta_of_title(&self, title: &str, custom_words: Option<&[String]>) -> MetaInfo {
        parse_metainfo(title, None, custom_words, &self.deps.parse_options)
    }

    /// 刮削文件或目录。
    pub async fn scrape_metadata(&self, request: ScrapeRequest) -> Result<ScrapeOutcome, PyError> {
        let ctx = self.context();
        let mut media = request.mediainfo;
        self.scrape(
            &ctx,
            &request.fileitem,
            request.meta,
            media.as_mut(),
            request.init_folder,
            request.parent.as_ref(),
            request.overwrite,
            request.recursive,
        )
        .await
    }

    /// `scrape_metadata` 本体（递归调用共享同一份媒体信息）。
    #[allow(clippy::too_many_arguments)]
    fn scrape<'a>(
        &'a self,
        ctx: &'a Ctx,
        fileitem: &'a FileItem,
        meta: Option<MetaInfo>,
        media: Option<&'a mut MediaInfo>,
        init_folder: bool,
        parent: Option<&'a FileItem>,
        overwrite: bool,
        recursive: bool,
    ) -> BoxFuture<'a, Result<ScrapeOutcome, PyError>> {
        Box::pin(async move {
            if !has_storage_and_path(fileitem) {
                return Ok(ScrapeOutcome::fail("未提供有效的刮削文件路径和存储类型"));
            }
            let filepath = path_of(fileitem);
            let file_name = pathutil::name(&filepath).to_string_lossy().into_owned();
            if is_file(fileitem) {
                let suffix = pathutil::suffix(pathutil::name(&filepath));
                if !ctx.settings.is_video_suffix(&suffix.to_string_lossy()) {
                    return Ok(ScrapeOutcome::fail("刮削路径不是支持的媒体文件"));
                }
            }
            let mut meta = meta.unwrap_or_else(|| self.meta_of_path(&filepath));
            let mut recognized;
            let media: &mut MediaInfo = if let Some(media) = media {
                media
            } else {
                recognized = self.deps.recognizer.recognize_by_meta(&mut meta).await?;
                let Some(media) = recognized.as_mut() else {
                    tracing::warn!("{} 无法识别文件媒体信息！", path_text(&filepath));
                    return Ok(ScrapeOutcome::fail("未识别到媒体信息"));
                };
                media
            };
            tracing::info!("开始刮削：{} ...", path_text(&filepath));
            let result = match media.media_type() {
                Some(MediaType::Movie) => {
                    self.handle_movie(
                        ctx,
                        fileitem,
                        &meta,
                        media,
                        init_folder,
                        parent,
                        overwrite,
                        recursive,
                    )
                    .await
                }
                Some(MediaType::Tv) => {
                    self.handle_tv(
                        ctx,
                        fileitem,
                        &meta,
                        media,
                        init_folder,
                        parent,
                        overwrite,
                        recursive,
                    )
                    .await
                }
                other => {
                    tracing::warn!(
                        "{} 媒体类型不支持刮削：{}",
                        path_text(&filepath),
                        other.map_or("None", MediaType::as_str)
                    );
                    return Ok(ScrapeOutcome::fail("媒体类型不支持刮削"));
                }
            };
            match result {
                Ok(()) => {
                    tracing::info!("{file_name} 刮削完成");
                    Ok(ScrapeOutcome {
                        success: true,
                        message: format!("{file_name} 刮削完成"),
                    })
                }
                Err(Abort::Os(message)) => {
                    tracing::warn!("{} 刮削失败：{message}", path_text(&filepath));
                    Ok(ScrapeOutcome::fail(message))
                }
                Err(Abort::Fatal(err)) => Err(err),
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_movie(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        init_folder: bool,
        parent: Option<&FileItem>,
        overwrite: bool,
        recursive: bool,
    ) -> Flow {
        if is_file(fileitem) {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Movie,
                parent,
                overwrite,
                None,
                None,
            )
            .await?;
            if init_folder {
                self.scrape_images(
                    ctx,
                    fileitem,
                    media,
                    ScrapingTarget::Movie,
                    parent,
                    overwrite,
                    None,
                    None,
                )
                .await;
            }
            return Ok(());
        }
        let files = self
            .storage()
            .list_files(fileitem, false)
            .await
            .unwrap_or_default();
        let bluray = contains_bluray_subdirectories(&files);
        if recursive && !bluray {
            for file in &files {
                if file.kind.as_deref() == Some("dir") || !file.has_path() {
                    continue;
                }
                let suffix = pathutil::suffix(pathutil::name(path_of(file)));
                if !ctx.settings.is_video_suffix(&suffix.to_string_lossy()) {
                    continue;
                }
                let outcome = self
                    .scrape(
                        ctx,
                        file,
                        None,
                        Some(&mut *media),
                        false,
                        Some(fileitem),
                        overwrite,
                        true,
                    )
                    .await?;
                if !outcome.success {
                    return Err(Abort::Os(outcome.message));
                }
            }
        }
        if init_folder {
            if bluray {
                self.scrape_nfo(
                    ctx,
                    fileitem,
                    meta,
                    media,
                    ScrapingTarget::Movie,
                    None,
                    overwrite,
                    None,
                    None,
                )
                .await?;
            }
            self.scrape_images(
                ctx,
                fileitem,
                media,
                ScrapingTarget::Movie,
                None,
                overwrite,
                None,
                None,
            )
            .await;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_tv(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        init_folder: bool,
        parent: Option<&FileItem>,
        overwrite: bool,
        recursive: bool,
    ) -> Flow {
        let filepath = path_of(fileitem);
        if is_file(fileitem) {
            return self
                .handle_episode(ctx, fileitem, &filepath, media, parent, overwrite)
                .await;
        }
        if recursive {
            let files = self
                .storage()
                .list_files(fileitem, false)
                .await
                .unwrap_or_default();
            for file in &files {
                let file_is_dir = file.kind.as_deref() == Some("dir");
                if is_file(file) {
                    let suffix = file
                        .has_path()
                        .then(|| pathutil::suffix(pathutil::name(path_of(file))));
                    let video =
                        suffix.is_some_and(|s| ctx.settings.is_video_suffix(&s.to_string_lossy()));
                    if !video {
                        continue;
                    }
                }
                if file_is_dir {
                    let name = file
                        .name
                        .as_deref()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !ctx.settings.season_zero_names.contains(&name)
                        && self.meta_of_title(&name, None).begin_season.is_none()
                    {
                        continue;
                    }
                }
                let outcome = self
                    .scrape(
                        ctx,
                        file,
                        None,
                        Some(&mut *media),
                        file_is_dir,
                        if is_file(file) { Some(fileitem) } else { None },
                        overwrite,
                        true,
                    )
                    .await?;
                if !outcome.success {
                    return Err(Abort::Os(outcome.message));
                }
            }
        }
        if init_folder {
            self.init_tv_directory(ctx, fileitem, &filepath, meta, media, parent, overwrite)
                .await?;
        }
        Ok(())
    }

    async fn handle_episode(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        filepath: &Path,
        media: &MediaInfo,
        parent: Option<&FileItem>,
        overwrite: bool,
    ) -> Flow {
        let name = pathutil::name(filepath).to_string_lossy().into_owned();
        let mut file_meta = self.meta_of_path(filepath);
        if file_meta.begin_episode.is_none() {
            tracing::warn!("{name} 无法识别文件集数！");
            return Ok(());
        }
        let Some((source, media_id)) = media.identity() else {
            tracing::warn!("{name} 缺少完整媒体身份，无法识别剧集信息！");
            return Ok(());
        };
        let group = media
            .get("episode_group")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let file_media = self
            .deps
            .recognizer
            .recognize_media(&mut file_meta, &source, &media_id, group.as_deref())
            .await?;
        let Some(mut file_media) = file_media else {
            tracing::warn!("{name} 无法识别文件媒体信息！");
            return Ok(());
        };
        file_media.set(
            "scrape_source",
            media.get("scrape_source").cloned().unwrap_or(Value::Null),
        );
        let (season, episode) = (file_meta.begin_season, file_meta.begin_episode);
        self.scrape_nfo(
            ctx,
            fileitem,
            &file_meta,
            &mut file_media,
            ScrapingTarget::Episode,
            parent,
            overwrite,
            season,
            episode,
        )
        .await?;
        self.scrape_images(
            ctx,
            fileitem,
            &mut file_media,
            ScrapingTarget::Episode,
            parent,
            overwrite,
            season,
            episode,
        )
        .await;
        Ok(())
    }

    /// `_initialize_tv_directory_metadata`：目录名是季（特别篇目录名或能识别出季号，且排除辅助识别词后仍能识别）
    /// 时写季元数据，否则写整剧元数据。
    #[allow(clippy::too_many_arguments)]
    async fn init_tv_directory(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        filepath: &Path,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        parent: Option<&FileItem>,
        overwrite: bool,
    ) -> Flow {
        let dir_name = pathutil::name(filepath).to_string_lossy().into_owned();
        let season_meta = self.meta_of_title(&dir_name, None);
        let mut season = season_meta.begin_season;
        if ctx.settings.season_zero_names.contains(&dir_name) {
            season = Some(0);
        } else if !season_meta.name().is_empty() && season.is_some() {
            let plain = self.meta_of_title(&dir_name, Some(&["#".to_owned()]));
            if plain.begin_season.is_none() {
                season = None;
            }
        }
        if let Some(season) = season {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Season,
                None,
                overwrite,
                Some(season),
                None,
            )
            .await?;
            self.scrape_images(
                ctx,
                fileitem,
                media,
                ScrapingTarget::Season,
                parent,
                overwrite,
                Some(season),
                None,
            )
            .await;
        } else if !season_meta.name().is_empty() {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Tv,
                None,
                overwrite,
                None,
                None,
            )
            .await?;
            self.scrape_images(
                ctx,
                fileitem,
                media,
                ScrapingTarget::Tv,
                None,
                overwrite,
                None,
                None,
            )
            .await;
        } else {
            tracing::warn!("无法识别元数据，跳过：{dir_name}");
        }
        Ok(())
    }

    /// `_scrape_nfo_generic`。
    #[allow(clippy::too_many_arguments)]
    async fn scrape_nfo(
        &self,
        ctx: &Ctx,
        current: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        item_type: ScrapingTarget,
        parent: Option<&FileItem>,
        overwrite: bool,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Flow {
        let option = ctx.policies.option(item_type, ScrapingMetadata::Nfo);
        if option.is_skip() {
            tracing::info!(
                "{} {} 刮削策略 {}",
                item_type.value(),
                ScrapingMetadata::Nfo.value(),
                option.policy.value()
            );
            return Ok(());
        }
        let (base_item, nfo_path) = layout::target_path(
            self.storage(),
            current,
            item_type,
            ScrapingMetadata::Nfo,
            None,
            parent,
        )
        .await;
        let Some(nfo_path) = nfo_path else {
            return Ok(());
        };
        let Some(storage) = base_item.storage.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let exists = self
            .storage()
            .get_file_item(storage, &nfo_path)
            .await
            .is_some();
        if !should_scrape(&option, exists, overwrite) {
            return Ok(());
        }
        let content = self
            .deps
            .modules
            .metadata_nfo(&ctx.settings, meta.begin_episode, media, season, episode)
            .await;
        if let Some(content) = content.filter(|c| !c.is_empty()) {
            self.save_file(&base_item, &nfo_path, content.as_bytes())
                .await
        } else {
            tracing::warn!(
                "{} NFO 文件生成失败！",
                pathutil::name(&nfo_path).to_string_lossy()
            );
            Ok(())
        }
    }

    /// `_save_file`：写临时文件后上传；上传无结果时失败（`OSError`）。
    async fn save_file(&self, item: &FileItem, path: &Path, content: &[u8]) -> Flow {
        if content.is_empty() {
            return Ok(());
        }
        let suffix = pathutil::suffix(pathutil::name(path))
            .to_string_lossy()
            .into_owned();
        let temp = fetch::write_temp(&self.deps.temp_dir, &suffix, content)
            .await
            .map_err(|err| Abort::Os(err.to_string()))?;
        let name = pathutil::name(path);
        let uploaded = self.storage().upload_file(item, &temp, &name).await;
        fetch::cleanup(Some(&temp)).await;
        if let Some(saved) = uploaded {
            tracing::info!("已保存文件：{}", saved.path_os().to_string_lossy());
            Ok(())
        } else {
            tracing::warn!("文件保存失败：{}", path_text(path));
            Err(Abort::Os(format!("文件保存失败：{}", path_text(path))))
        }
    }

    /// `_scrape_images_generic`：取图片清单，逐个判断类型、开关、季匹配与已有文件，同一地址合并下载。
    #[allow(clippy::too_many_arguments)]
    async fn scrape_images(
        &self,
        ctx: &Ctx,
        current: &FileItem,
        media: &mut MediaInfo,
        item_type: ScrapingTarget,
        parent: Option<&FileItem>,
        overwrite: bool,
        season: Option<i64>,
        episode: Option<i64>,
    ) {
        let (img_season, img_episode) = match item_type {
            ScrapingTarget::Episode => (season, episode),
            ScrapingTarget::Season => (season, None),
            _ => (None, None),
        };
        let images = self
            .deps
            .modules
            .metadata_img(&ctx.settings, media, img_season, img_episode)
            .await;
        let Some(images) = images else {
            tracing::info!("未获取到 {} 的图片信息，跳过图片刮削。", item_type.value());
            return;
        };
        let layout_settings = ctx.settings.layout();
        let mut pending: IndexMap<String, Vec<Target>> = IndexMap::new();
        let mut cache = DirectoryCache::new();
        let mut seen: HashSet<(String, PathBuf, String)> = HashSet::new();
        for (image_name, image_url) in &images {
            let (metadata, is_4k) =
                layout::image_metadata_type(image_name, item_type, Some(current));
            let Some(metadata) = metadata else {
                tracing::debug!("未找到图片类型 {image_name} 对应的 ScrapingMetadata，跳过。");
                continue;
            };
            if is_4k && !ctx.settings.scrap_4k_background {
                tracing::info!("已关闭 4K 背景图刮削，跳过：{image_name}");
                continue;
            }
            let option = ctx.policies.option(item_type, metadata);
            if option.is_skip() {
                tracing::info!(
                    "{} {} 刮削策略 {}",
                    item_type.value(),
                    option.metadata.value(),
                    option.policy.value()
                );
                continue;
            }
            if !layout::matches_image_season(image_name, item_type, season) {
                continue;
            }
            let targets = layout::target_paths(
                self.storage(),
                &layout_settings,
                current,
                item_type,
                metadata,
                Some(image_name),
                parent,
            )
            .await;
            let targets = layout::expand_with_aliases(
                &layout_settings,
                &ctx.policies,
                targets.into_iter().map(|(i, p)| (i, Some(p))).collect(),
                item_type,
            );
            for (base_item, image_path) in targets {
                let Some(image_path) = image_path else {
                    continue;
                };
                let Some(storage) = base_item.storage.clone().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let key = (
                    storage,
                    pathutil::parent(&image_path),
                    layout::path_stem(&path_text(&image_path)).to_lowercase(),
                );
                if !seen.insert(key) {
                    continue;
                }
                let exists = layout::image_exists_for_type(
                    self.storage(),
                    &base_item,
                    &image_path,
                    metadata,
                    &mut cache,
                )
                .await;
                if should_scrape(&option, exists, overwrite) {
                    pending
                        .entry(image_url.clone())
                        .or_default()
                        .push((base_item, image_path));
                }
            }
        }
        for (url, targets) in pending {
            self.download_and_save(&url, &targets).await;
        }
    }

    /// `_download_and_save_image`：下载一次，写到全部目标（同存储的后续目标优先硬链接）；任何失败只记日志。
    async fn download_and_save(&self, url: &str, targets: &[Target]) {
        let Some((_, first_path)) = targets.first() else {
            return;
        };
        if url.is_empty() {
            return;
        }
        tracing::info!("正在下载图片：{url} ...");
        let suffix = pathutil::suffix(pathutil::name(first_path))
            .to_string_lossy()
            .into_owned();
        let downloaded = match self.download_to_temp(url, &suffix).await {
            Ok(Some(downloaded)) => downloaded,
            Ok(None) => return,
            Err(err) => {
                Self::log_download_error(url, &err);
                return;
            }
        };
        let (temp, image_suffix) = downloaded;
        let mut source: Option<FileItem> = None;
        let mut saved: BTreeSet<(Option<String>, PathBuf)> = BTreeSet::new();
        for (target_item, target_path) in targets {
            let Some(target_path) = pathutil::with_suffix(target_path, image_suffix) else {
                Self::log_download_error(
                    url,
                    &PyError::value(format!("{} has an empty name", path_text(target_path))),
                );
                break;
            };
            if !saved.insert((target_item.storage.clone(), target_path.clone())) {
                continue;
            }
            if self
                .reuse_image(source.as_ref(), target_item, &target_path)
                .await
            {
                continue;
            }
            let item = self.upload_image(target_item, &target_path, &temp).await;
            if let Some(item) = item {
                tracing::info!("已保存图片：{}", item.path_os().to_string_lossy());
                if source.is_none() {
                    source = Some(item);
                }
            } else {
                tracing::warn!("图片保存失败：{}", path_text(&target_path));
            }
        }
        fetch::cleanup(Some(&temp)).await;
    }

    fn log_download_error(url: &str, err: &PyError) {
        if err.class == "ValueError" && layout::normalize_image_suffix(Some(url)) == ".svg" {
            tracing::warn!("跳过不支持的 SVG 图片：{url} - {}", err.message);
        } else {
            tracing::error!("{url} 图片下载失败：{}！", err.message);
        }
    }

    /// `_download_image_to_temp`：非 200 时为 `None`；下载内容经 [`normalize_artwork`] 规范后写回临时文件。
    async fn download_to_temp(
        &self,
        url: &str,
        suffix: &str,
    ) -> Result<Option<(PathBuf, &'static str)>, PyError> {
        let temp = fetch::temp_path(&self.deps.temp_dir, suffix);
        let result = async {
            if !self
                .deps
                .fetcher
                .download(url, &temp)
                .await
                .map_err(|message| PyError {
                    class: "OSError",
                    message,
                })?
            {
                tracing::info!("{url} 图片下载失败");
                return Ok(None);
            }
            let original = tokio::fs::read(&temp)
                .await
                .map_err(|err| PyError::value(err.to_string()))?;
            let (content, image_suffix) = normalize_artwork(&original)?;
            if content != original {
                tokio::fs::write(&temp, &content)
                    .await
                    .map_err(|err| PyError::value(err.to_string()))?;
            }
            Ok(Some(image_suffix))
        }
        .await;
        match result {
            Ok(Some(image_suffix)) => Ok(Some((temp, image_suffix))),
            Ok(None) => {
                fetch::cleanup(Some(&temp)).await;
                Ok(None)
            }
            Err(err) => {
                fetch::cleanup(Some(&temp)).await;
                Err(err)
            }
        }
    }

    /// `_reuse_image_file`：同存储时把已保存的图片硬链接到目标。
    async fn reuse_image(
        &self,
        source: Option<&FileItem>,
        target_item: &FileItem,
        target_path: &Path,
    ) -> bool {
        let Some(source) = source else {
            return false;
        };
        if source.storage != target_item.storage {
            return false;
        }
        if self.storage().link_file(source, target_path).await {
            tracing::info!("已通过硬链接保存图片：{}", path_text(target_path));
            return true;
        }
        tracing::debug!(
            "图片硬链接不可用，改用下载副本上传：{}",
            path_text(target_path)
        );
        false
    }

    /// `_upload_downloaded_image`：复制下载文件到新的临时文件后上传。
    async fn upload_image(
        &self,
        item: &FileItem,
        path: &Path,
        downloaded: &Path,
    ) -> Option<FileItem> {
        let suffix = pathutil::suffix(pathutil::name(path))
            .to_string_lossy()
            .into_owned();
        let content = match tokio::fs::read(downloaded).await {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!("图片上传失败：{} - {err}", path_text(path));
                return None;
            }
        };
        let temp = match fetch::write_temp(&self.deps.temp_dir, &suffix, &content).await {
            Ok(temp) => temp,
            Err(err) => {
                tracing::warn!("图片上传失败：{} - {err}", path_text(path));
                return None;
            }
        };
        let name = pathutil::name(path);
        let uploaded = self
            .storage()
            .upload_file(item, &temp, OsStr::new(&name))
            .await;
        fetch::cleanup(Some(&temp)).await;
        uploaded
    }

    /// 处理元数据刮削事件（Python `scrape_metadata_event`）：同一时间只处理一个事件。
    ///
    /// 文件：刮削该文件（含目录级图片）。目录且带文件清单：原盘目录只刮削根目录；否则先刮削根目录与文件之间的
    /// 各级目录（根目录是季目录的电视剧补上剧集根目录），再逐个刮削清单中的文件。目录无清单：刮削整个目录。
    pub async fn scrape_metadata_event(&self, event: MetadataScrapeEvent) -> Result<(), PyError> {
        let Some(fileitem) = event.fileitem.filter(has_storage_and_path) else {
            return Ok(());
        };
        let _guard = self.lock.lock().await;
        let ctx = self.context();
        let storage = fileitem.storage.clone().unwrap_or_default();
        let mut media = event.mediainfo;
        let overwrite = event.overwrite;
        if self.storage().get_item(&fileitem).await.is_none() {
            tracing::warn!("文件项不存在：{}", fileitem.path_os().to_string_lossy());
            return Ok(());
        }
        let mut file_list: Vec<String> = Vec::new();
        for file in event.file_list {
            if !file_list.contains(&file) {
                file_list.push(file);
            }
        }
        if is_file(&fileitem) {
            let parent = self.storage().get_parent_item(&fileitem).await;
            self.scrape(
                &ctx,
                &fileitem,
                None,
                media.as_mut(),
                true,
                parent.as_ref(),
                overwrite,
                true,
            )
            .await?;
            return Ok(());
        }
        if file_list.is_empty() {
            tracing::info!("开始刮削目录 {} ...", fileitem.path_os().to_string_lossy());
            self.scrape(
                &ctx,
                &fileitem,
                event.meta,
                media.as_mut(),
                true,
                None,
                overwrite,
                true,
            )
            .await?;
            return Ok(());
        }
        if self.is_bluray_folder(&fileitem).await {
            tracing::info!(
                "检测到BDMV原盘目录，只对根目录进行刮削：{}",
                fileitem.path_os().to_string_lossy()
            );
            self.scrape(
                &ctx,
                &fileitem,
                None,
                media.as_mut(),
                true,
                None,
                overwrite,
                false,
            )
            .await?;
            return Ok(());
        }
        self.scrape_listed(
            &ctx,
            &fileitem,
            &storage,
            file_list,
            media.as_mut(),
            overwrite,
        )
        .await
    }

    /// 带文件清单的目录事件：先刮削根目录到各文件之间的目录（按层级、路径排序），再按路径顺序刮削文件。
    async fn scrape_listed(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        storage: &str,
        mut file_list: Vec<String>,
        mut media: Option<&mut MediaInfo>,
        overwrite: bool,
    ) -> Result<(), PyError> {
        let root = path_of(fileitem);
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::from([root.clone()]);
        for sub_file in &file_list {
            let mut current = pathutil::parent(sub_file);
            while current != root && pathutil::is_relative_to(&current, &root) {
                let next = pathutil::parent(&current);
                dirs.insert(current);
                current = next;
            }
        }
        let root_name = pathutil::name(&root).to_string_lossy().into_owned();
        if media.as_deref().and_then(MediaInfo::media_type) == Some(MediaType::Tv)
            && pathutil::parent(&root) != root
            && (ctx.settings.season_zero_names.contains(&root_name)
                || self.meta_of_title(&root_name, None).begin_season.is_some())
        {
            dirs.insert(pathutil::parent(&root));
        }
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by(|a, b| {
            (a.components().count(), path_text(a)).cmp(&(b.components().count(), path_text(b)))
        });
        for dir in dirs {
            let Some(item) = self.storage().get_file_item(storage, &dir).await else {
                tracing::warn!("无法获取目录项：{}", path_text(&dir));
                continue;
            };
            tracing::info!("为目录生成海报和nfo：{}", path_text(&dir));
            self.scrape(
                ctx,
                &item,
                None,
                media.as_deref_mut(),
                true,
                None,
                overwrite,
                false,
            )
            .await?;
        }
        tracing::info!("开始刮削 {} 个文件", file_list.len());
        file_list.sort();
        for sub_file in &file_list {
            let path = PathBuf::from(sub_file);
            let Some(item) = self.storage().get_file_item(storage, &path).await else {
                tracing::warn!("无法获取文件项：{sub_file}");
                continue;
            };
            self.scrape(
                ctx,
                &item,
                None,
                media.as_deref_mut(),
                false,
                None,
                overwrite,
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// `StorageChain.is_bluray_folder`：目录下有 `BDMV` 或 `CERTIFICATE`。
    async fn is_bluray_folder(&self, item: &FileItem) -> bool {
        if item.kind.as_deref() != Some("dir") || !has_storage_and_path(item) {
            return false;
        }
        let storage = item.storage.as_deref().unwrap_or_default();
        let root = path_of(item);
        for name in ["BDMV", "CERTIFICATE"] {
            if self
                .storage()
                .get_file_item(storage, &pathutil::join(&root, name))
                .await
                .is_some()
            {
                return true;
            }
        }
        false
    }
}
