//! 识别与手动刮削（工单 #90；Python `app/api/endpoints/media.py` 的 `recognize*` 与 `scrape`）。
//!
//! | 路径（`{API_V1_STR}` 下） | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /media/recognize`、`/media/recognize2` | 令牌 / API 令牌 | 识别标题（或写成标题的媒体文件路径） |
//! | `GET /media/recognize_file`、`/media/recognize_file2` | 令牌 / API 令牌 | 按文件路径识别 |
//! | `POST /media/scrape/{storage}` | 管理 | 刮削文件或目录，覆盖已有的 NFO 与图片 |
//!
//! 按路径识别只解析路径文本，不访问磁盘，不能用来探测文件是否存在。
//!
//! 手动刮削与 Python 有几处有意差异：
//! - 不是超级管理员的管理用户与 [`super::storage_files`] 一样，只能刮削已配置的下载与媒体库目录里的对象；Python 只查
//!   管理权限，可以写任意路径，也可以用“刮削路径不存在”探测文件；
//! - 目录里指向允许范围外的符号链接不跟随，也不写入范围外的目录，跳过的数量写在消息里；
//! - 已去掉的存储直接返回不支持；Python 会按路径识别并尝试写入；
//! - 单个文件失败时继续刮削其余文件，最后返回失败；没能下载或保存的图片数写在消息里（Python 只记日志）；
//! - 刮削在后台任务里执行，客户端断开后继续（与 Python 的同步接口相同），停机时中断。

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_meta::{MediaType, MetaInfo, parse_metainfo_path};
use mp_naming::pypath;
use mp_recognize::MediaInfo;
use mp_recognize::identity::resolve_explicit;
use mp_scrape::control::STOPPED_MESSAGE;
use mp_scrape::{
    HttpImageFetcher, LocalScrapeStorage, ScrapeDeps, ScrapeOutcome, ScrapeRequest, ScrapeScope,
    ScrapeSettings, ScrapingChain, ScrapingConfig,
};
use mp_storage::fileitem::LOCAL;
use mp_storage::{FileItem, pathutil};
use serde_json::json;

use crate::AppState;
use crate::media::MediaCatalog;
use crate::media_schema;
use crate::query::Param;
use crate::recognize::{MediaRecognizer, MetaQuery};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::storage_files::{StorageView, ensure_manage_item, local_roots, parse_fileitem};
use crate::routes::system::system_config;
use crate::routes::transfer::{
    MEDIA_SOURCES, MEDIA_TYPES, media_source, media_type, title_metainfo,
};

/// 刮削开关。
const SCRAPING_SWITCHES_KEY: &str = "ScrapingSwitchs";
const INVALID_ID: &str = "媒体ID格式无效";

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const TITLE: &[Param] = &[
        Param::required_str("title"),
        Param::str("subtitle"),
        Param::str("custom_words"),
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
    ];
    const FILE: &[Param] = &[
        Param::required_str("path"),
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
    ];
    const SCRAPE: &[Param] = &[
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
        Param::str("media_id"),
        Param::enumeration("type_name", MEDIA_TYPES, media_type),
        Param::str("episode_group"),
    ];
    let get_route = |path, guard, params, handler| route(Method::GET, path, guard, params, handler);
    vec![
        get_route("/media/recognize", Guard::Token, TITLE, get(recognize)),
        get_route("/media/recognize2", Guard::ApiToken, TITLE, get(recognize)),
        get_route(
            "/media/recognize_file",
            Guard::Token,
            FILE,
            get(recognize_file),
        ),
        get_route(
            "/media/recognize_file2",
            Guard::ApiToken,
            FILE,
            get(recognize_file),
        ),
        route(
            Method::POST,
            "/media/scrape/{storage}",
            Guard::ManageUser,
            SCRAPE,
            post(scrape),
        ),
    ]
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(&error)
}

// ---------------------------------------------------------------------------
// 识别
// ---------------------------------------------------------------------------

/// 按请求的来源识别并返回上下文；识别不到时仍返回解析出的元数据。
async fn recognized_context(
    recognizer: &dyn MediaRecognizer,
    mut meta: MetaInfo,
    ctx: &Ctx,
) -> Result<Response, ApiError> {
    let query = MetaQuery {
        media_source: ctx.query.str("media_source").map(str::to_owned),
        ..MetaQuery::default()
    };
    let media = recognizer
        .recognize_by_meta(&mut meta, query)
        .await
        .map_err(internal)?;
    let context = media_schema::context(&meta, media.as_ref())
        .map_err(|error| internal(format!("响应模型校验失败：{error}")))?;
    Ok(response::ok(context))
}

/// `GET /media/recognize`、`/media/recognize2`。
async fn recognize(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let recognizer = state.recognizer(&service);
    let title = ctx.query.str("title").unwrap_or_default();
    let path = media_file_path(title, &service.settings().rmt_mediaext);
    let meta = title_metainfo(
        title,
        path.as_deref(),
        ctx.query.str("subtitle"),
        ctx.query.str("custom_words"),
        &recognizer.parse_options(),
    );
    recognized_context(recognizer.as_ref(), meta, &ctx).await
}

/// 第三方客户端把媒体文件路径当标题传入时，返回统一分隔符后的路径。
fn media_file_path(title: &str, extensions: &[String]) -> Option<String> {
    if !title.contains(['/', '\\']) || title.contains("://") {
        return None;
    }
    let path = pypath::normalize(&title.replace('\\', "/"));
    extensions
        .contains(&pypath::suffix(&path).to_lowercase())
        .then_some(path)
}

/// `GET /media/recognize_file`、`/media/recognize_file2`：只解析路径文本，不访问磁盘。
async fn recognize_file(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let recognizer = state.recognizer(&state.auth()?);
    let path = ctx.query.str("path").unwrap_or_default();
    let meta = parse_metainfo_path(path, None, &recognizer.parse_options());
    recognized_context(recognizer.as_ref(), meta, &ctx).await
}

// ---------------------------------------------------------------------------
// 手动刮削
// ---------------------------------------------------------------------------

/// 手动刮削的识别参数。
struct Selection {
    media_source: Option<String>,
    /// 已核对的来源原生标识；给出时一定有来源
    media_id: Option<String>,
    mtype: Option<MediaType>,
    episode_group: Option<String>,
}

impl Selection {
    /// 校验请求指定的媒体身份。
    fn from_query(ctx: &Ctx) -> Result<Self, &'static str> {
        let text = |name: &str| ctx.query.str(name).map(str::to_owned);
        let media_source = text("media_source");
        let media_id = match ctx.query.str("media_id") {
            None => None,
            Some(id) => {
                let id = mp_recognize::identity::py_strip(id);
                if id.is_empty() {
                    return Err(INVALID_ID);
                }
                let source = media_source
                    .as_deref()
                    .ok_or("指定媒体ID时必须同时指定媒体数据源")?;
                if !is_valid_media_id(source, id) {
                    return Err(INVALID_ID);
                }
                Some(id.to_owned())
            }
        };
        Ok(Self {
            media_source,
            media_id,
            mtype: ctx.query.str("type_name").and_then(MediaType::from_zh),
            episode_group: text("episode_group"),
        })
    }
}

/// `_is_valid_source_media_id`：非零的来源原生标识，`IMDb` 必须是 `tt` 加数字。
fn is_valid_media_id(source: &str, id: &str) -> bool {
    match resolve_explicit(Some(source), Some(id)) {
        Some((source, id)) if source == "imdb" => id
            .strip_prefix("tt")
            .is_some_and(|digits| !digits.is_empty() && digits.chars().all(char::is_numeric)),
        found => found.is_some(),
    }
}

/// `POST /media/scrape/{storage}`。
async fn scrape(
    State(state): State<AppState>,
    Path(storage): Path<String>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?.clone();
    let item = parse_fileitem(&headers, &body)?;
    if !item.has_path() {
        return Ok(response::fail("刮削路径无效"));
    }
    let selection = match Selection::from_query(&ctx) {
        Ok(selection) => selection,
        Err(message) => return Ok(response::fail(message)),
    };
    let control = state.scrape_control().clone();
    // 客户端断开不影响已经开始的刮削。
    let job = tokio::spawn(async move {
        control
            .run(Box::pin(manual_scrape(
                &state, &user, item, &storage, selection,
            )))
            .await
    });
    let outcome = job.await.map_err(internal)?;
    let (success, message) = outcome.unwrap_or_else(|| Ok((false, STOPPED_MESSAGE.to_owned())))?;
    Ok(response::reply(success, &message, json!(null)))
}

/// `_scrape_impl` 校验参数之后的部分；返回是否成功与消息。
async fn manual_scrape(
    state: &AppState,
    user: &UserRecord,
    item: FileItem,
    storage: &str,
    selection: Selection,
) -> Result<(bool, String), ApiError> {
    let failed = |message: String| Ok((false, message));
    let service = state.auth()?;
    let view = StorageView::load(&service).await?;
    let requested = item.storage.as_deref().filter(|name| !name.is_empty());
    for name in [Some(storage), requested].into_iter().flatten() {
        if !view.supports(Some(name)) {
            return failed(format!("不支持的存储类型：{name}"));
        }
    }
    let has_storage = requested.is_some();
    let local = state.storage(&service);
    let mut item = ensure_manage_item(&local, &view, &item, user).await?;
    // 没有写明存储时不当作本地存储，由刮削链返回错误。
    item.storage = has_storage.then(|| LOCAL.to_owned());

    let catalog = state.media_catalog()?;
    let recognizer = state.recognizer(&service);
    let path = item.path_os().to_string_lossy().into_owned();
    let mut meta = parse_metainfo_path(&path, None, &recognizer.parse_options());
    let media =
        recognize_target(recognizer.as_ref(), catalog.as_ref(), &mut meta, &selection).await?;
    let Some(media) = media else {
        return failed("刮削失败，无法识别媒体信息".to_owned());
    };
    if storage == LOCAL && !matches!(local.get_item_strict(item.as_path()).await, Ok(Some(_))) {
        return failed("刮削路径不存在".to_owned());
    }

    let chain = scraping_chain(state, &service, catalog.as_ref()).await?;
    let request = ScrapeRequest {
        meta: Some(meta),
        mediainfo: Some(media),
        overwrite: true,
        scope: Some(scope(&item, view, user.is_superuser).await?),
        ..ScrapeRequest::new(item)
    };
    let outcome = chain.scrape_metadata(request).await.map_err(internal)?;
    Ok((outcome.success, summary(&outcome)))
}

/// 按指定身份或文件路径识别，补全图片并记下请求的刮削来源。
async fn recognize_target(
    recognizer: &dyn MediaRecognizer,
    catalog: &dyn MediaCatalog,
    meta: &mut MetaInfo,
    selection: &Selection,
) -> Result<Option<MediaInfo>, ApiError> {
    let source = selection.media_source.as_deref();
    let media = if let (Some(source), Some(id)) = (source, &selection.media_id) {
        let group = selection.episode_group.as_deref();
        recognizer
            .recognize_media_with_meta(meta, selection.mtype, source, id, group)
            .await
    } else {
        let query = MetaQuery {
            media_source: selection.media_source.clone(),
            episode_group: selection.episode_group.clone(),
            ..MetaQuery::default()
        };
        recognizer.recognize_by_meta(meta, query).await
    };
    let Some(mut media) = media.map_err(internal)? else {
        return Ok(None);
    };
    catalog.obtain_images(&mut media).await;
    if let Some(source) = source {
        media.set("scrape_source", json!(source));
    }
    Ok(Some(media))
}

/// 按当前配置组成刮削链；目录占用与停机状态全进程共用。
async fn scraping_chain(
    state: &AppState,
    service: &Arc<AuthService>,
    catalog: &dyn MediaCatalog,
) -> Result<ScrapingChain, ApiError> {
    let sources = catalog
        .scrape_sources()
        .ok_or_else(|| internal("媒体查询服务不支持刮削"))?;
    let switches = system_config(service, SCRAPING_SWITCHES_KEY).await?;
    let policies = ScrapingConfig::from_value(Some(&switches)).map_err(internal)?;
    let settings = service.settings().clone();
    let scrape_settings = ScrapeSettings::from_settings(&settings);
    let deps = ScrapeDeps {
        storage: Arc::new(LocalScrapeStorage::new(state.storage(service))),
        modules: sources.modules,
        fetcher: Arc::new(HttpImageFetcher::from_settings(&settings)),
        recognizer: sources.recognizer,
        settings: Arc::new(move || scrape_settings.clone()),
        parse_options: sources.parse_options,
        temp_dir: std::env::temp_dir(),
    };
    Ok(ScrapingChain::new(deps, policies).with_control(state.scrape_control().clone()))
}

/// 允许读写的目录：已配置的下载与媒体库目录；超级管理员另加所选目录（文件为所在目录），以及季图片写入的上级目录。
async fn scope(
    item: &FileItem,
    view: StorageView,
    superuser: bool,
) -> Result<ScrapeScope, ApiError> {
    let path = pathutil::py_path(item.path_os());
    let is_file = item.kind.as_deref() == Some("file");
    let resolve = move || {
        let mut scope = ScrapeScope {
            trees: local_roots(&view),
            directories: Vec::new(),
        };
        if superuser {
            let parent = || pathutil::realpath(pathutil::parent(FsPath::new(&path)));
            if is_file {
                scope.trees.push(parent());
            } else {
                scope.trees.push(pathutil::realpath(&path));
                scope.directories.push(parent());
            }
        }
        scope
    };
    tokio::task::spawn_blocking(resolve).await.map_err(internal)
}

/// 刮削消息，附上没有完成的部分。
fn summary(outcome: &ScrapeOutcome) -> String {
    let images = match outcome.failed_images {
        0 => String::new(),
        count => format!("，{count} 张图片未能下载或保存"),
    };
    let directories = match outcome.skipped_directories {
        0 => String::new(),
        count => format!("，已跳过 {count} 个不在允许范围内的目录"),
    };
    format!("{}{images}{directories}", outcome.message)
}
