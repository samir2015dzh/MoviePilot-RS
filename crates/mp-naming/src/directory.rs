//! 目录规则（Python `app/application/directory.py` 的 `DirectoryHelper` 与目标路径拼装，
//! 以及 `TransHandler.get_dest_path`/`get_dest_dir`）。
//!
//! 目录配置取系统配置 `Directories`（`TransferDirectoryConf` 列表），存储身份取 `Storages`；
//! 分类只按已有的分类引用（稳定 ID 或兼容路径）匹配，规则求值见 `mp-classify`（#43）。

use std::path::Path;
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use mp_media::text::{py_strip, truthy};
use mp_meta::identity::MUSIC_TYPE;
use mp_recognize::MediaInfo;
use mp_storage::fileitem::split_uri;
use mp_storage::instances::{StorageRecord, StorageSnapshot, is_same_storage};
use regex::Regex;
use serde_json::Value;

use crate::category::{
    CategoryResolution, CategoryResolver, append_category_path, category_path_below_media_type,
    classification_media_type,
};
use crate::pypath;

/// 本地存储引用。
const LOCAL: &str = "local";

static JINJA2_VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\{\{.*?\}\}").unwrap_or_else(|_| unreachable!()));
static WINDOWS_DRIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").unwrap_or_else(|_| unreachable!()));
static WINDOWS_DRIVE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]:").unwrap_or_else(|_| unreachable!()));

/// 本地磁盘拓扑：判断两个本地路径是否在同一磁盘（Python `DiskTopology`）。
pub trait DiskTopology: Send + Sync {
    /// 两个路径是否同盘。
    fn is_same_disk(&self, src: &str, dest: &str) -> bool;
}

/// 按设备号判断（Python `SystemUtils.is_same_disk`：两者都存在且设备号相同）。
#[derive(Debug, Clone, Copy, Default)]
pub struct DeviceTopology;

impl DiskTopology for DeviceTopology {
    fn is_same_disk(&self, src: &str, dest: &str) -> bool {
        mp_storage::system::is_same_disk(Path::new(src), Path::new(dest))
    }
}

/// 整理目录配置（Python `TransferDirectoryConf` 中与目录规则相关的字段）。
// 字段与 Python 配置一一对应，开关保持布尔值。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DirectoryConf {
    /// 名称。
    pub name: Option<String>,
    /// 优先级（缺省按 0 排序）。
    pub priority: Option<i64>,
    /// 下载目录存储。
    pub storage: Option<String>,
    /// 下载目录。
    pub download_path: Option<String>,
    /// 适用媒体类型。
    pub media_type: Option<String>,
    /// 适用媒体类别路径快照。
    pub media_category: Option<String>,
    /// 适用媒体类别稳定 ID。
    pub media_category_id: Option<String>,
    /// 下载类型子目录。
    pub download_type_folder: bool,
    /// 下载类别子目录。
    pub download_category_folder: bool,
    /// 监控方式（`downloader`/`monitor`，缺省不监控）。
    pub monitor_type: Option<String>,
    /// 整理方式。
    pub transfer_type: Option<String>,
    /// 媒体库目录。
    pub library_path: Option<String>,
    /// 媒体库目录存储。
    pub library_storage: Option<String>,
    /// 智能重命名。
    pub renaming: bool,
    /// 媒体库类型子目录。
    pub library_type_folder: bool,
    /// 媒体库类别子目录。
    pub library_category_folder: bool,
}

fn text(value: &Value, key: &str) -> Option<String> {
    match &value[key] {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn nonempty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.is_empty())
}

impl DirectoryConf {
    /// 从系统配置中的一项构造（缺省值与 Python 模型相同）。
    #[must_use]
    pub fn from_value(value: &Value) -> Self {
        let flag = |key: &str| value[key].as_bool().unwrap_or(false);
        Self {
            name: text(value, "name"),
            priority: match &value["priority"] {
                Value::Null if value.get("priority").is_none() => Some(0),
                other => other.as_i64(),
            },
            storage: text(value, "storage"),
            download_path: text(value, "download_path"),
            media_type: text(value, "media_type"),
            media_category: text(value, "media_category"),
            media_category_id: text(value, "media_category_id"),
            download_type_folder: flag("download_type_folder"),
            download_category_folder: flag("download_category_folder"),
            monitor_type: text(value, "monitor_type"),
            transfer_type: text(value, "transfer_type"),
            library_path: text(value, "library_path"),
            library_storage: text(value, "library_storage"),
            renaming: flag("renaming"),
            library_type_folder: flag("library_type_folder"),
            library_category_folder: flag("library_category_folder"),
        }
    }

    /// 解析 `Directories` 配置（非数组时为空）。
    #[must_use]
    pub fn list(value: &Value) -> Vec<Self> {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|v| v.is_object())
                    .map(Self::from_value)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn priority_key(&self) -> i64 {
        self.priority.unwrap_or(0)
    }

    /// 是否固定了分类（稳定 ID 或路径快照）。
    #[must_use]
    pub fn has_fixed_category(&self) -> bool {
        nonempty(self.media_category_id.as_ref()).is_some()
            || nonempty(self.media_category.as_ref()).is_some()
    }
}

fn media_type_value(media: &MediaInfo) -> Option<&str> {
    media
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// 下载路径的可比较形式：风格（`posix`/`windows`）与路径段（Windows 不区分大小写）；`display` 为
/// `PurePath.as_posix()`（保留原大小写），不参与比较。
#[derive(Debug, Clone)]
struct DownloadPath {
    style: &'static str,
    parts: Vec<String>,
    display: String,
}

impl PartialEq for DownloadPath {
    fn eq(&self, other: &Self) -> bool {
        self.style == other.style && self.parts == other.parts
    }
}

impl Eq for DownloadPath {}

impl DownloadPath {
    fn is_relative_to(&self, root: &Self) -> bool {
        self.style == root.style && self.parts.starts_with(&root.parts)
    }
}

fn safe_posix_path(raw: &str) -> Result<DownloadPath, &'static str> {
    if raw.is_empty() {
        return Err("保存路径不能为空");
    }
    if raw.contains('\\') {
        return Err("保存路径不能包含反斜杠");
    }
    if raw.starts_with("//") {
        return Err("保存路径不能使用 UNC 路径");
    }
    if WINDOWS_DRIVE.is_match(raw) {
        return Err("保存路径不能使用 Windows 盘符路径");
    }
    if !raw.starts_with('/') {
        return Err("保存路径必须是绝对路径");
    }
    let segments: Vec<String> = raw
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_owned)
        .collect();
    if segments.iter().any(|s| s == "..") {
        return Err("保存路径不能包含上级目录");
    }
    if segments.first().is_some_and(|s| {
        let b = s.as_bytes();
        b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    }) {
        return Err("保存路径不能使用 Windows 盘符路径");
    }
    let display = format!("/{}", segments.join("/"));
    let mut parts = vec!["/".to_owned()];
    parts.extend(segments);
    Ok(DownloadPath {
        style: "posix",
        parts,
        display,
    })
}

fn safe_windows_path(raw: &str) -> Result<DownloadPath, &'static str> {
    if raw.is_empty() {
        return Err("保存路径不能为空");
    }
    if raw.starts_with("//") || raw.starts_with("\\\\") {
        return Err("保存路径不能使用 UNC 路径");
    }
    if !WINDOWS_DRIVE.is_match(raw) {
        return Err("保存路径必须是 Windows 绝对路径");
    }
    let normalized = raw.replace('\\', "/");
    let segments: Vec<&str> = normalized[2..]
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.contains(&"..") {
        return Err("保存路径不能包含上级目录");
    }
    let display = format!("{}/{}", &normalized[..2], segments.join("/"));
    let mut parts = vec![format!("{}/", &normalized[..2]).to_lowercase()];
    parts.extend(segments.iter().map(|s| s.to_lowercase()));
    Ok(DownloadPath {
        style: "windows",
        parts,
        display,
    })
}

/// 是否带 `<storage>:` 前缀（`_has_storage_prefix`）。
fn has_storage_prefix(value: &str) -> bool {
    split_uri(value, LOCAL).1 != value
}

/// `_download_path_uri`：本地返回 `as_posix()`，其余为 `storage:path`。
fn download_path_uri(storage: &str, path: &DownloadPath) -> String {
    if storage == LOCAL {
        path.display.clone()
    } else {
        format!("{storage}:{}", path.display)
    }
}

/// `_normalize_download_path`：本地存储的盘符路径按 Windows 语义，其余按 POSIX 语义。
fn normalize_download_path(raw: &str, storage: &str) -> Result<DownloadPath, &'static str> {
    let value = py_strip(raw);
    if storage == LOCAL && WINDOWS_DRIVE_PREFIX.is_match(value) {
        return safe_windows_path(value);
    }
    safe_posix_path(value)
}

/// 目录规则助手（Python `DirectoryHelper`），持有一次请求冻结的目录、存储与分类策略。
#[derive(Clone)]
pub struct DirectoryHelper {
    dirs: Vec<DirectoryConf>,
    /// 官方版的音乐目录：不参与匹配，只用来认出落在其中的文件。
    music: Vec<DirectoryConf>,
    storages: Vec<StorageRecord>,
    references: IndexMap<String, String>,
    resolver: CategoryResolver,
    topology: Arc<dyn DiskTopology>,
}

impl std::fmt::Debug for DirectoryHelper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryHelper")
            .field("dirs", &self.dirs)
            .field("references", &self.references)
            .finish_non_exhaustive()
    }
}

impl DirectoryHelper {
    /// 用目录配置、存储配置、分类解析器与磁盘拓扑构造。
    #[must_use]
    pub fn new(
        dirs: Vec<DirectoryConf>,
        storages: Vec<StorageRecord>,
        resolver: CategoryResolver,
        topology: Arc<dyn DiskTopology>,
    ) -> Self {
        let references = StorageSnapshot::new(&storages).references();
        let (music, dirs) = dirs
            .into_iter()
            .partition(|dir| dir.media_type.as_deref() == Some(MUSIC_TYPE));
        Self {
            dirs,
            music,
            storages,
            references,
            resolver,
            topology,
        }
    }

    /// 分类解析器。
    #[must_use]
    pub fn resolver(&self) -> &CategoryResolver {
        &self.resolver
    }

    /// 文件是否落在官方版的音乐下载目录里：与其他下载目录嵌套时以最具体的为准。
    #[must_use]
    pub fn in_music_dir(&self, storage: &str, path: &str) -> bool {
        let depth = |dirs: &[DirectoryConf]| {
            dirs.iter()
                .filter(|dir| {
                    let own = nonempty(dir.storage.as_ref()).unwrap_or(LOCAL);
                    self.reference(own) == self.reference(storage)
                })
                .filter_map(|dir| nonempty(dir.download_path.as_ref()))
                .filter(|root| mp_storage::pathutil::is_relative_to(path, root))
                .map(|root| std::path::Path::new(root).components().count())
                .max()
        };
        depth(&self.music).is_some_and(|music| depth(&self.dirs).is_none_or(|own| music >= own))
    }

    /// 全部目录（配置顺序），不含音乐目录。
    #[must_use]
    pub fn dirs(&self) -> &[DirectoryConf] {
        &self.dirs
    }

    fn reference<'a>(&'a self, storage: &'a str) -> &'a str {
        self.references.get(storage).map_or(storage, String::as_str)
    }

    fn sorted(&self, pick: impl Fn(&DirectoryConf) -> bool) -> Vec<&DirectoryConf> {
        let mut out: Vec<&DirectoryConf> = self.dirs.iter().filter(|d| pick(d)).collect();
        out.sort_by_key(|d| d.priority_key());
        out
    }

    /// 有下载目录的配置（按优先级）。
    #[must_use]
    pub fn download_dirs(&self) -> Vec<&DirectoryConf> {
        self.sorted(|d| nonempty(d.download_path.as_ref()).is_some())
    }

    /// 本地存储的下载目录。
    #[must_use]
    pub fn local_download_dirs(&self) -> Vec<&DirectoryConf> {
        self.download_dirs()
            .into_iter()
            .filter(|d| d.storage.as_deref() == Some(LOCAL))
            .collect()
    }

    /// 有媒体库目录的配置（按优先级）。
    #[must_use]
    pub fn library_dirs(&self) -> Vec<&DirectoryConf> {
        self.sorted(|d| nonempty(d.library_path.as_ref()).is_some())
    }

    /// 本地存储的媒体库目录。
    #[must_use]
    pub fn local_library_dirs(&self) -> Vec<&DirectoryConf> {
        self.library_dirs()
            .into_iter()
            .filter(|d| d.library_storage.as_deref() == Some(LOCAL))
            .collect()
    }

    /// 第一个匹配媒体的下载目录。
    #[must_use]
    pub fn download_dir(&self, media: Option<&MediaInfo>) -> Option<&DirectoryConf> {
        self.download_dirs()
            .into_iter()
            .find(|d| self.media_match_rank(d, media, false).is_some())
    }

    /// 媒体生效分类解析。
    #[must_use]
    pub fn resolve_media_category(&self, media: Option<&MediaInfo>) -> CategoryResolution {
        self.resolver.resolve_media(media)
    }

    /// 目录固定分类解析。
    #[must_use]
    pub fn resolve_directory_category(
        &self,
        directory: &DirectoryConf,
        media: Option<&MediaInfo>,
    ) -> CategoryResolution {
        let snapshot = directory.media_category.clone().map(Value::String);
        let media_type =
            nonempty(directory.media_type.as_ref()).or_else(|| media.and_then(media_type_value));
        self.resolver.resolve(
            directory.media_category_id.as_deref(),
            snapshot.as_ref(),
            media_type,
        )
    }

    /// 目录应使用的分类路径：固定分类取目录分类，否则取媒体分类。
    #[must_use]
    pub fn category_path_for_directory(
        &self,
        directory: &DirectoryConf,
        media: Option<&MediaInfo>,
    ) -> Vec<String> {
        if directory.has_fixed_category() {
            self.resolve_directory_category(directory, media).path
        } else {
            self.resolve_media_category(media).path
        }
    }

    /// `media_match_rank`：0 稳定分类相同、1 兼容路径相同、2 只限定类型、3 通用目录；不匹配为 `None`。
    #[must_use]
    pub fn media_match_rank(
        &self,
        directory: &DirectoryConf,
        media: Option<&MediaInfo>,
        allow_stale_reference: bool,
    ) -> Option<u8> {
        let Some(media) = media.filter(|m| media_type_value(m).is_some()) else {
            return Some(3);
        };
        let media_type = classification_media_type(media_type_value(media));
        let directory_type = nonempty(directory.media_type.as_ref());
        if let Some(raw) = directory_type {
            // Python 在任一方无法规范化时比较 `str(枚举)` 与字符串，永不相等。
            match (classification_media_type(Some(raw)), media_type) {
                (Some(a), Some(b)) if a == b => {}
                _ => return None,
            }
        }
        if !directory.has_fixed_category() {
            return Some(if directory_type.is_some() { 2 } else { 3 });
        }
        let directory_reference = self.resolve_directory_category(directory, Some(media));
        if nonempty(directory.media_category_id.as_ref()).is_some()
            && !directory_reference.stable()
            && !allow_stale_reference
        {
            return None;
        }
        if !directory_reference.usable() {
            return None;
        }
        let media_reference = self.resolve_media_category(Some(media));
        if !media_reference.usable() {
            return None;
        }
        if (directory_reference.stable() || media_reference.stable())
            && let (Some(a), Some(b)) = (
                &directory_reference.category_id,
                &media_reference.category_id,
            )
        {
            return (a == b).then_some(0);
        }
        (directory_reference.path == media_reference.path).then_some(1)
    }

    fn is_same_source(&self, src: (&str, &str), tar: (&str, &str)) -> bool {
        if src.1 == LOCAL && tar.1 == LOCAL {
            return self.topology.is_same_disk(src.0, tar.0);
        }
        is_same_storage(&self.storages, Some(src.1), Some(tar.1))
    }

    /// `get_dir`：按源目录、存储、目标存储与目标路径筛选并按匹配等级、优先级挑选整理目录；
    /// 给出源路径时优先选同盘（或同存储）的目录。
    #[must_use]
    pub fn get_dir(
        &self,
        media: Option<&MediaInfo>,
        query: &DirQuery<'_>,
    ) -> Option<&DirectoryConf> {
        let source_id = query.storage.map(|s| self.reference(s));
        let target_id = query.target_storage.map(|s| self.reference(s));
        let storage_of =
            |value: Option<&String>| self.reference(nonempty(value).unwrap_or(LOCAL)).to_owned();
        let matching: Vec<&DirectoryConf> = self
            .dirs
            .iter()
            .filter(|d| {
                let (Some(src), Some(download)) =
                    (query.src_path, nonempty(d.download_path.as_ref()))
                else {
                    return false;
                };
                pypath::is_relative_to(src, download)
                    && source_id.is_none_or(|id| storage_of(d.storage.as_ref()) == id)
            })
            .collect();
        let candidates: Vec<&DirectoryConf> = if matching.is_empty() {
            self.dirs.iter().collect()
        } else {
            matching
        };
        let mut matched: Vec<(u8, usize, &DirectoryConf)> = Vec::new();
        for (index, d) in candidates.into_iter().enumerate() {
            if nonempty(d.monitor_type.as_ref()).is_none() && !query.include_unsorted {
                continue;
            }
            if source_id.is_some_and(|id| storage_of(d.storage.as_ref()) != id) {
                continue;
            }
            if target_id.is_some_and(|id| storage_of(d.library_storage.as_ref()) != id) {
                continue;
            }
            if let (Some(dest), Some(library)) =
                (query.dest_path, nonempty(d.library_path.as_ref()))
                && pypath::normalize(dest) != pypath::normalize(library)
            {
                continue;
            }
            if let Some(rank) = self.media_match_rank(d, media, false) {
                matched.push((rank, index, d));
            }
        }
        let best_rank = matched.iter().map(|(rank, _, _)| *rank).min()?;
        let mut best: Vec<(usize, &DirectoryConf)> = matched
            .into_iter()
            .filter(|(rank, _, _)| *rank == best_rank)
            .map(|(_, index, d)| (index, d))
            .collect();
        best.sort_by_key(|(index, d)| (d.priority_key(), *index));
        if let Some(src) = query.src_path {
            let src_storage = query.storage.unwrap_or(LOCAL);
            for (_, d) in &best {
                let Some(download) = nonempty(d.download_path.as_ref()) else {
                    continue;
                };
                let library_storage = nonempty(d.library_storage.as_ref()).unwrap_or(LOCAL);
                if self.is_same_source(
                    (src, src_storage),
                    (&pypath::normalize(download), library_storage),
                ) {
                    return Some(d);
                }
            }
        }
        best.first().map(|(_, d)| *d)
    }

    fn download_root(&self, directory: &DirectoryConf) -> Option<(String, DownloadPath)> {
        let download = nonempty(directory.download_path.as_ref())?;
        let (storage, raw) = split_uri(
            download,
            nonempty(directory.storage.as_ref()).unwrap_or(LOCAL),
        );
        let storage = self.reference(&storage).to_owned();
        let path = normalize_download_path(&raw, &storage).ok()?;
        Some((storage, path))
    }

    fn split_target(&self, value: &str) -> Option<(String, DownloadPath)> {
        let (storage, raw) = split_uri(py_strip(value), LOCAL);
        let storage = self.reference(&storage).to_owned();
        let path = normalize_download_path(&raw, &storage).ok()?;
        Some((storage, path))
    }

    /// `get_download_dir_by_save_path`：保存路径与下载目录完全一致时按匹配等级挑选。
    #[must_use]
    pub fn get_download_dir_by_save_path(
        &self,
        media: Option<&MediaInfo>,
        save_path: &str,
    ) -> Option<&DirectoryConf> {
        let (storage, target) = self.split_target(save_path)?;
        let mut best: Option<(u8, &DirectoryConf)> = None;
        for directory in self.download_dirs() {
            let Some((root_storage, root)) = self.download_root(directory) else {
                continue;
            };
            if storage != root_storage || target != root {
                continue;
            }
            if let Some(rank) = self.media_match_rank(directory, media, true)
                && best.is_none_or(|(current, _)| rank < current)
            {
                best = Some((rank, directory));
            }
        }
        best.map(|(_, d)| d)
    }

    /// `get_download_dir_by_task_path`：任务路径位于下载目录内时，取最深的根目录、再按匹配等级挑选。
    #[must_use]
    pub fn get_download_dir_by_task_path(
        &self,
        media: Option<&MediaInfo>,
        task_path: &str,
    ) -> Option<&DirectoryConf> {
        let (storage, target) = self.split_target(task_path)?;
        let mut best: Option<((isize, u8, usize), &DirectoryConf)> = None;
        for (index, directory) in self.download_dirs().into_iter().enumerate() {
            let Some((root_storage, root)) = self.download_root(directory) else {
                continue;
            };
            if storage != root_storage || !target.is_relative_to(&root) {
                continue;
            }
            let Some(rank) = self.media_match_rank(directory, media, true) else {
                continue;
            };
            let depth = isize::try_from(root.parts.len()).unwrap_or(isize::MAX);
            let key = (-depth, rank, index);
            if best.is_none_or(|(current, _)| key < current) {
                best = Some((key, directory));
            }
        }
        best.map(|(_, d)| d)
    }

    /// `validate_download_save_path`：校验用户传入的下载保存目录（路径优先，失败后按下载目录名称精确
    /// 匹配），返回可直接传给下载器的规范化保存目录；错误为 Python `ValueError` 的文案。
    pub fn validate_download_save_path(&self, save_path: &str) -> Result<String, String> {
        let value = py_strip(save_path);
        match self.validate_save_path_value(value) {
            Ok(uri) => Ok(uri),
            Err(path_error) => {
                if value.is_empty() {
                    return Err(path_error);
                }
                if let Some(uri) = self.download_dir_alias(value) {
                    return Ok(uri);
                }
                if value.contains('/')
                    || WINDOWS_DRIVE_PREFIX.is_match(value)
                    || has_storage_prefix(value)
                {
                    return Err(path_error);
                }
                Err(format!("未找到名为「{value}」的下载目录"))
            }
        }
    }

    /// `_resolve_download_dir_alias`：按目录名称匹配，重名取优先级靠前的首个有效目录。
    fn download_dir_alias(&self, value: &str) -> Option<String> {
        self.download_dirs()
            .into_iter()
            .filter(|d| py_strip(d.name.as_deref().unwrap_or_default()) == value)
            .find_map(|d| self.download_root(d))
            .map(|(storage, root)| download_path_uri(&storage, &root))
    }

    /// `_validate_download_save_path_value`。
    fn validate_save_path_value(&self, value: &str) -> Result<String, String> {
        let prefixed = has_storage_prefix(value);
        let (storage, raw) = split_uri(value, LOCAL);
        let storage = self.reference(&storage).to_owned();
        let target = normalize_download_path(&raw, &storage).map_err(str::to_owned)?;
        let roots: Vec<(String, DownloadPath)> = self
            .download_dirs()
            .into_iter()
            .filter_map(|d| self.download_root(d))
            .collect();
        if roots
            .iter()
            .any(|(root_storage, root)| *root_storage == storage && target.is_relative_to(root))
        {
            return Ok(download_path_uri(&storage, &target));
        }
        if !prefixed && storage == LOCAL && target.style == "posix" {
            let mut matching: Vec<&str> = Vec::new();
            for (root_storage, root) in &roots {
                if root_storage != LOCAL
                    && target.is_relative_to(root)
                    && !matching.contains(&root_storage.as_str())
                {
                    matching.push(root_storage);
                }
            }
            match matching.as_slice() {
                [only] => return Ok(download_path_uri(only, &target)),
                [] => {}
                _ => return Err("保存路径匹配多个存储，请选择明确的存储目录".to_owned()),
            }
        }
        Err("保存路径不在允许的下载目录范围内".to_owned())
    }
}

/// [`DirectoryHelper::get_dir`] 的筛选条件。
#[derive(Debug, Clone, Copy, Default)]
pub struct DirQuery<'a> {
    /// 是否包含不监控的目录。
    pub include_unsorted: bool,
    /// 源存储。
    pub storage: Option<&'a str>,
    /// 源路径。
    pub src_path: Option<&'a str>,
    /// 目标存储。
    pub target_storage: Option<&'a str>,
    /// 目标媒体库路径。
    pub dest_path: Option<&'a str>,
}

/// `get_media_root_path`：按重命名格式找出媒体根目录（最后一个含 `title` 且不含 `season` 变量的
/// 目录层级）；格式为空或路径层级不够时为 `None`。
#[must_use]
pub fn get_media_root_path(rename_format: &str, rename_path: &str) -> Option<String> {
    if rename_format.is_empty() {
        return None;
    }
    let levels: Vec<&str> = rename_format.split('/').collect();
    let mut level = levels.len() - 1;
    for (index, name) in levels.iter().rev().enumerate().skip(1) {
        let matches: Vec<&str> = JINJA2_VAR.find_iter(name).map(|m| m.as_str()).collect();
        if matches.is_empty() {
            continue;
        }
        if matches.iter().any(|m| m.contains("title"))
            && !matches.iter().any(|m| m.contains("season"))
        {
            level = index;
            break;
        }
    }
    let parents = pypath::parents(rename_path);
    if level > parents.len() {
        return None;
    }
    parents.get(level.max(1) - 1).cloned()
}

fn type_folder_of(media: &MediaInfo) -> &str {
    media_type_value(media).unwrap_or("未知")
}

impl DirectoryHelper {
    /// `build_media_library_path`：媒体库目录加类型、分类子目录；媒体库目录为空时报错。
    pub fn build_media_library_path(
        &self,
        directory: &DirectoryConf,
        media: &MediaInfo,
        need_type_folder: Option<bool>,
        need_category_folder: Option<bool>,
    ) -> Result<String, String> {
        let Some(library) = nonempty(directory.library_path.as_ref()) else {
            return Err("媒体库目录路径为空".into());
        };
        let need_type = need_type_folder.unwrap_or(directory.library_type_folder);
        let need_category = need_category_folder.unwrap_or(directory.library_category_folder);
        let library = pypath::normalize(library);
        let directory_type = nonempty(directory.media_type.as_ref());
        let mut library_dir = match (directory_type, need_type, media_type_value(media)) {
            (None, true, Some(media_type)) => pypath::join(&library, media_type),
            (Some(raw), true, _) => pypath::join(
                &library,
                classification_media_type(Some(raw)).unwrap_or(raw),
            ),
            _ => library,
        };
        if need_category {
            let mut category = self.category_path_for_directory(directory, Some(media));
            if !category.is_empty() {
                category = category_path_below_media_type(
                    &category,
                    directory_type.or_else(|| media_type_value(media)),
                    need_type,
                )?;
            }
            if !category.is_empty() {
                library_dir = append_category_path(&library_dir, &category)?;
            }
        }
        Ok(library_dir)
    }

    /// `build_media_download_path`：下载目录加类型、分类子目录（目录固定分类时不加分类）。
    pub fn build_media_download_path(
        &self,
        root: &str,
        directory: &DirectoryConf,
        media: &MediaInfo,
    ) -> Result<String, String> {
        let mut path = pypath::normalize(root);
        let type_folder =
            nonempty(directory.media_type.as_ref()).is_none() && directory.download_type_folder;
        if type_folder {
            path = pypath::join(&path, type_folder_of(media));
        }
        if directory.has_fixed_category() || !directory.download_category_folder {
            return Ok(path);
        }
        let category = self.resolve_media_category(Some(media)).path;
        if category.is_empty() {
            return Ok(path);
        }
        let category =
            category_path_below_media_type(&category, media_type_value(media), type_folder)?;
        if category.is_empty() {
            return Ok(path);
        }
        append_category_path(&path, &category)
    }

    /// `TransHandler.get_dest_path`：目标路径加类型、分类子目录。
    pub fn get_dest_path(
        &self,
        media: &MediaInfo,
        target_path: &str,
        need_type_folder: bool,
        need_category_folder: bool,
    ) -> Result<String, String> {
        let mut path = pypath::normalize(target_path);
        if need_type_folder && let Some(media_type) = media_type_value(media) {
            path = pypath::join(&path, media_type);
        }
        if need_category_folder {
            let mut category = self.resolve_media_category(Some(media)).path;
            if !category.is_empty() {
                category = category_path_below_media_type(
                    &category,
                    media_type_value(media),
                    need_type_folder,
                )?;
            }
            if !category.is_empty() {
                path = append_category_path(&path, &category)?;
            }
        }
        Ok(path)
    }
}

/// 媒体信息的类型字段是否为真值（供调用方判断 `media.type`）。
#[must_use]
pub fn has_media_type(media: &MediaInfo) -> bool {
    truthy(media.get("type"))
}

#[cfg(test)]
mod music_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn music_directories_are_recognised_but_never_matched() {
        let dirs = DirectoryConf::list(&json!([
            {"name": "音乐", "download_path": "/dl/music", "library_path": "/m/music", "media_type": "音乐"},
            {"name": "混合", "download_path": "/dl", "library_path": "/m"},
            {"name": "演唱会", "download_path": "/dl/music/live", "library_path": "/m", "media_type": "电影"},
        ]));
        let helper = DirectoryHelper::new(
            dirs,
            Vec::new(),
            CategoryResolver::default(),
            Arc::new(DeviceTopology),
        );
        assert_eq!(helper.download_dirs().len(), 2);
        assert_eq!(helper.library_dirs().len(), 2);
        assert!(helper.in_music_dir("local", "/dl/music/a.flac"));
        assert!(!helper.in_music_dir("local", "/dl/a.mkv"));
        assert!(!helper.in_music_dir("local", "/dl/music/live/a.mkv"));
        assert!(!helper.in_music_dir("other", "/dl/music/a.flac"));
    }
}
