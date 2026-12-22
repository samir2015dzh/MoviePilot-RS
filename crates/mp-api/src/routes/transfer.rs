//! `/transfer/name`、`/transfer/name/preview`：按重命名模板推荐整理后的名称（Python
//! `app/api/endpoints/transfer.py` 的 `query_name`、`preview_name` 与 `TransferChain.recommend_name`）。
//!
//! 识别经 [`AppState::recognizer`]（正式服务的识别链会写入二级分类结果），命名与目录规则经
//! `mp-naming`；分类引用按 [`AppState::classification`] 的活动策略解析（策略不可用时按兼容路径快照
//! 降级），整理目录与存储取 `Directories`、
//! `Storages`，命名设置取当前部署配置。插件命名事件（`TransferRename`）尚未移植，渲染不经插件。

use std::sync::Arc;

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_auth::service::AuthService;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_naming::{
    CategoryResolver, DeviceTopology, DirQuery, DirectoryConf, DirectoryHelper, Namer,
    NamingSettings, NoRenameHooks, RenameError, pypath,
};
use mp_recognize::MediaInfo;
use mp_storage::instances::StorageRecord;
use serde_json::{Value, json};

use crate::AppState;
use crate::query::Param;
use crate::recognize::{MediaRecognizer, MetaQuery};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::system::system_config;

/// 内置媒体来源（`MediaSource` 枚举成员）。
pub(crate) const MEDIA_SOURCES: &[&str] =
    &["themoviedb", "douban", "bangumi", "anilist", "imdb", "tvdb"];
/// 媒体类型（`MediaType` 枚举成员）。
pub(crate) const MEDIA_TYPES: &[&str] = &["电影", "电视剧", "系列", "未知"];

/// `MediaSource(value)`：内置来源、别名或合法插件来源标识。
pub(crate) fn media_source(raw: &str) -> Option<String> {
    mp_recognize::identity::normalize_source(raw)
}

/// `MediaType(value)`：按值匹配。
pub(crate) fn media_type(raw: &str) -> Option<String> {
    MEDIA_TYPES.contains(&raw).then(|| raw.to_owned())
}

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const NAME: &[Param] = &[Param::required_str("path"), Param::required_str("filetype")];
    const PREVIEW: &[Param] = &[
        Param::required_str("title"),
        Param::str("subtitle"),
        Param::str("custom_words"),
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
        Param::str("media_id"),
        Param::enumeration("mtype", MEDIA_TYPES, media_type),
    ];
    vec![
        route(
            Method::GET,
            "/transfer/name",
            Guard::Token,
            NAME,
            get(query_name),
        ),
        route(
            Method::GET,
            "/transfer/name/preview",
            Guard::Token,
            PREVIEW,
            get(preview_name),
        ),
    ]
}

/// 一次请求的命名环境：命名设置、分类解析器与识别服务。
pub(crate) struct Naming {
    /// 命名设置。
    pub settings: NamingSettings,
    /// 分类解析器（活动分类策略）。
    pub resolver: CategoryResolver,
    /// 识别服务。
    pub recognizer: Arc<dyn MediaRecognizer>,
}

impl Naming {
    /// 读取当前配置与分类策略。
    pub async fn load(state: &AppState, service: &Arc<AuthService>) -> Result<Self, ApiError> {
        let classification = state.classification(service).await?;
        let policy = mp_classify::execution::PolicySource::active_policy(&*classification.runtime)
            .map(|policy| policy.to_value());
        let settings =
            NamingSettings::from_settings(&service.settings(), &crate::sysinfo::hostname());
        Ok(Self {
            settings,
            resolver: CategoryResolver::new(policy),
            recognizer: state.recognizer(service),
        })
    }

    /// `TransferChain.recommend_name`：电视剧先取当前季的 TMDB 集信息（媒体季号，否则元数据的数字季号，
    /// 否则第 1 季），再按媒体类型的重命名格式渲染推荐的相对路径。
    pub async fn recommend_name(
        &self,
        meta: &MetaInfo,
        media: &MediaInfo,
    ) -> Result<String, RenameError> {
        let episodes = if media.media_type() == Some(MediaType::Tv) {
            let season = mp_naming::episodes_season(meta, media);
            let tmdbid = media.get("tmdb_id").and_then(Value::as_i64);
            let group = media.get("episode_group").and_then(Value::as_str);
            let episodes = self.recognizer.tmdb_episodes(tmdbid, season, group).await;
            (!episodes.is_empty()).then_some(episodes)
        } else {
            None
        };
        Namer {
            settings: &self.settings,
            resolver: &self.resolver,
            hooks: &NoRenameHooks,
        }
        .recommend_name(meta, media, episodes.as_deref())
    }

    /// 媒体类型对应的重命名格式（已规范分隔符）。
    fn rename_format(&self, media_type: MediaType) -> String {
        self.settings.rename_format(Some(media_type))
    }
}

/// 没有媒体根目录时按父目录层级推导名称：三层以上取倒数第二层父目录，否则取直接父目录。
fn fallback_parent(parents: &[String]) -> Option<String> {
    if parents.len() > 2 {
        Some(pypath::name(&parents[1]))
    } else {
        parents.first().map(|p| pypath::name(p))
    }
}

/// `GET /transfer/name`：按文件路径识别并返回整理后的文件名（`filetype=dir` 时为媒体根目录名）。
async fn query_name(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let path = ctx.query.str("path").unwrap_or_default();
    let filetype = ctx.query.str("filetype").unwrap_or_default();
    let naming = Naming::load(&state, &service).await?;
    let (meta, media) = naming
        .recognizer
        .recognize_by_path(path)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let Some(media) = media else {
        return Ok(response::fail("未识别到媒体信息"));
    };
    let new_path = naming
        .recommend_name(&meta, &media)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    if new_path.is_empty() {
        return Ok(response::fail("未识别到新名称"));
    }
    let new_name = if filetype == "dir" {
        let Some(media_type) = media.media_type() else {
            return Ok(response::fail("未识别到媒体类型"));
        };
        match mp_naming::directory::get_media_root_path(
            &naming.rename_format(media_type),
            &new_path,
        ) {
            Some(root) => pypath::name(&root),
            None => fallback_parent(&pypath::parents(&new_path))
                .ok_or_else(|| ApiError::internal(&"重命名路径没有父目录"))?,
        }
    } else {
        pypath::name(&new_path)
    };
    Ok(response::ok(json!({ "name": new_name })))
}

/// `_build_preview_metainfo`：含路径分隔符（且不是 URL）时按路径处理；后缀是媒体扩展名时按文件路径
/// 解析并保留原标题，否则按标题与副标题解析。返回元数据与路径形式的源路径。
fn preview_metainfo(
    title: &str,
    subtitle: Option<&str>,
    custom_words: Option<&str>,
    naming: &Naming,
) -> (MetaInfo, Option<String>) {
    let has_path_sep = (title.contains('/') || title.contains('\\')) && !title.contains("://");
    let title_path = pypath::normalize(&title.replace('\\', "/"));
    let src_path = has_path_sep.then(|| title_path.clone());
    let suffix = pypath::suffix(&title_path).to_lowercase();
    let is_media = naming
        .settings
        .media_extensions
        .iter()
        .any(|ext| ext.to_lowercase() == suffix);
    let meta = title_metainfo(
        title,
        (has_path_sep && is_media).then_some(title_path.as_str()),
        subtitle,
        custom_words,
        &naming.recognizer.parse_options(),
    );
    (meta, src_path)
}

/// 标题是媒体文件路径（`path`）时按路径解析并保留原标题，否则按标题与副标题解析；`custom_words` 每行一条。
pub(crate) fn title_metainfo(
    title: &str,
    path: Option<&str>,
    subtitle: Option<&str>,
    custom_words: Option<&str>,
    options: &ParseOptions,
) -> MetaInfo {
    let words: Option<Vec<String>> = custom_words
        .filter(|w| !w.is_empty())
        .map(|w| w.split('\n').map(str::to_owned).collect());
    let Some(path) = path else {
        return mp_meta::parse_metainfo(title, subtitle, words.as_deref(), options);
    };
    let mut meta = mp_meta::parse_metainfo_path(path, words.as_deref(), options);
    title.clone_into(&mut meta.title);
    meta
}

/// `_resolve_preview_target_dir`：重命名路径里的媒体根目录，没有时按父目录层级推导。
fn preview_target_dir(naming: &Naming, new_path: &str, media_type: Option<MediaType>) -> Value {
    if let Some(media_type) = media_type
        && let Some(root) =
            mp_naming::directory::get_media_root_path(&naming.rename_format(media_type), new_path)
        && !root.is_empty()
        && root != "."
    {
        return Value::String(root);
    }
    let fallback = fallback_parent(&pypath::parents(new_path)).unwrap_or_default();
    if fallback.is_empty() {
        Value::Null
    } else {
        Value::String(fallback)
    }
}

/// 读取整理目录与存储配置，构造目录规则助手。
pub(crate) async fn directory_helper(
    service: &AuthService,
    resolver: CategoryResolver,
) -> Result<DirectoryHelper, ApiError> {
    let directories = system_config(service, "Directories").await?;
    let storages: Vec<StorageRecord> = system_config(service, "Storages")
        .await?
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    Ok(DirectoryHelper::new(
        DirectoryConf::list(&directories),
        storages,
        resolver,
        Arc::new(DeviceTopology),
    ))
}

/// `GET /transfer/name/preview`：按标题（或文件路径）识别，预览分类、目标目录、文件名与完整目标路径。
async fn preview_name(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let naming = Naming::load(&state, &service).await?;
    let title = ctx.query.str("title").unwrap_or_default();
    let (mut meta, src_path) = preview_metainfo(
        title,
        ctx.query.str("subtitle"),
        ctx.query.str("custom_words"),
        &naming,
    );
    let source = ctx.query.str("media_source").map(str::to_owned);
    let media_id = ctx
        .query
        .str("media_id")
        .filter(|id| !id.is_empty() && source.is_some())
        .map(str::to_owned);
    let query = MetaQuery {
        mtype: ctx.query.str("mtype").and_then(MediaType::from_zh),
        media_source: source,
        media_id,
        episode_group: None,
    };
    let media = naming
        .recognizer
        .recognize_by_meta(&mut meta, query)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let Some(media) = media else {
        return Ok(response::fail("未识别到媒体信息"));
    };

    let helper = directory_helper(&service, naming.resolver.clone()).await?;
    let resolution = helper.resolve_media_category(Some(&media));
    if resolution.state == "invalid_path" {
        return Ok(response::fail(
            resolution
                .message
                .as_deref()
                .unwrap_or("媒体分类目录路径无效"),
        ));
    }
    let category = resolution.path.join("/");

    let new_path = match naming.recommend_name(&meta, &media).await {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!("预览整理名称失败：{err}");
            return Ok(response::fail(&format!("重命名模板渲染失败：{err}")));
        }
    };
    if new_path.is_empty() {
        return Ok(response::fail("未识别到新名称"));
    }

    let rename_path = pypath::normalize(&new_path);
    let file_name = pypath::name(&rename_path);
    let target_dir = preview_target_dir(&naming, &rename_path, media.media_type());
    let matched = helper.get_dir(
        Some(&media),
        &DirQuery {
            src_path: src_path.as_deref(),
            ..DirQuery::default()
        },
    );
    let library_path = match matched {
        Some(dir) if dir.library_path.as_deref().is_some_and(|p| !p.is_empty()) => Some(
            helper
                .build_media_library_path(dir, &media, None, None)
                .map_err(|e| ApiError::internal(&e))?,
        ),
        _ => None,
    };
    let full_path = library_path
        .as_deref()
        .map(|library| pypath::join(library, &rename_path));
    let text = |value: String| {
        if value.is_empty() {
            Value::Null
        } else {
            Value::String(value)
        }
    };
    Ok(response::ok(json!({
        "category": text(category),
        "target_dir": target_dir,
        "file_name": text(file_name),
        "rename_path": rename_path,
        "library_path": library_path,
        "full_path": full_path,
    })))
}
