//! 宿主整理规划（Python `TransferChain` 的 `__build_planning_input`、`__plan_host_transfer`、
//! `__persist_transfer_checkpoint`、`_plan_checkpoint_and_execute` 的规划段，
//! `FileManagerModule.plan_transfer` 与 `TransHandler.plan_transfer`，以及
//! `build_planning_rejection_checkpoint`、`restore_planned_task`）。
//!
//! 规划只读：解析目录配置与目标路径、按命名模板计算最终目标、只读列举源目录冻结叶子操作，
//! 不创建目录也不写文件。确定性的业务拒绝（未匹配媒体库目录、缺少集号）冻结为零步骤拒绝计划，
//! 与正常计划一样提交检查点并在执行阶段（#47）走统一终态结算。

use std::future::Future;
use std::pin::Pin;

use mp_meta::MediaType;
use mp_naming::{DirectoryHelper, Namer, TargetError, TargetRequest, pypath};
use mp_recognize::MediaInfo;
use mp_storage::fileitem::{FileItem, LOCAL};
use mp_storage::local::LocalStorage;
use serde_json::Value;

use crate::classification::{ClassificationSnapshot, apply_snapshot, effective_snapshot};
use crate::codec::JsonMap;
use crate::error::{TransferError, TransferResult};
use crate::lease::TransferLeases;
use crate::model::{TransferPlanCheckpoint, TransferPlanItem, TransferPlanningInput};
use crate::snapshot::{
    MEDIAINFO_KIND, directory_conf, directory_dump, episode_dump, episodes_dump,
    fileitem_from_payload, fileitem_payload, media_jsonable, media_to_dict, meta_jsonable,
    meta_kind_name, meta_to_dict, restore_media, restore_meta,
};
use crate::task::TransferTask;

/// 目录无叶子文件时的跳过原因。
pub const EMPTY_DIRECTORY_SKIP: &str = "源目录中没有可整理文件";

/// 列举结果的异步返回值。
pub type ListFuture<'a> = Pin<Box<dyn Future<Output = TransferResult<Vec<FileItem>>> + Send + 'a>>;

/// 规划阶段对源存储的只读访问（`StorageBase.list`）。
pub trait SourceLister: Send + Sync {
    /// 列举直接子项（目录在前）；路径不存在时为空。
    fn list<'a>(&'a self, item: &'a FileItem) -> ListFuture<'a>;
}

impl SourceLister for LocalStorage {
    fn list<'a>(&'a self, item: &'a FileItem) -> ListFuture<'a> {
        Box::pin(async move {
            LocalStorage::list(self, item)
                .await
                .map_err(|error| TransferError::runtime(error.to_string()))
        })
    }
}

/// 按存储类型选择源存储（Python `FileManagerModule.__get_storage_oper`）。
pub trait SourceStorages: Send + Sync {
    /// 支持的存储返回列举接口；不支持时为 `None`。
    fn source(&self, storage: &str) -> Option<&dyn SourceLister>;
}

/// 只接入本地存储的源存储选择。
#[derive(Debug, Clone)]
pub struct LocalSources(pub LocalStorage);

impl SourceStorages for LocalSources {
    fn source(&self, storage: &str) -> Option<&dyn SourceLister> {
        (storage == LOCAL).then_some(&self.0 as &dyn SourceLister)
    }
}

/// 规划依赖：命名、目录规则与源存储。
#[derive(Clone, Copy)]
pub struct PlanningContext<'a> {
    /// 命名入口（配置、分类解析器与命名钩子）。
    pub namer: Namer<'a>,
    /// 目录规则（媒体库路径、类型与分类子目录）。
    pub directories: &'a DirectoryHelper,
    /// 源存储选择。
    pub sources: &'a dyn SourceStorages,
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

fn map_text(map: &JsonMap, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn map_bool(map: &JsonMap, key: &str) -> bool {
    map.get(key).and_then(Value::as_bool).unwrap_or_default()
}

/// Python `f"{value}"`：`None` 写作 `None`。
fn py_text(value: Option<&str>) -> String {
    value.map_or_else(|| "None".to_owned(), str::to_owned)
}

/// `__build_planning_input`：冻结准入时已知的请求参数，供 accepted 任务跨重启重新规划。
///
/// # Errors
///
/// 目录配置、剧集或文件项快照字段类型无效时返回 [`TransferError::Invalid`]。
pub fn build_planning_input(
    task: &TransferTask,
    cleanup_dest_fileitem: Option<&FileItem>,
) -> TransferResult<TransferPlanningInput> {
    let directory = task
        .target_directory
        .as_ref()
        .map(directory_dump)
        .transpose()?;
    let need_scrape = match (&directory, task.scrape) {
        (Some(directory), None) => map_bool(directory, "scraping"),
        (_, scrape) => scrape.unwrap_or(false),
    };
    let mut options = JsonMap::new();
    let flag = |value: Option<bool>| value.map_or(Value::Null, Value::Bool);
    let text = |value: Option<&String>| value.map_or(Value::Null, |v| Value::String(v.clone()));
    options.insert("scrape".into(), flag(task.scrape));
    options.insert("library_type_folder".into(), flag(task.library_type_folder));
    options.insert(
        "library_category_folder".into(),
        flag(task.library_category_folder),
    );
    options.insert("manual".into(), flag(task.manual));
    options.insert("background".into(), flag(task.background));
    options.insert("username".into(), text(task.username.as_ref()));
    options.insert("downloader".into(), text(task.downloader.as_ref()));
    options.insert("download_hash".into(), text(task.download_hash.as_ref()));
    options.insert(
        "cleanup_dest_fileitem".into(),
        cleanup_dest_fileitem
            .map(fileitem_payload)
            .transpose()?
            .map_or(Value::Null, Value::Object),
    );
    options.insert(
        "_meta_kind".into(),
        task.meta.as_ref().map_or(Value::Null, |meta| {
            Value::String(meta_kind_name(meta).into())
        }),
    );
    options.insert(
        "_mediainfo_kind".into(),
        task.mediainfo
            .as_ref()
            .map_or(Value::Null, |_| Value::String(MEDIAINFO_KIND.into())),
    );
    if let Some(snapshot) = task.storage_snapshot()
        && snapshot.has_remote_instances()
    {
        options.insert("_storage_identity".into(), snapshot.to_payload());
    }
    let mut input = TransferPlanningInput::new(fileitem_payload(&task.fileitem)?);
    input.meta = task.meta.as_ref().map(meta_jsonable);
    input.mediainfo = task.mediainfo.as_ref().map(media_jsonable);
    input.target_storage.clone_from(&task.target_storage);
    input.target_path = task.target_path.as_deref().map(pypath::normalize);
    input
        .requested_transfer_type
        .clone_from(&task.transfer_type);
    input.media_source.clone_from(&task.media_source);
    input.media_id.clone_from(&task.media_id);
    input.media_type = task.mtype.map(|kind| kind.as_str().to_owned());
    input.need_scrape = need_scrape;
    input.need_rename = directory
        .as_ref()
        .is_none_or(|directory| map_bool(directory, "renaming"));
    input.need_notify = directory
        .as_ref()
        .is_some_and(|directory| map_bool(directory, "notify"));
    input.overwrite_mode = directory
        .as_ref()
        .and_then(|directory| map_text(directory, "overwrite_mode"));
    input.episodes_info = task
        .episodes_info
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(episode_dump)
        .collect::<TransferResult<_>>()?;
    input.target_directory = directory;
    input.preview = task.is_preview();
    input.options = options;
    input.validate()?;
    Ok(input)
}

/// `build_planning_rejection_checkpoint`：把确定性的宿主规划错误冻结为可重放的零步骤失败计划。
///
/// # Errors
///
/// 源文件缺少存储或路径时返回 [`TransferError::PlanningState`]。
pub fn rejection_checkpoint(
    task: &TransferTask,
    error: &str,
    planning_input: &TransferPlanningInput,
    classification: ClassificationSnapshot,
) -> TransferResult<TransferPlanCheckpoint> {
    let (Some(source_path), Some(source_storage)) = (
        task.fileitem.path_str().filter(|path| !path.is_empty()),
        nonempty(task.fileitem.storage.as_deref()),
    ) else {
        return Err(TransferError::planning_state(
            "整理拒绝计划缺少源文件存储或路径",
        ));
    };
    let kind = |key: &str| {
        planning_input
            .options
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut checkpoint = TransferPlanCheckpoint::new(planning_input.clone());
    checkpoint.target_storage = Some(source_storage.to_owned());
    checkpoint.root_target_path = Some(source_path.to_owned());
    checkpoint.final_target_path = Some(source_path.to_owned());
    checkpoint.resolved_transfer_type = Some(
        nonempty(task.transfer_type.as_deref())
            .or_else(|| nonempty(planning_input.requested_transfer_type.as_deref()))
            .unwrap_or("copy")
            .to_owned(),
    );
    checkpoint.classification_snapshot = classification;
    checkpoint.resolved_meta.clone_from(&planning_input.meta);
    checkpoint.resolved_meta_kind = kind("_meta_kind");
    checkpoint
        .resolved_mediainfo
        .clone_from(&planning_input.mediainfo);
    checkpoint.resolved_mediainfo_kind = kind("_mediainfo_kind");
    checkpoint
        .resolved_episodes_info
        .clone_from(&planning_input.episodes_info);
    checkpoint.need_notify = planning_input.need_notify;
    checkpoint
        .overwrite_mode
        .clone_from(&planning_input.overwrite_mode);
    checkpoint.rejection_error = Some(error.to_owned());
    checkpoint.validate()?;
    Ok(checkpoint)
}

/// `__plan_host_transfer`：生成纯宿主计划（附有效分类快照）；业务拒绝冻结为拒绝计划。
///
/// # Errors
///
/// 参数、目标路径、整理方式或存储配置无效时返回与 Python 相同的错误。
pub async fn plan_host_transfer(
    context: &PlanningContext<'_>,
    task: &TransferTask,
    planning_input: &TransferPlanningInput,
) -> TransferResult<TransferPlanCheckpoint> {
    let classification = effective_snapshot(task.mediainfo.as_ref());
    match module_plan(context, task, planning_input).await {
        Ok(mut checkpoint) => {
            checkpoint.classification_snapshot = classification;
            checkpoint.validate()?;
            Ok(checkpoint)
        }
        Err(TransferError::Rejected(error)) => {
            rejection_checkpoint(task, &error, planning_input, classification)
        }
        Err(error) => Err(error),
    }
}

/// 已解析的执行参数（`FileManagerModule.plan_transfer` 的前半段）。
struct ResolvedTarget {
    target_storage: String,
    target_path: String,
    transfer_type: String,
    need_scrape: bool,
    need_rename: bool,
    need_notify: bool,
    overwrite_mode: Option<String>,
}

async fn is_local_file(path: &str) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}

async fn local_exists(path: &str) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

/// `FileManagerModule.plan_transfer` 与 `TransHandler.plan_transfer`。
#[allow(clippy::too_many_lines)]
async fn module_plan(
    context: &PlanningContext<'_>,
    task: &TransferTask,
    planning_input: &TransferPlanningInput,
) -> TransferResult<TransferPlanCheckpoint> {
    let (Some(meta), Some(media)) = (task.meta.as_ref(), task.mediainfo.as_ref()) else {
        return Err(TransferError::runtime(
            "整理规划缺少已识别的元数据或媒体信息",
        ));
    };
    let fileitem = &task.fileitem;
    let source_path = fileitem.path_str().filter(|path| !path.is_empty());
    if fileitem.storage.as_deref() == Some(LOCAL)
        && !match source_path {
            Some(path) => local_exists(path).await,
            None => false,
        }
    {
        return Err(TransferError::invalid(format!(
            "{} 不存在",
            fileitem.path.as_ref().map_or_else(
                || "None".to_owned(),
                |path| path.to_string_lossy().into_owned()
            )
        )));
    }
    let directory = task
        .target_directory
        .as_ref()
        .map(directory_dump)
        .transpose()?;
    let resolved = resolve_target(context, task, media, directory.as_ref()).await?;
    let source_storage = nonempty(fileitem.storage.as_deref()).unwrap_or(LOCAL);
    let Some(source) = context.sources.source(source_storage) else {
        return Err(TransferError::invalid(format!(
            "不支持的存储类型：{source_storage}"
        )));
    };
    let target_storage = if resolved.target_storage.is_empty() {
        source_storage.to_owned()
    } else {
        resolved.target_storage.clone()
    };
    let frozen = fileitem_from_payload(&planning_input.source_fileitem)?;
    let episodes: Vec<Value> = task
        .episodes_info
        .as_deref()
        .unwrap_or_default()
        .iter()
        .cloned()
        .map(Value::Object)
        .collect();
    let plan = context
        .namer
        .plan_target(
            meta,
            media,
            TargetRequest {
                fileitem: &frozen,
                target_path: &resolved.target_path,
                need_rename: resolved.need_rename,
                need_notify: resolved.need_notify,
                episodes: task.episodes_info.as_ref().map(|_| episodes.as_slice()),
            },
        )
        .map_err(|error| match error {
            TargetError::Rejected(message) => TransferError::Rejected(message),
            TargetError::Rename(error) => TransferError::invalid(error.to_string()),
        })?;
    if directory.is_none() && plan.skip_reason.is_none() {
        let requested = task.target_path.as_deref().unwrap_or_default();
        let (root, target) = (&plan.root_target_path, &plan.final_target_path);
        reject_repeated_levels(requested, root, target, frozen.is_dir())?;
    }
    let preview = task.is_preview();
    let (items, skip_reason) = if frozen.is_dir() {
        let items = if preview {
            Vec::new()
        } else {
            plan_directory_items(source, &frozen, &target_storage, &plan.final_target_path).await?
        };
        let skip = (!preview && items.is_empty()).then(|| EMPTY_DIRECTORY_SKIP.to_owned());
        (items, skip)
    } else if plan.skip_reason.is_some() {
        (Vec::new(), plan.skip_reason.clone())
    } else {
        let item = TransferPlanItem {
            sequence: 0,
            source_fileitem: fileitem_payload(&frozen)?,
            target_storage: target_storage.clone(),
            target_path: plan.final_target_path.clone(),
            action: "transfer".into(),
        };
        (vec![item], None)
    };
    let mut checkpoint = TransferPlanCheckpoint::new(planning_input.clone());
    checkpoint.target_storage = Some(target_storage);
    checkpoint.root_target_path = Some(plan.root_target_path.clone());
    checkpoint.final_target_path = Some(plan.final_target_path.clone());
    checkpoint.resolved_transfer_type = Some(resolved.transfer_type);
    checkpoint.items = items;
    checkpoint.resolved_meta = Some(meta_to_dict(&plan.meta));
    checkpoint.resolved_meta_kind = Some(meta_kind_name(&plan.meta).to_owned());
    checkpoint.resolved_mediainfo = Some(media_to_dict(media));
    checkpoint.resolved_mediainfo_kind = Some(MEDIAINFO_KIND.to_owned());
    checkpoint.resolved_episodes_info =
        episodes_dump(task.episodes_info.as_deref().unwrap_or_default())?;
    checkpoint.need_scrape = resolved.need_scrape;
    checkpoint.need_rename = resolved.need_rename;
    checkpoint.need_notify = plan.need_notify;
    checkpoint.overwrite_mode = resolved.overwrite_mode;
    checkpoint.preview = preview;
    checkpoint.skip_reason = skip_reason;
    Ok(checkpoint)
}

/// 显式指定的目标路径末尾已经是命名模板要建的那几层目录时拒绝，否则会再套一层剧名和季（官方 1d14d7f17）。
fn reject_repeated_levels(
    requested: &str,
    root: &str,
    target: &str,
    source_is_directory: bool,
) -> TransferResult<()> {
    let segments = |path: &str| -> Vec<String> {
        let parts = path.split('/').filter(|part| !part.is_empty());
        parts.map(str::to_owned).collect()
    };
    let (requested_parts, root) = (segments(requested), segments(root));
    let target = segments(target);
    let Some(rendered) = target.strip_prefix(root.as_slice()) else {
        return Ok(());
    };
    let levels = rendered.len() - usize::from(!source_is_directory && !rendered.is_empty());
    let repeated = (1..=levels.min(requested_parts.len()))
        .any(|depth| requested_parts[requested_parts.len() - depth..] == rendered[..depth]);
    if repeated {
        return Err(TransferError::Rejected(format!(
            "目标路径已包含重命名模板的目录层级：{requested}；请指定媒体库根目录，或将目标路径设为自动匹配后重新整理"
        )));
    }
    Ok(())
}

/// 目录配置优先于显式目标路径；两者都没有时业务拒绝。
#[allow(clippy::too_many_lines)]
async fn resolve_target(
    context: &PlanningContext<'_>,
    task: &TransferTask,
    media: &MediaInfo,
    directory: Option<&JsonMap>,
) -> TransferResult<ResolvedTarget> {
    let fileitem = &task.fileitem;
    let explicit_path = nonempty(task.target_path.as_deref());
    let probe_storage = nonempty(task.target_storage.as_deref())
        .map(str::to_owned)
        .or_else(|| {
            directory
                .and_then(|directory| map_text(directory, "library_storage"))
                .filter(|storage| !storage.is_empty())
        })
        .or_else(|| nonempty(fileitem.storage.as_deref()).map(str::to_owned))
        .unwrap_or_else(|| LOCAL.to_owned());
    if let Some(path) = explicit_path
        && probe_storage == LOCAL
        && is_local_file(path).await
    {
        return Err(TransferError::invalid(format!(
            "{} 不是有效目录",
            pypath::normalize(path)
        )));
    }
    let mut transfer_type = nonempty(task.transfer_type.as_deref()).map(str::to_owned);
    let mut target_storage = nonempty(task.target_storage.as_deref()).map(str::to_owned);
    let resolved = if let Some(directory) = directory {
        if map_text(directory, "library_path").is_none_or(|path| path.is_empty()) {
            tracing::error!(
                "目标媒体库目录未设置，无法整理文件，源路径：{}",
                py_text(fileitem.path_str())
            );
            return Err(TransferError::invalid("目标媒体库目录未设置"));
        }
        if transfer_type.is_none() {
            transfer_type = map_text(directory, "transfer_type").filter(|t| !t.is_empty());
        }
        if target_storage.is_none() {
            target_storage = map_text(directory, "library_storage").filter(|s| !s.is_empty());
        }
        let target_path = context
            .directories
            .build_media_library_path(
                &directory_conf(directory),
                media,
                task.library_type_folder,
                task.library_category_folder,
            )
            .map_err(TransferError::Invalid)?;
        ResolvedTarget {
            target_storage: String::new(),
            target_path,
            transfer_type: String::new(),
            need_scrape: task
                .scrape
                .unwrap_or_else(|| map_bool(directory, "scraping")),
            need_rename: map_bool(directory, "renaming"),
            need_notify: map_bool(directory, "notify"),
            overwrite_mode: map_text(directory, "overwrite_mode"),
        }
    } else if let Some(path) = explicit_path {
        let target_path = context
            .directories
            .get_dest_path(
                media,
                path,
                task.library_type_folder.unwrap_or(false),
                task.library_category_folder.unwrap_or(false),
            )
            .map_err(TransferError::Invalid)?;
        tracing::warn!(
            "未匹配到媒体库目录配置，使用调用方显式指定的目标路径：【{}】{}，计算后的目标路径：{}，\
             源路径：【{}】{}；如需使用存储目录配置的媒体库路径，请将目标路径设为自动匹配",
            target_storage
                .as_deref()
                .or_else(|| nonempty(fileitem.storage.as_deref()))
                .unwrap_or(LOCAL),
            pypath::normalize(path),
            target_path,
            nonempty(fileitem.storage.as_deref()).unwrap_or(LOCAL),
            py_text(fileitem.path_str())
        );
        ResolvedTarget {
            target_storage: String::new(),
            target_path,
            transfer_type: String::new(),
            need_scrape: task.scrape.unwrap_or(false),
            need_rename: true,
            need_notify: false,
            overwrite_mode: Some("never".into()),
        }
    } else {
        tracing::error!(
            "{} {} 未找到有效的媒体库目录，无法整理文件，源路径：{}",
            media.media_type().map_or("未知类型", MediaType::as_str),
            media.title_year(),
            py_text(fileitem.path_str())
        );
        return Err(TransferError::Rejected("未找到有效的媒体库目录".into()));
    };
    let Some(transfer_type) = transfer_type else {
        let name = match directory {
            Some(directory) => match directory.get("name") {
                Some(Value::String(name)) => name.clone(),
                _ => "None".to_owned(),
            },
            None => "目标目录".to_owned(),
        };
        tracing::error!("{name} 未设置整理方式");
        return Err(TransferError::invalid(format!("{name} 未设置整理方式")));
    };
    Ok(ResolvedTarget {
        target_storage: target_storage.unwrap_or_default(),
        transfer_type,
        ..resolved
    })
}

/// `__plan_directory_items`：只读深度优先遍历源目录，冻结叶子文件的执行顺序（不冻结空目录）。
async fn plan_directory_items(
    source: &dyn SourceLister,
    root: &FileItem,
    target_storage: &str,
    target_path: &str,
) -> TransferResult<Vec<TransferPlanItem>> {
    let mut items = Vec::new();
    let mut stack: Vec<(Vec<FileItem>, usize, String)> =
        vec![(source.list(root).await?, 0, target_path.to_owned())];
    while let Some((entries, index, destination_dir)) = stack.last_mut() {
        let Some(entry) = entries.get(*index).cloned() else {
            stack.pop();
            continue;
        };
        *index += 1;
        let destination_dir = destination_dir.clone();
        let (Some(_), Some(name)) = (
            entry.path_str().filter(|path| !path.is_empty()),
            entry
                .name
                .as_ref()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty()),
        ) else {
            return Err(TransferError::invalid("源文件项缺少路径或名称"));
        };
        let destination = pypath::join(&destination_dir, &name);
        if entry.is_dir() {
            let children = source.list(&entry).await?;
            stack.push((children, 0, destination));
            continue;
        }
        items.push(TransferPlanItem {
            sequence: i64::try_from(items.len()).unwrap_or(i64::MAX),
            source_fileitem: fileitem_payload(&entry)?,
            target_storage: target_storage.to_owned(),
            target_path: destination,
            action: "transfer".into(),
        });
    }
    Ok(items)
}

/// `restore_planned_task`：用冻结检查点覆盖易受配置和在线识别变化影响的任务字段。
///
/// # Errors
///
/// 检查点缺失或缺少必需的已解析快照时返回 [`TransferError::PlanningState`]。
pub fn restore_planned_task(task: &mut TransferTask) -> TransferResult<()> {
    let Some(checkpoint) = task.plan_checkpoint().cloned() else {
        return Err(TransferError::planning_state(
            "planned 任务缺少整理计划检查点",
        ));
    };
    if let Some(invocation) = &checkpoint.provider_invocation {
        task.fileitem = fileitem_from_payload(&invocation.fileitem)?;
        task.meta = Some(restore_meta(
            invocation.meta.as_ref(),
            invocation
                .meta_kind
                .as_ref()
                .map(|kind| Value::String(kind.clone()))
                .as_ref(),
        )?);
        let media = restore_media(invocation.mediainfo.as_ref())?;
        task.mediainfo = Some(apply_snapshot(&media, &checkpoint.classification_snapshot));
        task.target_directory = invocation
            .target_directory
            .as_ref()
            .filter(|directory| !directory.is_empty())
            .map(directory_dump)
            .transpose()?;
        task.target_storage.clone_from(&invocation.target_storage);
        task.target_path = invocation
            .target_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .map(pypath::normalize);
        task.transfer_type.clone_from(&invocation.transfer_type);
        task.scrape = invocation.scrape;
        task.library_type_folder = invocation.library_type_folder;
        task.library_category_folder = invocation.library_category_folder;
        task.episodes_info = Some(episodes_dump(&invocation.episodes_info)?);
        task.mark_planning_context_restored();
        return Ok(());
    }
    let rejected = checkpoint.rejection_error.is_some();
    match checkpoint
        .resolved_meta
        .as_ref()
        .filter(|meta| !meta.is_empty())
    {
        Some(meta) => {
            let kind = checkpoint
                .resolved_meta_kind
                .as_ref()
                .map(|kind| Value::String(kind.clone()));
            task.meta = Some(restore_meta(Some(meta), kind.as_ref())?);
        }
        None if task.meta.is_none() && !rejected => {
            return Err(TransferError::planning_state(
                "整理计划检查点缺少已解析元数据",
            ));
        }
        None => {}
    }
    match checkpoint
        .resolved_mediainfo
        .as_ref()
        .filter(|media| !media.is_empty())
    {
        Some(media) => {
            let media = restore_media(Some(media))?;
            task.mediainfo = Some(apply_snapshot(&media, &checkpoint.classification_snapshot));
        }
        None if task.mediainfo.is_none() && !rejected => {
            return Err(TransferError::planning_state(
                "整理计划检查点缺少已识别媒体信息",
            ));
        }
        None => {}
    }
    task.episodes_info = Some(episodes_dump(&checkpoint.resolved_episodes_info)?);
    task.target_storage.clone_from(&checkpoint.target_storage);
    task.target_path = checkpoint
        .root_target_path
        .as_deref()
        .map(pypath::normalize);
    task.transfer_type
        .clone_from(&checkpoint.resolved_transfer_type);
    task.scrape = Some(checkpoint.need_scrape);
    task.mark_planning_context_restored();
    Ok(())
}

/// 宿主规划的编排：租约、检查点提交与失败记录（`_plan_checkpoint_and_execute` 的规划段）。
#[derive(Clone, Copy)]
pub struct TransferPlanner<'a> {
    /// 本进程租约。
    pub leases: &'a TransferLeases,
    /// 规划依赖。
    pub context: PlanningContext<'a>,
}

impl TransferPlanner<'_> {
    /// 冻结规划输入、取得租约、生成并提交检查点，再以冻结检查点恢复任务字段。
    ///
    /// 结束状态即“已规划、已提交检查点、持有租约、可执行”的任务（预览任务不登记也不提交）；
    /// 提交前的失败以当前令牌记入 `last_error`，任务保持原状态供恢复重新规划。
    ///
    /// # Errors
    ///
    /// 租约丢失、准入冲突、规划或提交失败时返回对应错误。
    pub async fn plan_and_checkpoint(
        &self,
        task: &mut TransferTask,
    ) -> TransferResult<TransferPlanCheckpoint> {
        let planning_input = match task.planning_input() {
            Some(input) => input.clone(),
            None => build_planning_input(task, None)?,
        };
        task.bind_planning_input(planning_input.clone())?;
        if !task.is_preview() {
            self.leases
                .claim_for_execution(task, None, |task| build_planning_input(task, None))
                .await?;
            self.leases.assert_owned(task)?;
        }
        if task.plan_checkpoint().is_none() {
            let result = async {
                let checkpoint = plan_host_transfer(&self.context, task, &planning_input).await?;
                self.persist_checkpoint(task, &planning_input, checkpoint)
                    .await
            }
            .await;
            match result {
                Ok(checkpoint) => task.bind_plan_checkpoint(checkpoint),
                Err(error) => {
                    self.record_checkpoint_failure(task, &error).await;
                    return Err(error);
                }
            }
        }
        restore_planned_task(task)?;
        self.leases.assert_owned(task)?;
        task.plan_checkpoint()
            .cloned()
            .ok_or_else(|| TransferError::planning_state("planned 任务缺少整理计划检查点"))
    }

    /// `__checkpoint_planning_rejection` 的规划段：把调用方已确定的拒绝冻结为零步骤计划并提交。
    ///
    /// # Errors
    ///
    /// 同 [`Self::plan_and_checkpoint`]。
    pub async fn checkpoint_rejection(
        &self,
        task: &mut TransferTask,
        error: &str,
    ) -> TransferResult<TransferPlanCheckpoint> {
        self.leases
            .claim_for_execution(task, None, |task| build_planning_input(task, None))
            .await?;
        self.leases.assert_owned(task)?;
        let planning_input = match task.planning_input() {
            Some(input) => input.clone(),
            None => build_planning_input(task, None)?,
        };
        task.bind_planning_input(planning_input.clone())?;
        let checkpoint = rejection_checkpoint(
            task,
            error,
            &planning_input,
            effective_snapshot(task.mediainfo.as_ref()),
        )?;
        let persisted = self
            .persist_checkpoint(task, &planning_input, checkpoint)
            .await?;
        task.bind_plan_checkpoint(persisted.clone());
        restore_planned_task(task)?;
        self.leases.assert_owned(task)?;
        Ok(persisted)
    }

    /// `__persist_transfer_checkpoint`：提交检查点并只消费仓储回读的持久投影（预览直接返回）。
    async fn persist_checkpoint(
        &self,
        task: &TransferTask,
        planning_input: &TransferPlanningInput,
        checkpoint: TransferPlanCheckpoint,
    ) -> TransferResult<TransferPlanCheckpoint> {
        if task.is_preview() {
            return Ok(checkpoint);
        }
        let Some(task_id) = task.admission_task_id().filter(|id| !id.is_empty()) else {
            return Err(TransferError::runtime("整理计划提交前缺少持久任务身份"));
        };
        self.leases.assert_owned(task)?;
        let persisted = self
            .leases
            .admissions()
            .checkpoint_plan(
                task_id,
                task.lease_token().unwrap_or_default(),
                &planning_input.fingerprint(),
                &checkpoint,
            )
            .await?;
        persisted
            .checkpoint
            .ok_or_else(|| TransferError::planning_state("持久投影缺少整理检查点"))
    }

    /// `__record_checkpoint_failure`：以当前令牌记录规划失败（失败只记日志）。
    async fn record_checkpoint_failure(&self, task: &TransferTask, error: &TransferError) {
        let (Some(task_id), Some(lease_token)) = (
            task.admission_task_id().filter(|id| !id.is_empty()),
            task.lease_token().filter(|token| !token.is_empty()),
        ) else {
            return;
        };
        if task.is_preview() {
            return;
        }
        if let Err(record_error) = self
            .leases
            .admissions()
            .record_planning_failure(task_id, lease_token, &error.to_string())
            .await
        {
            tracing::error!("记录整理规划失败原因出错：{record_error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_targets_must_not_repeat_the_template() {
        let season = "剧 (2024)/Season 1";
        for (requested, root, file, directory, allowed) in [
            ("/media/tv", "/media/tv", "e.mkv", false, true),
            (
                "/media/剧 (2024)",
                "/media/剧 (2024)",
                "e.mkv",
                false,
                false,
            ),
            (
                "/media/剧 (2024)/Season 1/",
                "/media/剧 (2024)/Season 1",
                "e.mkv",
                false,
                false,
            ),
            // 只有末尾一段是季，前面是别的剧。
            ("/media/Season 1", "/media/Season 1", "e.mkv", false, true),
            // 本次追加的类型目录不算调用方写的。
            ("/media", "/media/电视剧", "e.mkv", false, true),
            (
                "/media/剧 (2024)",
                "/media/剧 (2024)",
                "Disc 1",
                true,
                false,
            ),
        ] {
            let target = format!("{root}/{season}/{file}");
            let found = reject_repeated_levels(requested, root, &target, directory);
            assert_eq!(found.is_ok(), allowed, "{requested}");
        }
        // 模板没有目录、文件名恰好相同时不算重复。
        let found =
            reject_repeated_levels("/media/a.mkv", "/media/a.mkv", "/media/a.mkv/a.mkv", false);
        assert!(found.is_ok());
    }
}
