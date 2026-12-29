//! `/storage` 文件管理：浏览、Agent 浏览、新建目录、删除、下载、图片预览与重命名（Python
//! `app/api/endpoints/storage.py` 的文件操作部分与 `FileManagerModule` 的调度）。
//!
//! 只有本地存储由本服务处理；远端存储（含已配置的远端实例）按 Python “模块不支持该存储”的结果
//! 返回（浏览为空、操作失败、下载 500）。
//!
//! 授权边界与 Python 相同：超级管理员可以操作任意路径；其他管理用户与 Agent 浏览只能操作按路径
//! 查询并核验过的服务端对象，且对象（按真实路径解析符号链接后）必须位于已配置的下载或媒体库目录内。

use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_naming::pypath;
use mp_storage::browse::{Glob, NaturalKey, is_safe_child_name};
use mp_storage::fileitem::{FileItem, LOCAL, split_uri};
use mp_storage::instances::{
    StorageRecord, StorageSnapshot, is_same_storage, resolve_storage, storage_id,
};
use mp_storage::{LocalStorage, mime, pathutil};
use serde_json::{Map, Value};

use crate::AppState;
use crate::registry::Ctx;
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue, int_message};
use crate::routes::storage::directory_conf;
use crate::routes::system::{system_config, truthy};
use crate::routes::transfer::Naming;

/// 批量重命名的进度键（Python `ProgressKey.BatchRename`）。
const BATCH_RENAME_PROGRESS: &str = "batchrename";

// ---------------------------------------------------------------------------
// 请求体：`FileItem`
// ---------------------------------------------------------------------------

fn issue(
    location: &[Value],
    field: &str,
    message: &str,
    error_type: &'static str,
) -> ValidationIssue {
    let mut location = location.to_vec();
    location.push(Value::String(field.to_owned()));
    ValidationIssue {
        location,
        message: message.to_owned(),
        error_type,
    }
}

/// pydantic 宽松 `Optional[float]`。
pub(crate) fn lax_float(value: &Value) -> Result<Option<f64>, (&'static str, &'static str)> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(if *b { 1.0 } else { 0.0 })),
        Value::Number(n) => Ok(n.as_f64()),
        Value::String(s) => s.trim().parse::<f64>().map(Some).map_err(|_| {
            (
                "float_parsing",
                "Input should be a valid number, unable to parse string as a number",
            )
        }),
        _ => Err(("float_type", "Input should be a valid number")),
    }
}

/// 按 pydantic `FileItem` 校验一个对象（宽松模式，多余字段忽略），问题位置以 `location` 为前缀。
pub(crate) fn item_from_object(
    object: &Map<String, Value>,
    location: &[Value],
    issues: &mut Vec<ValidationIssue>,
) -> FileItem {
    let mut item = FileItem::default();
    let mut text = |name: &str, default: Option<&str>| -> Option<String> {
        match object.get(name) {
            None => default.map(str::to_owned),
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                issues.push(issue(
                    location,
                    name,
                    "Input should be a valid string",
                    "string_type",
                ));
                None
            }
        }
    };
    item.path = text("path", Some("/")).map(Into::into);
    item.storage = text("storage", Some(LOCAL));
    item.kind = text("type", None);
    item.name = text("name", None).map(Into::into);
    item.basename = text("basename", None).map(Into::into);
    item.extension = text("extension", None).map(Into::into);
    let int = |name: &str, issues: &mut Vec<ValidationIssue>| -> Option<i64> {
        match mp_auth::lax::optional_int(object.get(name)) {
            Ok(value) => value,
            Err(e) => {
                issues.push(issue(location, name, int_message(e.0), e.0));
                None
            }
        }
    };
    item.size = int("size", issues);
    item.modify_time = match object.get("modify_time").map_or(Ok(None), lax_float) {
        Ok(value) => value,
        Err((kind, message)) => {
            issues.push(issue(location, "modify_time", message, kind));
            None
        }
    };
    item.modify_time_ns = int("modify_time_ns", issues);
    item.change_time_ns = int("change_time_ns", issues);
    item.children = match object.get("children") {
        None => Some(Vec::new()),
        Some(Value::Null) => None,
        Some(Value::Array(children)) => {
            let mut out = Vec::new();
            for (index, child) in children.iter().enumerate() {
                let mut child_location = location.to_vec();
                child_location.push(Value::String("children".into()));
                child_location.push(Value::from(index));
                if let Value::Object(child) = child {
                    out.push(item_from_object(child, &child_location, issues));
                } else {
                    issues.push(ValidationIssue {
                        location: child_location,
                        message:
                            "Input should be a valid dictionary or object to extract fields from"
                                .into(),
                        error_type: "model_attributes_type",
                    });
                }
            }
            Some(out)
        }
        Some(_) => {
            issues.push(issue(
                location,
                "children",
                "Input should be a valid list",
                "list_type",
            ));
            None
        }
    };
    let mut text = |name: &str| -> Option<String> {
        match object.get(name) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                issues.push(issue(
                    location,
                    name,
                    "Input should be a valid string",
                    "string_type",
                ));
                None
            }
        }
    };
    item.fileid = text("fileid");
    item.parent_fileid = text("parent_fileid");
    item.thumbnail = text("thumbnail");
    item.pickcode = text("pickcode");
    item.drive_id = text("drive_id");
    item.url = text("url");
    item
}

/// 解析 JSON 请求体为 `FileItem`；不合法时 422。
pub(crate) fn parse_fileitem(headers: &HeaderMap, body: &Bytes) -> Result<FileItem, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let fields = Fields::parse_json_body(body, content_type);
    if !fields.body_ok() {
        fields.finish()?;
        return Err(ApiError::internal(&"请求体无效"));
    }
    let object: Map<String, Value> = match serde_json::from_slice(body) {
        Ok(Value::Object(object)) => object,
        _ => return Err(ApiError::internal(&"请求体无效")),
    };
    let mut issues = Vec::new();
    let item = item_from_object(&object, &[Value::String("body".into())], &mut issues);
    if issues.is_empty() {
        Ok(item)
    } else {
        Err(ApiError::validation(issues))
    }
}

/// 文件项列表的 JSON；含非 UTF-8 文本时为 500（Python 序列化失败）。
pub(crate) fn items_json(items: &[FileItem]) -> Result<Vec<Value>, ApiError> {
    items
        .iter()
        .map(|item| {
            item.to_json()
                .map_err(|_| ApiError::internal(&"文件项含有非 UTF-8 文本"))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 存储配置与授权
// ---------------------------------------------------------------------------

/// 一次请求使用的存储配置快照。
pub(crate) struct StorageView {
    /// 规范化后的存储实例记录。
    pub records: Vec<StorageRecord>,
    snapshot: StorageSnapshot,
    directories: Value,
}

impl StorageView {
    /// 读取 `Storages` 与 `Directories`。
    pub async fn load(service: &AuthService) -> Result<Self, ApiError> {
        let storages = system_config(service, "Storages").await?;
        let records: Vec<StorageRecord> = storages
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let snapshot = StorageSnapshot::new(&records);
        let directories = system_config(service, "Directories").await?;
        Ok(Self {
            records,
            snapshot,
            directories,
        })
    }

    /// 模块是否处理该存储（只有本地存储）。
    pub(crate) fn supports(&self, storage: Option<&str>) -> bool {
        storage
            .filter(|s| !s.is_empty())
            .is_some_and(|s| resolve_storage(&self.records, s).is_local())
    }
}

/// Python `_split_agent_storage_path`。
fn split_agent_path(value: Option<&str>, default_storage: &str) -> (String, String) {
    let mut raw = value.filter(|v| !v.is_empty()).unwrap_or("/").to_owned();
    if raw.trim().is_empty() {
        "/".clone_into(&mut raw);
    }
    let default_storage = if default_storage.is_empty() {
        LOCAL
    } else {
        default_storage
    };
    let (storage, path) = split_uri(&raw, default_storage);
    (
        storage,
        if path.is_empty() {
            "/".to_owned()
        } else {
            path
        },
    )
}

fn storage_or_local(item: &FileItem) -> &str {
    item.storage
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(LOCAL)
}

/// Python `_canonical_storage_item`：统一 `storage:/path` 写法并冻结实例 ID。
fn canonical(item: &FileItem, view: &StorageView) -> FileItem {
    let (storage, path) = split_agent_path(item.path_str(), storage_or_local(item));
    let storage = storage_id(&view.records, &storage);
    if item.storage.as_deref() == Some(storage.as_str()) && item.path_str() == Some(path.as_str()) {
        return item.clone();
    }
    FileItem {
        storage: Some(storage),
        path: Some(path.into()),
        ..item.clone()
    }
}

/// `Path(raw).expanduser()`，再要求为绝对路径；无法展开时为 `Err`（Python `RuntimeError`）。
fn expand_absolute(raw: &str) -> Result<Option<PathBuf>, ()> {
    let normalized = pathutil::py_path(raw);
    let expanded = pathutil::expanduser(&normalized.to_string_lossy()).ok_or(())?;
    Ok(expanded.starts_with('/').then(|| PathBuf::from(expanded)))
}

/// 已配置的下载与媒体库目录（存储 ID 与路径）；配置无效时为 `None`。
fn configured_roots(view: &StorageView) -> Option<Vec<(String, String)>> {
    let mut roots = Vec::new();
    if truthy(&view.directories) {
        for value in view.directories.as_array()? {
            let conf = directory_conf(value).ok()?;
            for (path_key, storage_key) in [
                ("download_path", "storage"),
                ("library_path", "library_storage"),
            ] {
                let Some(path) = conf
                    .get(path_key)
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
                else {
                    continue;
                };
                let root_storage = conf
                    .get(storage_key)
                    .and_then(Value::as_str)
                    .unwrap_or(LOCAL);
                let (root_storage, root_raw) = split_agent_path(Some(path), root_storage);
                roots.push((view.snapshot.get_id(&root_storage), root_raw));
            }
        }
    }
    Some(roots)
}

/// 已配置的本地下载与媒体库目录的真实路径；配置无效时为空。
pub(crate) fn local_roots(view: &StorageView) -> Vec<PathBuf> {
    configured_roots(view)
        .into_iter()
        .flatten()
        .filter(|(storage, _)| storage == LOCAL)
        .filter_map(|(_, raw)| expand_absolute(&raw).ok().flatten())
        .map(pathutil::realpath)
        .collect()
}

/// Python `_is_agent_storage_path_allowed`：目标（真实路径）是否位于已配置的下载或媒体库目录内。
fn path_allowed(item: &FileItem, view: &StorageView) -> bool {
    let (storage, raw) = split_agent_path(item.path_str(), storage_or_local(item));
    let requested_storage = view.snapshot.get_id(&storage);
    let Some(roots) = configured_roots(view) else {
        return false;
    };
    if requested_storage == LOCAL {
        let Ok(requested) = expand_absolute(&raw) else {
            return false;
        };
        let Some(requested) = requested else {
            return false;
        };
        let target = pathutil::realpath(&requested);
        for (root_storage, root_raw) in &roots {
            let Ok(root) = expand_absolute(root_raw) else {
                return false;
            };
            let Some(root) = root.filter(|_| root_storage == LOCAL) else {
                continue;
            };
            if pathutil::is_relative_to(&target, pathutil::realpath(&root)) {
                return true;
            }
        }
        return false;
    }
    let remote = |raw: &str| pathutil::normpath(&format!("/{}", raw.trim_start_matches('/')));
    let requested = remote(&raw);
    roots.iter().any(|(root_storage, root_raw)| {
        if *root_storage != requested_storage {
            return false;
        }
        let root = remote(root_raw);
        requested == root || requested.starts_with(&format!("{}/", root.trim_end_matches('/')))
    })
}

/// Python `_storage_identity_matches`。
fn identity_matches(requested: &FileItem, actual: &FileItem, view: &StorageView) -> bool {
    if !is_same_storage(
        &view.records,
        Some(storage_or_local(requested)),
        Some(storage_or_local(actual)),
    ) {
        return false;
    }
    let same = |a: &Option<String>, b: &Option<String>| a.is_none() || a == b;
    same(&requested.fileid, &actual.fileid) && same(&requested.drive_id, &actual.drive_id)
}

/// `StorageChain().get_item`：严格查询，查询失败视为没有结果。
async fn get_item(storage: &LocalStorage, view: &StorageView, item: &FileItem) -> Option<FileItem> {
    if item.storage.as_deref().is_none_or(str::is_empty) || !item.has_path() {
        return None;
    }
    if !view.supports(item.storage.as_deref()) {
        return None;
    }
    storage.get_item_strict(item.as_path()).await.ok().flatten()
}

/// Python `_resolve_verified_storage_item`：按路径查询并核验存储对象。
async fn resolve_verified(
    storage: &LocalStorage,
    view: &StorageView,
    item: &FileItem,
) -> Option<FileItem> {
    let item = canonical(item, view);
    if !path_allowed(&item, view) {
        return None;
    }
    let actual = get_item(storage, view, &item).await?;
    (identity_matches(&item, &actual, view) && path_allowed(&actual, view)).then_some(actual)
}

/// Python `_ensure_manage_storage_item`。
pub(crate) async fn ensure_manage_item(
    storage: &LocalStorage,
    view: &StorageView,
    item: &FileItem,
    user: &UserRecord,
) -> Result<FileItem, ApiError> {
    let item = canonical(item, view);
    if user.is_superuser {
        return Ok(item);
    }
    resolve_verified(storage, view, &item)
        .await
        .ok_or_else(|| ApiError::forbidden("无法验证存储对象或对象不在允许范围内"))
}

/// Python `_ensure_manage_storage_path`。
fn ensure_manage_path(
    view: &StorageView,
    item: &FileItem,
    user: &UserRecord,
) -> Result<(), ApiError> {
    if user.is_superuser || path_allowed(item, view) {
        Ok(())
    } else {
        Err(ApiError::forbidden("管理用户只能操作已配置的存储目录"))
    }
}

fn remote_path(item: &FileItem) -> String {
    let raw = item.path_str().filter(|p| !p.is_empty()).unwrap_or("/");
    pathutil::normpath(&format!("/{}", raw.trim_start_matches('/')))
}

fn posix_join(base: &str, name: &str) -> String {
    if name.starts_with('/') {
        name.to_owned()
    } else if base.is_empty() || base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// Python `_storage_child_item`。
fn child_item(item: &FileItem, name: &str) -> FileItem {
    let path = if storage_or_local(item) == LOCAL {
        let base = item
            .path
            .as_deref()
            .filter(|p| !p.is_empty())
            .unwrap_or(OsStr::new("/"));
        pathutil::join(pathutil::py_path(base), name).into_os_string()
    } else {
        posix_join(&remote_path(item), name).into()
    };
    FileItem {
        path: Some(path),
        ..item.clone()
    }
}

/// Python `_storage_sibling_item`。
fn sibling_item(item: &FileItem, name: &str) -> FileItem {
    let path = if storage_or_local(item) == LOCAL {
        let base = item
            .path
            .as_deref()
            .filter(|p| !p.is_empty())
            .unwrap_or(OsStr::new("/"));
        pathutil::join(pathutil::parent(base), name).into_os_string()
    } else {
        let source = remote_path(item);
        let cut = source.rfind('/').map_or(0, |i| i + 1);
        let mut dirname = source[..cut].to_owned();
        if !dirname.is_empty() && dirname.bytes().any(|b| b != b'/') {
            dirname = dirname.trim_end_matches('/').to_owned();
        }
        posix_join(&dirname, name).into()
    };
    FileItem {
        path: Some(path),
        fileid: None,
        parent_fileid: None,
        ..item.clone()
    }
}

// ---------------------------------------------------------------------------
// 存储模块调度（FileManagerModule）
// ---------------------------------------------------------------------------

/// `StorageChain().list_files`（不递归）：不支持的存储或查询失败为 `None`。
async fn list_children(
    storage: &LocalStorage,
    view: &StorageView,
    item: &FileItem,
) -> Option<Vec<FileItem>> {
    if !view.supports(item.storage.as_deref()) {
        return None;
    }
    storage.list(item).await.ok()
}

/// 递归收集文件（与 Python 的递归顺序相同：遇到目录立即深入）。
async fn list_files_recursive(storage: &LocalStorage, item: &FileItem) -> Option<Vec<FileItem>> {
    let mut result = Vec::new();
    let mut stack: Vec<std::vec::IntoIter<FileItem>> =
        vec![storage.list(item).await.ok()?.into_iter()];
    while let Some(iter) = stack.last_mut() {
        match iter.next() {
            Some(child) if child.is_dir() => {
                let children = storage.list(&child).await.ok()?;
                stack.push(children.into_iter());
            }
            Some(child) => result.push(child),
            None => {
                stack.pop();
            }
        }
    }
    Some(result)
}

fn time_key(item: &FileItem) -> f64 {
    item.modify_time.unwrap_or(f64::NEG_INFINITY)
}

/// 非空的 `keyword` 查询参数。
fn keyword(ctx: &Ctx) -> Option<&str> {
    ctx.query.str("keyword").filter(|k| !k.is_empty())
}

/// Python `_list_files`：列举、通配符过滤与排序。
async fn filtered_list(
    storage: &LocalStorage,
    view: &StorageView,
    item: &FileItem,
    sort: Option<&str>,
    glob: Option<Glob>,
) -> Vec<FileItem> {
    let mut items = list_children(storage, view, item).await.unwrap_or_default();
    if items.is_empty() {
        return items;
    }
    if let Some(glob) = glob {
        items.retain(|i| glob.matches(i.name.as_deref().unwrap_or_default()));
    }
    if sort == Some("name") {
        items.sort_by_cached_key(|i| NaturalKey::new(i.name.as_deref().unwrap_or_default()));
    } else {
        items.sort_by(|a, b| time_key(b).total_cmp(&time_key(a)));
    }
    items
}

fn local_storage(state: &AppState, service: &Arc<AuthService>) -> Arc<LocalStorage> {
    state.storage(service)
}

// ---------------------------------------------------------------------------
// 接口
// ---------------------------------------------------------------------------

/// `POST /storage/list`：管理端浏览目录。
pub(crate) async fn list(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let item = parse_fileitem(&headers, &body)?;
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let item = ensure_manage_item(&storage, &view, &item, user).await?;
    let case_sensitive = ctx.query.bool("case_sensitive").unwrap_or(false);
    let glob = keyword(&ctx).map(|keyword| Glob::with_case(keyword, case_sensitive));
    let items = filtered_list(&storage, &view, &item, ctx.query.str("sort"), glob).await;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items_json(&items)?,
        None,
    ))
}

/// `POST /storage/agent/list`：Agent 只能浏览已核验的配置目录。
pub(crate) async fn agent_list(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let item = parse_fileitem(&headers, &body)?;
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let Some(item) = resolve_verified(&storage, &view, &item).await else {
        return Err(ApiError::forbidden("Agent 只能浏览已验证的存储目录"));
    };
    let glob = keyword(&ctx).map(Glob::new);
    let items = filtered_list(&storage, &view, &item, ctx.query.str("sort"), glob).await;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items_json(&items)?,
        None,
    ))
}

/// `POST /storage/mkdir`。
pub(crate) async fn mkdir(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let item = parse_fileitem(&headers, &body)?;
    let name = ctx.query.str("name").unwrap_or_default();
    if name.is_empty() {
        return Ok(response::reply(false, "", Value::Null));
    }
    if !is_safe_child_name(Some(name)) {
        return Ok(response::fail("目录名不能包含路径分隔符"));
    }
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let item = ensure_manage_item(&storage, &view, &item, user).await?;
    ensure_manage_path(&view, &child_item(&item, name), user)?;
    let created = view.supports(item.storage.as_deref())
        && matches!(
            storage.create_folder(&item, OsStr::new(name)).await,
            Ok(Some(_))
        );
    Ok(response::reply(created, "", Value::Null))
}

/// `POST /storage/delete`。
pub(crate) async fn delete(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let item = parse_fileitem(&headers, &body)?;
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let item = ensure_manage_item(&storage, &view, &item, user).await?;
    let deleted = view.supports(item.storage.as_deref()) && storage.delete(&item).await;
    Ok(response::reply(deleted, "", Value::Null))
}

/// `StorageChain().download_file`：本地存储直接给出源路径。
fn download_path(storage: &LocalStorage, view: &StorageView, item: &FileItem) -> Option<PathBuf> {
    if !view.supports(item.storage.as_deref()) {
        return None;
    }
    storage.download(item).ok()
}

#[allow(clippy::cast_precision_loss)]
fn st_mtime(meta: &std::fs::Metadata) -> f64 {
    meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9
}

/// 按块读取文件的响应体。
fn file_body(file: tokio::fs::File) -> Body {
    use tokio::io::AsyncReadExt as _;
    let stream = futures_util::stream::unfold(Some(file), |file| async move {
        let mut file = file?;
        let mut buffer = vec![0_u8; 64 * 1024];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(n) => {
                buffer.truncate(n);
                Some((Ok::<_, std::io::Error>(Bytes::from(buffer)), Some(file)))
            }
            Err(error) => Some((Err(error), None)),
        }
    });
    Body::from_stream(stream)
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

/// `POST /storage/download`：Starlette `FileResponse`（不支持 `Range`）。
pub(crate) async fn download(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let item = parse_fileitem(&headers, &body)?;
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let item = ensure_manage_item(&storage, &view, &item, user).await?;
    let Some(path) = download_path(&storage, &view, &item) else {
        return Err(ApiError::internal(&"文件下载失败"));
    };
    let meta = tokio::fs::metadata(&path).await.map_err(|e| {
        ApiError::internal(&format!(
            "File at path {} does not exist: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(ApiError::internal(&format!(
            "File at path {} is not a file.",
            path.display()
        )));
    }
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let mtime = st_mtime(&meta);
    let mut response = Response::new(file_body(file));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header_value(&mime::file_media_type(&path.to_string_lossy())),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(meta.len()));
    headers.insert(header::LAST_MODIFIED, header_value(&mime::http_date(mtime)));
    headers.insert(header::ETAG, header_value(&mime::etag(mtime, meta.len())));
    Ok(response)
}

/// `POST /storage/image`：读取文件并按 `image/jpeg` 返回。
pub(crate) async fn image(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let item = parse_fileitem(&headers, &body)?;
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let item = ensure_manage_item(&storage, &view, &item, user).await?;
    let Some(path) = download_path(&storage, &view, &item) else {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "图片读取出错",
        ));
    };
    let content = tokio::fs::read(&path)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let length = content.len();
    let mut response = Response::new(Body::from(content));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    Ok(response)
}

/// 递归时对子文件以 `recursive=false` 调用同一接口：校验新名称与管理权限后改名，返回是否成功
/// （无权限时与接口一样报 403）。
async fn rename_child(
    storage: &LocalStorage,
    view: &StorageView,
    item: &FileItem,
    new_name: &str,
    user: &UserRecord,
) -> Result<bool, ApiError> {
    if new_name.is_empty() || !is_safe_child_name(Some(new_name)) {
        return Ok(false);
    }
    let item = ensure_manage_item(storage, view, item, user).await?;
    ensure_manage_path(view, &sibling_item(&item, new_name), user)?;
    Ok(view.supports(item.storage.as_deref()) && storage.rename(&item, OsStr::new(new_name)).await)
}

/// 递归重命名的一个媒体文件：按路径识别，按命名模板推荐名称后改名；失败时返回提示。
async fn rename_media_file(
    naming: &Naming,
    storage: &LocalStorage,
    view: &StorageView,
    sub_file: &FileItem,
    user: &UserRecord,
) -> Result<Option<String>, ApiError> {
    let sub_path = sub_file
        .path
        .as_deref()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let file_name = pypath::name(&sub_path);
    let (meta, media) = naming
        .recognizer
        .recognize_by_path(&sub_path)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let Some(media) = media else {
        return Ok(Some(format!("{file_name} 未识别到媒体信息")));
    };
    let new_path = naming
        .recommend_name(&meta, &media)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    if new_path.is_empty() {
        return Ok(Some(format!("{file_name} 未识别到新名称")));
    }
    let renamed = rename_child(storage, view, sub_file, &pypath::name(&new_path), user).await?;
    Ok((!renamed).then(|| format!("{file_name} 重命名失败！")))
}

/// 递归重命名目录内的媒体、字幕与音频文件（其他文件跳过），任一失败即停止并返回提示。
async fn rename_children(
    state: &AppState,
    service: &Arc<AuthService>,
    storage: &LocalStorage,
    view: &StorageView,
    sub_files: &[FileItem],
    user: &UserRecord,
) -> Result<Option<String>, ApiError> {
    let naming = Naming::load(state, service).await?;
    let media_exts: Vec<String> = naming
        .settings
        .media_extensions
        .iter()
        .chain(&naming.settings.subtitle_extensions)
        .chain(&naming.settings.audio_extensions)
        .cloned()
        .collect();
    let progress = state
        .scheduler()
        .map(|s| s.progress_store().helper(BATCH_RENAME_PROGRESS));
    if let Some(progress) = &progress {
        progress.start();
    }
    let total = sub_files.len();
    let mut outcome = Ok(None);
    for (index, sub_file) in sub_files.iter().enumerate() {
        let name = sub_file
            .name
            .as_deref()
            .unwrap_or_default()
            .to_string_lossy();
        if let Some(progress) = &progress {
            #[allow(clippy::cast_precision_loss)]
            let value = (index + 1) as f64 / total as f64 * 100.0;
            progress.update(Some(value), Some(&format!("正在处理 {name} ...")), None);
        }
        if sub_file.is_dir() {
            continue;
        }
        let extension = sub_file
            .extension
            .as_deref()
            .unwrap_or_default()
            .to_string_lossy();
        if extension.is_empty() || !media_exts.contains(&format!(".{}", extension.to_lowercase())) {
            continue;
        }
        outcome = rename_media_file(&naming, storage, view, sub_file, user).await;
        if !matches!(outcome, Ok(None)) {
            break;
        }
    }
    if let Some(progress) = &progress {
        progress.end("", None, Some(100.0));
    }
    outcome
}

/// `POST /storage/rename`。
///
/// `recursive=true` 时先把目录内的媒体、字幕与音频文件逐个识别，按命名模板推荐的文件名改名（与
/// Python 相同地经同一接口的非递归路径校验），任一文件识别或改名失败即停止并报告该文件，最后改目录本身。
pub(crate) async fn rename(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let item = parse_fileitem(&headers, &body)?;
    let new_name = ctx.query.str("new_name").unwrap_or_default();
    if new_name.is_empty() {
        return Ok(response::fail("新名称为空"));
    }
    if !is_safe_child_name(Some(new_name)) {
        return Ok(response::fail("名称不能包含路径分隔符"));
    }
    let service = state.auth()?;
    let storage = local_storage(&state, &service);
    let view = StorageView::load(&service).await?;
    let item = ensure_manage_item(&storage, &view, &item, user).await?;
    ensure_manage_path(&view, &sibling_item(&item, new_name), user)?;
    if ctx.query.bool("recursive").unwrap_or(false) {
        let sub_files = if view.supports(item.storage.as_deref()) {
            list_files_recursive(&storage, &item)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if !sub_files.is_empty()
            && let Some(message) =
                rename_children(&state, &service, &storage, &view, &sub_files, user).await?
        {
            return Ok(response::fail(&message));
        }
    }
    let renamed =
        view.supports(item.storage.as_deref()) && storage.rename(&item, OsStr::new(new_name)).await;
    Ok(response::reply(renamed, "", Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_and_child_paths() {
        let local = FileItem::with_path("/a/b/");
        assert_eq!(child_item(&local, "c").path_str(), Some("/a/b/c"));
        assert_eq!(sibling_item(&local, "c").path_str(), Some("/a/c"));
        let remote = FileItem {
            storage: Some("smb".into()),
            ..FileItem::with_path("a//b/")
        };
        assert_eq!(child_item(&remote, "c").path_str(), Some("/a/b/c"));
        assert_eq!(sibling_item(&remote, "c").path_str(), Some("/a/c"));
        let root = FileItem {
            storage: Some("smb".into()),
            ..FileItem::with_path("/")
        };
        assert_eq!(sibling_item(&root, "c").path_str(), Some("/c"));
        assert_eq!(std::path::Path::new("/x").join("y"), PathBuf::from("/x/y"));
    }
}
