//! 下载器已有任务的媒体识别、资源归类与根目录重命名（Python `app/application/download/organization.py`
//! 的 `organize_existing_source`）。
//!
//! 预览只读；确认执行时先比对预览计划（路径、内容、根目录名），再经下载器改根目录名
//! （qBittorrent `renameFolder`）与保存位置，保存位置失败时回滚根目录名。不直接动文件系统。

use std::sync::{Arc, LazyLock};

use mp_downloader::DownloaderTorrent;
use mp_downloader::qbittorrent::UpdateTorrent;
use mp_history::projection::DownloadHistorySnapshot;
use mp_meta::options::ParseOptions;
use mp_meta::parser::parse_metainfo;
use mp_meta::{MediaType, MetaInfo};
use mp_naming::DirectoryHelper;
use mp_naming::category::validate_category_path;
use mp_recognize::MediaInfo;
use regex::Regex;
use serde_json::{Map, Value};

use crate::history::{BoxFuture, DownloadHistoryLookup};
use crate::runtime::DownloaderRuntime;
use crate::validation::validate_torrent_hash;

static INVALID_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).expect("合法正则"));
static WINDOWS_DRIVE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").expect("合法正则"));

/// 整理失败：`Invalid` 对应 Python 的 `ValueError`（接口回 `success=false`），`Internal` 为读库等内部错误（500）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrganizeError {
    /// 业务校验失败。
    Invalid(String),
    /// 内部错误。
    Internal(String),
}

impl OrganizeError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

type Outcome<T> = Result<T, OrganizeError>;

/// `DownloadSourceClassificationRequest`（已通过请求模型校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifyRequest {
    /// 下载器。
    pub downloader: Option<String>,
    /// 是否实际执行。
    pub execute: bool,
    /// `recognize` 或 `manual`。
    pub mode: String,
    /// 手动目标路径。
    pub target_path: Option<String>,
    /// 指定媒体类型（`电影`/`电视剧`）。
    pub type_name: Option<String>,
    /// 媒体数据源（已规范化）。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 剧集组。
    pub episode_group: Option<String>,
    /// 手动媒体分类路径。
    pub media_category: Option<String>,
    /// 是否智能重命名根目录。
    pub smart_rename: bool,
    /// 执行前预期的当前保存路径。
    pub expected_current_path: Option<String>,
    /// 执行前预期的目标保存路径。
    pub expected_target_path: Option<String>,
    /// 执行前预期的内容路径。
    pub expected_content_path: Option<String>,
    /// 执行前预期的根目录名。
    pub expected_root_name: Option<String>,
}

impl Default for ClassifyRequest {
    fn default() -> Self {
        Self {
            downloader: None,
            execute: false,
            mode: "recognize".to_owned(),
            target_path: None,
            type_name: None,
            media_source: None,
            media_id: None,
            episode_group: None,
            media_category: None,
            smart_rename: true,
            expected_current_path: None,
            expected_target_path: None,
            expected_content_path: None,
            expected_root_name: None,
        }
    }
}

/// 识别参数（`recognize_media` 或 `recognize_by_meta`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecognizeQuery {
    /// 限定媒体类型。
    pub mtype: Option<MediaType>,
    /// 数据源。
    pub media_source: Option<String>,
    /// 原生 ID；有值时（与来源成对）按 ID 识别。
    pub media_id: Option<String>,
    /// 剧集组。
    pub episode_group: Option<String>,
}

/// 媒体识别端口（`MediaChain`）。识别出错按未识别处理并由实现写日志。
pub trait SourceRecognizer: Send + Sync {
    /// 解析标题用的识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;

    /// 来源与 ID 齐全时 `recognize_media`，否则 `recognize_by_meta(obtain_images=False)`。
    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: RecognizeQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>>;
}

/// Python `str(value or "")`。
fn py_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn nonempty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.is_empty())
}

/// Python `str.strip()`（空白字符）。
fn strip(value: &str) -> &str {
    value.trim_matches(char::is_whitespace)
}

/// `_safe_relative_name`：规范为单层安全路径名。
fn safe_relative_name(value: &str, label: &str) -> Outcome<String> {
    let text = INVALID_NAME.replace_all(strip(value), " - ");
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = joined.trim_matches(|c| c == ' ' || c == '.');
    if name.is_empty() || name == "." || name == ".." {
        return Err(OrganizeError::invalid(format!(
            "{label}为空或无法生成安全名称"
        )));
    }
    Ok(name.to_owned())
}

/// `_source_value`：去空白并 casefold。
fn source_value(value: Option<&str>) -> Option<String> {
    let text = strip(value.unwrap_or_default()).to_lowercase();
    (!text.is_empty()).then_some(text)
}

/// `PurePosixPath` / `PureWindowsPath` 的最小实现（仅绝对路径用到的部分）。
#[derive(Debug, Clone)]
struct LocalPath {
    windows: bool,
    /// 锚点：`/`、`//` 或 `D:/`（`as_posix` 形式）。
    anchor: String,
    parts: Vec<String>,
}

impl LocalPath {
    fn parse(text: &str) -> Self {
        if WINDOWS_DRIVE_PATH.is_match(text) {
            let rest = &text[2..];
            let parts = rest
                .split(['/', '\\'])
                .filter(|s| !s.is_empty() && *s != ".")
                .map(str::to_owned)
                .collect();
            return Self {
                windows: true,
                anchor: format!("{}/", &text[..2]),
                parts,
            };
        }
        let anchor = if text.starts_with("//") && !text.starts_with("///") {
            "//"
        } else if text.starts_with('/') {
            "/"
        } else {
            ""
        };
        let parts = text
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(str::to_owned)
            .collect();
        Self {
            windows: false,
            anchor: anchor.to_owned(),
            parts,
        }
    }

    fn is_absolute(&self) -> bool {
        !self.anchor.is_empty()
    }

    fn as_posix(&self) -> String {
        format!("{}{}", self.anchor, self.parts.join("/"))
    }

    /// `len(path.parts)`（锚点算一段）。
    fn part_count(&self) -> usize {
        self.parts.len() + usize::from(!self.anchor.is_empty())
    }

    fn norm(&self, text: &str) -> String {
        if self.windows {
            text.to_lowercase()
        } else {
            text.to_owned()
        }
    }

    /// `is_relative_to`：同风格、同锚点且前缀段相同（Windows 不区分大小写）。
    fn is_relative_to(&self, other: &Self) -> bool {
        self.windows == other.windows
            && self.norm(&self.anchor) == other.norm(&other.anchor)
            && self.parts.len() >= other.parts.len()
            && self
                .parts
                .iter()
                .zip(&other.parts)
                .all(|(a, b)| self.norm(a) == self.norm(b))
    }

    /// `relative_to(other).parts`（调用前已确认 `is_relative_to`）。
    fn relative_parts(&self, other: &Self) -> &[String] {
        &self.parts[other.parts.len()..]
    }

    /// `path / segment`。
    fn join(&mut self, segment: &str) {
        let separators: &[char] = if self.windows { &['/', '\\'] } else { &['/'] };
        if segment.starts_with(separators) {
            self.parts.clear();
        }
        self.parts.extend(
            segment
                .split(separators)
                .filter(|s| !s.is_empty() && *s != ".")
                .map(str::to_owned),
        );
    }
}

/// `_local_path`：解析绝对本地路径；`validate` 时先按下载目录校验（`validate_download_save_path`）。
fn local_path(value: &str, label: &str, validate: Option<&DirectoryHelper>) -> Outcome<LocalPath> {
    let mut text = strip(value).to_owned();
    if WINDOWS_DRIVE_PATH.is_match(&text) {
        text = text.replace('\\', "/");
    }
    if let Some(helper) = validate {
        text = helper
            .validate_download_save_path(&text)
            .map_err(OrganizeError::Invalid)?;
    }
    let path = LocalPath::parse(&text);
    if !path.is_absolute() || path.parts.iter().any(|p| p == "..") {
        return Err(OrganizeError::invalid(format!("{label}无效")));
    }
    Ok(path)
}

struct ResolvedMedia {
    media: MediaInfo,
    media_type: MediaType,
}

/// `_resolve_media`。
async fn resolve_media(
    request: &ClassifyRequest,
    history: &DownloadHistorySnapshot,
    torrent: &DownloaderTorrent,
    recognizer: &dyn SourceRecognizer,
) -> Outcome<ResolvedMedia> {
    let row = &history.row;
    let raw_type = nonempty(request.type_name.as_ref())
        .or(Some(row.media_type.as_str()))
        .filter(|s| !s.is_empty());
    let mtype = match raw_type {
        None => None,
        Some(text) => Some(
            MediaType::from_zh(text)
                .ok_or_else(|| OrganizeError::invalid("下载历史缺少有效媒体类型，请手动选择"))?,
        ),
    };
    let title_source = nonempty(torrent.title.as_ref())
        .or(nonempty(row.torrent_name.as_ref()))
        .unwrap_or(row.title.as_str());
    let title = strip(title_source);
    if title.is_empty() {
        return Err(OrganizeError::invalid("任务缺少可用于识别的名称"));
    }
    let options = recognizer.parse_options();
    let mut meta = parse_metainfo(title, row.torrent_description.as_deref(), None, &options);
    let history_source = row.media_source.as_deref();
    let source = nonempty(request.media_source.as_ref())
        .or(history_source.filter(|s| !s.is_empty()))
        .map(str::to_owned);
    let mut media_id = nonempty(request.media_id.as_ref()).map(str::to_owned);
    if media_id.is_none()
        && source.is_some()
        && source_value(source.as_deref()) == source_value(history_source)
    {
        media_id = row.media_id.clone().filter(|s| !s.is_empty());
    }
    let episode_group = nonempty(request.episode_group.as_ref())
        .or(nonempty(row.episode_group.as_ref()))
        .map(str::to_owned);
    let query = RecognizeQuery {
        mtype,
        media_id: if source.is_some() { media_id } else { None },
        media_source: source,
        episode_group,
    };
    let media = recognizer
        .recognize(&mut meta, query)
        .await
        .ok_or_else(|| {
            OrganizeError::invalid("无法识别媒体信息，可搜索并指定媒体 ID，或改用手动指定目录")
        })?;
    let media_type = media
        .media_type()
        .ok_or_else(|| OrganizeError::Internal("识别结果缺少媒体类型".to_owned()))?;
    Ok(ResolvedMedia { media, media_type })
}

/// `_download_root`：按媒体类型与主类别选择本地资源目录，优先保持在当前配置根内。
fn download_root(
    helper: &DirectoryHelper,
    current: &LocalPath,
    media_type: &str,
    category: &str,
) -> Outcome<LocalPath> {
    let mut best: Option<((i64, i64, usize), &mp_naming::DirectoryConf, LocalPath)> = None;
    for directory in helper.download_dirs() {
        if directory.storage.as_deref() != Some("local") {
            continue;
        }
        let Some(download_path) = nonempty(directory.download_path.as_ref()) else {
            continue;
        };
        let Ok(root) = local_path(download_path, "资源目录", None) else {
            continue;
        };
        if root.windows != current.windows {
            continue;
        }
        if nonempty(directory.media_type.as_ref()).is_some_and(|t| t != media_type) {
            continue;
        }
        if nonempty(directory.media_category.as_ref()).is_some_and(|c| c != category) {
            continue;
        }
        let key = (
            i64::from(current.is_relative_to(&root)),
            -directory.priority.unwrap_or(0),
            root.part_count(),
        );
        if best.as_ref().is_none_or(|(best_key, _, _)| key > *best_key) {
            best = Some((key, directory, root));
        }
    }
    let Some((_, directory, mut target)) = best else {
        return Err(OrganizeError::invalid("没有找到匹配识别结果的本地资源目录"));
    };
    if nonempty(directory.media_type.as_ref()).is_none() && directory.download_type_folder {
        target.join(media_type);
    }
    if nonempty(directory.media_category.as_ref()).is_none() && directory.download_category_folder {
        target.join(category);
    }
    Ok(target)
}

/// `_requested_category`：手动分类必须属于该媒体类型的启用分类。
fn requested_category(
    helper: &DirectoryHelper,
    value: &str,
    media_type: MediaType,
) -> Outcome<String> {
    let segments: Vec<String> = value
        .split('/')
        .map(strip)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let path = validate_category_path(&segments).map_err(OrganizeError::Invalid)?;
    if !helper
        .resolver()
        .category_paths(Some(media_type.as_str()))
        .contains(&path)
    {
        return Err(OrganizeError::invalid(
            "手动指定的媒体分类不存在、已停用或与媒体类型不匹配",
        ));
    }
    Ok(path.join("/"))
}

/// `_root_name`：`标题 (年份)`。
fn root_name(media: &MediaInfo) -> Outcome<String> {
    let mut base = strip(&py_text(media.title())).to_owned();
    let year = py_text(media.year());
    let year = strip(&year);
    if !year.is_empty() && !base.contains(&format!("({year})")) {
        base = format!("{base} ({year})");
    }
    safe_relative_name(&base, "规范目录名")
}

/// `_qb_root_folder`：qBittorrent 任务是否有独立顶层目录，有则返回其名称。
async fn qb_root_folder(
    runtime: &DownloaderRuntime,
    downloader: &str,
    hash: &str,
    current: &LocalPath,
    content: Option<&LocalPath>,
) -> Option<String> {
    if runtime.downloader_kind(downloader).as_deref() != Some("qbittorrent") {
        return None;
    }
    let content = content?;
    if !content.is_absolute() || !content.is_relative_to(current) {
        return None;
    }
    let relative = content.relative_parts(current);
    if relative.len() != 1 {
        return None;
    }
    let name = relative[0].clone();
    let local = std::path::PathBuf::from(content.as_posix());
    if local.is_dir() {
        return Some(name);
    }
    if local.is_file() {
        return None;
    }
    let files = runtime
        .qbittorrent()
        .torrent_files(hash, Some(downloader))
        .await
        .unwrap_or_default();
    let paths: Vec<Vec<String>> = files
        .iter()
        .map(|file| file.name.clone())
        .filter(|n| !strip(n).is_empty())
        .map(|n| LocalPath::parse(&n.replace('\\', "/")))
        .map(|p| {
            let mut parts = Vec::new();
            if !p.anchor.is_empty() {
                parts.push(p.anchor.clone());
            }
            parts.extend(p.parts);
            parts
        })
        .collect();
    if paths.is_empty() || !paths.iter().all(|p| p.len() >= 2) {
        return None;
    }
    paths.iter().all(|p| p[0] == name).then_some(name)
}

/// 预览或执行整理。返回 `DownloadSourceClassificationData`（字段顺序同 Python）。
#[allow(clippy::too_many_lines)] // 按 Python 的步骤顺序展开，便于对照
pub async fn organize_existing_source(
    hash: &str,
    request: &ClassifyRequest,
    runtime: &DownloaderRuntime,
    history: &dyn DownloadHistoryLookup,
    helper: &DirectoryHelper,
    recognizer: &dyn SourceRecognizer,
) -> Result<Value, OrganizeError> {
    validate_torrent_hash(hash).map_err(OrganizeError::Invalid)?;
    let record = history
        .get_by_hash(hash)
        .await
        .map_err(OrganizeError::Internal)?
        .ok_or_else(|| OrganizeError::invalid("未找到该任务的下载历史"))?;
    let row = &record.row;
    let mut downloader = nonempty(request.downloader.as_ref())
        .or(nonempty(row.downloader.as_ref()))
        .map(str::to_owned);
    let folded = hash.to_lowercase();
    let mut matches: Vec<DownloaderTorrent> = runtime
        .list_torrents(None, Some(&[hash.to_owned()]), downloader.as_deref(), true)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.hash.as_deref().unwrap_or_default().to_lowercase() == folded)
        .collect();
    if matches.len() != 1 {
        return Err(OrganizeError::invalid(
            "无法唯一定位下载任务，请检查任务是否仍在下载器中",
        ));
    }
    let torrent = matches.remove(0);
    if downloader.is_none() {
        downloader = nonempty(torrent.downloader.as_ref()).map(str::to_owned);
    }
    let Some(downloader) = downloader else {
        return Err(OrganizeError::invalid("无法确定下载器实例"));
    };
    let current = local_path(
        torrent.save_path.as_deref().unwrap_or_default(),
        "下载器返回的保存路径",
        Some(helper),
    )?;

    let mut media: Option<ResolvedMedia> = None;
    let mut category: Option<String> = None;
    let media_type: String;
    if request.mode == "recognize" || request.smart_rename {
        let resolved = resolve_media(request, &record, &torrent, recognizer).await?;
        media_type = resolved.media_type.as_str().to_owned();
        category = Some(
            if let Some(value) = nonempty(request.media_category.as_ref()) {
                requested_category(helper, value, resolved.media_type)?
            } else {
                let value = resolved
                    .media
                    .get("category")
                    .map(|v| py_text(Some(v)))
                    .filter(|s| !s.is_empty())
                    .or_else(|| row.media_category.clone())
                    .unwrap_or_default();
                safe_relative_name(&value, "媒体类别")?
            },
        );
        media = Some(resolved);
    } else {
        media_type = nonempty(request.type_name.as_ref())
            .unwrap_or(row.media_type.as_str())
            .to_owned();
    }

    let target = if request.mode == "manual" {
        local_path(
            request.target_path.as_deref().unwrap_or_default(),
            "手动目标路径",
            Some(helper),
        )?
    } else {
        let Some(category) = category.as_deref() else {
            return Err(OrganizeError::invalid("识别结果缺少可用的媒体类别"));
        };
        let target = download_root(helper, &current, &media_type, category)?;
        local_path(&target.as_posix(), "目标保存路径", Some(helper))?
    };

    let content_text = nonempty(torrent.content_path.as_ref())
        .or(nonempty(torrent.path.as_ref()))
        .map(strip)
        .unwrap_or_default();
    let content = if content_text.is_empty() {
        None
    } else {
        Some(local_path(content_text, "下载器返回的内容路径", None)?)
    };
    let current_root_name =
        qb_root_folder(runtime, &downloader, hash, &current, content.as_ref()).await;
    let rename_supported = current_root_name.is_some();
    let proposed_root_name = match (&media, request.smart_rename) {
        (Some(resolved), true) => Some(root_name(&resolved.media)?),
        _ => current_root_name.clone(),
    };
    let rename_required = request.smart_rename
        && rename_supported
        && proposed_root_name.as_deref().is_some_and(|s| !s.is_empty())
        && proposed_root_name != current_root_name;
    if request.smart_rename && !rename_supported {
        if runtime.downloader_kind(&downloader).as_deref() != Some("qbittorrent") {
            return Err(OrganizeError::invalid(
                "智能根目录重命名目前仅支持 qBittorrent",
            ));
        }
        return Err(OrganizeError::invalid(
            "该 qBittorrent 任务没有可重命名的独立顶层目录；单文件或散列文件任务请关闭智能重命名",
        ));
    }

    let current_text = current.as_posix();
    let target_text = target.as_posix();
    let content_posix = content.as_ref().map(LocalPath::as_posix);
    let changed = current_text != target_text || rename_required;
    let mut relocated = false;
    let mut renamed = false;
    if request.execute && changed {
        let expected = request.expected_current_path.as_deref() == Some(current_text.as_str())
            && request.expected_target_path.as_deref() == Some(target_text.as_str())
            && request.expected_content_path == content_posix
            && request.expected_root_name == proposed_root_name;
        if !expected {
            return Err(OrganizeError::invalid(
                "任务路径或识别计划已变化，请重新预览后确认",
            ));
        }
        if rename_required {
            let (Some(old), Some(new)) = (&current_root_name, &proposed_root_name) else {
                return Err(OrganizeError::invalid("根目录重命名计划不完整，请重新预览"));
            };
            renamed = runtime.rename_qb_root(&downloader, hash, old, new).await;
            if !renamed {
                return Err(OrganizeError::invalid("下载器未接受根目录重命名"));
            }
        }
        if current_text != target_text {
            let update = UpdateTorrent {
                save_path: Some(target_text.clone()),
                ..UpdateTorrent::default()
            };
            relocated = runtime
                .update_torrent(hash, Some(&downloader), &update)
                .await
                .and_then(|result| result.save_path)
                .unwrap_or(false);
            if !relocated {
                if renamed {
                    let (Some(old), Some(new)) = (&current_root_name, &proposed_root_name) else {
                        return Err(OrganizeError::invalid(
                            "根目录重命名计划不完整，无法自动回滚",
                        ));
                    };
                    if !runtime.rename_qb_root(&downloader, hash, new, old).await {
                        return Err(OrganizeError::invalid(
                            "保存位置修改失败，且根目录名无法自动回滚，请检查下载器",
                        ));
                    }
                }
                return Err(OrganizeError::invalid(
                    "下载器未接受保存位置修改，根目录重命名已回滚",
                ));
            }
        }
    }

    let opt = |value: Option<String>| value.map_or(Value::Null, Value::String);
    let resolved = media.as_ref().map(|m| &m.media);
    let mut data = Map::new();
    data.insert("hash".into(), Value::String(hash.to_owned()));
    data.insert("downloader".into(), Value::String(downloader));
    data.insert("mode".into(), Value::String(request.mode.clone()));
    data.insert("recognized".into(), Value::Bool(resolved.is_some()));
    data.insert("media_type".into(), Value::String(media_type));
    data.insert(
        "media_source".into(),
        opt(resolved
            .and_then(MediaInfo::media_source)
            .map(str::to_owned)),
    );
    data.insert(
        "media_id".into(),
        opt(resolved
            .map(|m| py_text(m.get("media_id")))
            .filter(|s| !s.is_empty())),
    );
    data.insert(
        "title".into(),
        resolved
            .and_then(MediaInfo::title)
            .cloned()
            .unwrap_or(Value::Null),
    );
    data.insert(
        "year".into(),
        opt(resolved
            .map(|m| py_text(m.year()))
            .filter(|s| !s.is_empty())),
    );
    data.insert("current_save_path".into(), Value::String(current_text));
    data.insert("target_save_path".into(), Value::String(target_text));
    data.insert("current_content_path".into(), opt(content_posix));
    data.insert("category".into(), opt(category));
    data.insert("current_root_name".into(), opt(current_root_name));
    data.insert("proposed_root_name".into(), opt(proposed_root_name));
    data.insert("rename_supported".into(), Value::Bool(rename_supported));
    data.insert("rename_required".into(), Value::Bool(rename_required));
    data.insert("changed".into(), Value::Bool(changed));
    data.insert("executed".into(), Value::Bool(request.execute && changed));
    data.insert("relocated".into(), Value::Bool(relocated));
    data.insert("renamed".into(), Value::Bool(renamed));
    Ok(Value::Object(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_names() {
        assert_eq!(safe_relative_name(" A/B: C. ", "x").unwrap(), "A - B - C");
        assert!(safe_relative_name(" .. ", "规范目录名").is_err());
    }

    #[test]
    fn local_paths() {
        let posix = local_path("/data//dl/./a/", "x", None).unwrap();
        assert_eq!(posix.as_posix(), "/data/dl/a");
        assert_eq!(posix.part_count(), 4);
        let win = local_path("D:\\Media\\TV", "x", None).unwrap();
        assert_eq!(win.as_posix(), "D:/Media/TV");
        assert!(win.is_relative_to(&LocalPath::parse("d:/media")));
        assert!(!posix.is_relative_to(&win));
        assert!(local_path("data/x", "资源目录", None).is_err());
        assert!(local_path("/a/../b", "资源目录", None).is_err());
        let mut joined = LocalPath::parse("/dl");
        joined.join("电视剧");
        joined.join("欧美剧/英剧");
        assert_eq!(joined.as_posix(), "/dl/电视剧/欧美剧/英剧");
    }

    #[test]
    fn py_text_matches_python() {
        assert_eq!(py_text(Some(&serde_json::json!(2020))), "2020");
        assert_eq!(py_text(Some(&serde_json::json!(0))), "");
        assert_eq!(py_text(None), "");
    }
}
