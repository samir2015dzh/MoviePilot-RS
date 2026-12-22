//! 媒体存在性查询的生产实现：媒体服务器条目缓存、Emby、本地媒体库与按来源编号识别的分派。
//!
//! 与 Python 的模块分派一致：先问 Emby，没有结果再查本地媒体库；指定了服务器时不查本地媒体库。要求区分失败时，
//! Emby 查询失败直接返回错误，否则失败按没有结果继续。

use std::sync::Arc;

use indexmap::IndexMap;
use mp_download::existence::{
    ExistenceSource, ExistingMedia, ItemQuery, MediaServerItemCache, MediaServerQueryError,
};
use mp_download::submission::BoxFuture;
use mp_mediaserver::emby::ExistsQuery;
use mp_mediaserver::{ExistMediaInfo, MediaServerField, MediaServerQueryOptions, MediaSource};
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_naming::directory::get_media_root_path;
use mp_naming::{CategoryResolver, RenameRequest};
use mp_naming::{DirectoryConf, DirectoryHelper, Namer, NamingSettings, NoRenameHooks, pypath};
use mp_recognize::MediaInfo;
use mp_storage::instances::{StorageRecord, resolve_storage};
use mp_storage::{FileItem, LocalStorage};
use serde_json::Value;
use tracing::{debug, error, info, warn};

use crate::runtime::MediaServerRuntime;

/// 按来源与编号识别媒体（`MediaChain().recognize_media`）。
pub trait IdentityRecognizer: Send + Sync {
    /// 识别；失败为错误说明。
    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;
}

/// 本地媒体库检查（Python `FileManagerModule.media_exists`）：按命名模板反推媒体目录再列举媒体文件。
pub struct LocalLibrary {
    /// 是否启用（`LOCAL_EXISTS_SEARCH`）。
    pub enabled: bool,
    /// 命名设置。
    pub settings: NamingSettings,
    /// 分类解析器。
    pub resolver: CategoryResolver,
    /// 整理目录。
    pub directories: DirectoryHelper,
    /// 存储实例。
    pub storages: Vec<StorageRecord>,
    /// 本地存储。
    pub storage: Arc<LocalStorage>,
    /// 标题识别选项。
    pub options: Arc<ParseOptions>,
}

fn json_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

impl LocalLibrary {
    /// `_build_library_lookup_meta`：反推路径用的最小元数据，缺少季集时补为第 1 季第 1 集。
    fn lookup_meta(&self, media: &MediaInfo) -> MetaInfo {
        let title = json_text(media.title()).unwrap_or_default();
        let mut meta = parse_metainfo(&title, None, None, &self.options);
        if meta.media_type == MediaType::Unknown
            && let Some(media_type) = media.media_type()
        {
            meta.media_type = media_type;
        }
        if meta.year.is_none() {
            meta.year = json_text(media.year());
        }
        meta.begin_season.get_or_insert(1);
        meta.begin_episode.get_or_insert(1);
        meta
    }

    /// 一个媒体库目录下该媒体的根目录；无法安全限定时为 `None`。
    fn media_root(
        &self,
        directory: &DirectoryConf,
        media: &MediaInfo,
    ) -> Result<Option<String>, String> {
        let library = self
            .directories
            .build_media_library_path(directory, media, None, None)?;
        let format = self.settings.rename_format(media.media_type());
        let namer = Namer {
            settings: &self.settings,
            resolver: &self.resolver,
            hooks: &NoRenameHooks,
        };
        let context = namer
            .naming_dict(&self.lookup_meta(media), media, None, None)
            .map_err(|e| e.to_string())?;
        let target = namer
            .rename_path(
                RenameRequest {
                    template_string: &format,
                    path: Some(&library),
                    source_path: None,
                    source_item: None,
                },
                context,
            )
            .map_err(|e| e.to_string())?;
        let Some(root) = get_media_root_path(&format, &target) else {
            return Ok(None);
        };
        if library != root && pypath::is_relative_to(&library, &root) {
            warn!(
                "{root} 是媒体库目录 {library} 的父目录，忽略获取媒体文件列表，请检查重命名格式！"
            );
            return Ok(None);
        }
        Ok(Some(root))
    }

    /// 递归列举目录下的文件：先进子目录再列文件，同类按路径字节序。
    async fn walk(&self, root: FileItem) -> Result<Vec<FileItem>, String> {
        let mut files = Vec::new();
        let mut pending = vec![root];
        let mut first = true;
        while let Some(item) = pending.pop() {
            if !first && !item.is_dir() {
                files.push(item);
                continue;
            }
            first = false;
            let mut children = self.storage.list(&item).await.map_err(|e| e.to_string())?;
            children.sort_by(|a, b| {
                (!a.is_dir(), a.path_os())
                    .cmp(&(!b.is_dir(), b.path_os()))
                    .reverse()
            });
            pending.extend(children);
        }
        Ok(files)
    }

    /// `media_files`：各媒体库目录中该媒体的媒体文件，不受 [`Self::enabled`] 限制；列举失败的目录跳过。
    ///
    /// # Errors
    ///
    /// 目录规则或重命名模板无效，或无法读取媒体目录状态。
    pub async fn media_files(&self, media: &MediaInfo) -> Result<Vec<FileItem>, String> {
        let mut found: Vec<FileItem> = Vec::new();
        for directory in self.directories.library_dirs() {
            let storage = directory.library_storage.as_deref().unwrap_or_default();
            if storage.is_empty() || !resolve_storage(&self.storages, storage).is_local() {
                continue;
            }
            let Some(root) = self.media_root(directory, media)? else {
                continue;
            };
            let item = self
                .storage
                .get_item(std::path::Path::new(&root))
                .await
                .map_err(|e| e.to_string())?;
            let Some(item) = item else {
                continue;
            };
            let files = match self.walk(item).await {
                Ok(files) => files,
                Err(error) => {
                    debug!("获取媒体文件列表失败：{error}");
                    continue;
                }
            };
            for file in files {
                let extension = file
                    .extension
                    .as_ref()
                    .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
                    .unwrap_or_default();
                if extension.len() > 1
                    && self.settings.media_extensions.contains(&extension)
                    && !found.contains(&file)
                {
                    found.push(file);
                }
            }
        }
        Ok(found)
    }

    /// 本地媒体库中已有的季集；没有该媒体时为 `None`。未标季号的文件按第 1 季处理。
    ///
    /// # Errors
    ///
    /// 目录规则或重命名模板无效，或无法读取媒体目录状态。
    pub async fn media_exists(&self, media: &MediaInfo) -> Result<Option<ExistingMedia>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let title = media.title_year();
        let files = self.media_files(media).await?;
        if files.is_empty() {
            debug!("{title} 不在本地媒体库中");
            return Ok(None);
        }
        match media.media_type() {
            Some(MediaType::Movie) => {
                info!("{title} 在本地文件系统中找到了");
                Ok(Some(ExistingMedia::default()))
            }
            Some(MediaType::Tv) => {
                let mut seasons: IndexMap<i64, Vec<i64>> = IndexMap::new();
                for file in files {
                    let name = file.basename.unwrap_or_default();
                    let meta = parse_metainfo(&name.to_string_lossy(), None, None, &self.options);
                    let episodes = meta.episode_list();
                    if episodes.is_empty() {
                        continue;
                    }
                    let known = seasons.entry(meta.begin_season.unwrap_or(1)).or_default();
                    for episode in episodes {
                        if !known.contains(&episode) {
                            known.push(episode);
                        }
                    }
                }
                info!("{title} 在本地文件系统中找到了这些季集：{seasons:?}");
                Ok(Some(ExistingMedia { seasons }))
            }
            _ => Ok(None),
        }
    }
}

/// 生产用的存在性来源；目录与命名配置在构造时冻结，每次查询新建一份。
pub struct LibraryExistence {
    runtime: MediaServerRuntime,
    cache: MediaServerItemCache,
    local: LocalLibrary,
    recognizer: Arc<dyn IdentityRecognizer>,
}

fn exists_query(media: &MediaInfo) -> ExistsQuery {
    ExistsQuery {
        kind: match media.media_type() {
            Some(MediaType::Movie) => mp_mediaserver::MediaType::Movie,
            Some(MediaType::Tv) => mp_mediaserver::MediaType::Tv,
            Some(MediaType::Collection) => mp_mediaserver::MediaType::Collection,
            Some(MediaType::Unknown) | None => mp_mediaserver::MediaType::Unknown,
        },
        title: json_text(media.title()),
        year: json_text(media.year()),
        media_source: media.media_source().and_then(MediaSource::normalize),
        media_id: media.media_id().map(str::to_owned),
    }
}

impl LibraryExistence {
    /// 组合。
    #[must_use]
    pub fn new(
        runtime: MediaServerRuntime,
        cache: MediaServerItemCache,
        local: LocalLibrary,
        recognizer: Arc<dyn IdentityRecognizer>,
    ) -> Self {
        Self {
            runtime,
            cache,
            local,
            recognizer,
        }
    }

    /// 媒体库目录中该媒体的文件，供文件明细展示；出错时记日志并按没有文件处理。
    pub async fn media_files(&self, media: &MediaInfo) -> Vec<FileItem> {
        self.local.media_files(media).await.unwrap_or_else(|error| {
            error!("查询本地媒体库文件出错：{error}");
            Vec::new()
        })
    }

    /// 媒体在指定服务器中的条目，供文件明细展示；查询失败按没有结果处理。
    pub async fn server_media(&self, media: &MediaInfo, server: &str) -> Option<ExistMediaInfo> {
        let query = MediaServerQueryOptions::with_only([
            MediaServerField::Identity,
            MediaServerField::Year,
        ]);
        self.runtime
            .module()
            .media_exists(
                &exists_query(media),
                None,
                Some(server),
                Some(&query),
                false,
            )
            .await
            .ok()
            .flatten()
    }

    /// 一季的集号与条目编号。
    pub async fn season_episode_ids(
        &self,
        server: &str,
        item_id: &str,
        season: i64,
    ) -> Vec<(i64, String)> {
        let query = MediaServerQueryOptions::with_only([]);
        self.runtime
            .module()
            .mediaserver_season_episode_ids(
                Some(server),
                &Value::from(item_id),
                season,
                Some(&query),
            )
            .await
            .unwrap_or_default()
    }

    /// `ChainBase.media_exists`。
    ///
    /// # Errors
    ///
    /// 剧集查询失败且 `raise_on_query_failure` 为真。
    pub async fn find(
        &self,
        media: &MediaInfo,
        itemid: Option<&str>,
        server: Option<&str>,
        raise_on_query_failure: bool,
    ) -> Result<Option<ExistingMedia>, MediaServerQueryError> {
        let query = MediaServerQueryOptions::with_only([
            MediaServerField::Identity,
            MediaServerField::Year,
        ]);
        let found = self
            .runtime
            .module()
            .media_exists(
                &exists_query(media),
                itemid,
                server,
                Some(&query),
                raise_on_query_failure,
            )
            .await
            .map_err(|err| MediaServerQueryError(err.0))?;
        if let Some(found) = found {
            return Ok(Some(ExistingMedia {
                seasons: found.seasons.into_iter().collect(),
            }));
        }
        if server.is_some_and(|server| !server.is_empty()) {
            return Ok(None);
        }
        match self.local.media_exists(media).await {
            Ok(found) => Ok(found),
            Err(err) if raise_on_query_failure => Err(MediaServerQueryError(err)),
            Err(err) => {
                error!("查询本地媒体库出错：{err}");
                Ok(None)
            }
        }
    }
}

impl ExistenceSource for LibraryExistence {
    fn server_names(&self) -> Vec<String> {
        self.runtime.server_names()
    }

    fn get_item_id<'a>(
        &'a self,
        query: &'a ItemQuery,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            self.cache
                .get_item_id(query)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        itemid: Option<&'a str>,
        server: Option<&'a str>,
        raise_on_query_failure: bool,
    ) -> BoxFuture<'a, Result<Option<ExistingMedia>, MediaServerQueryError>> {
        Box::pin(self.find(media, itemid, server, raise_on_query_failure))
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move {
            self.recognizer
                .recognize_media(mtype, media_source, media_id, episode_group)
                .await
                .unwrap_or_else(|err| {
                    error!("媒体识别出错：{err}");
                    None
                })
        })
    }
}
