//! 刮削文件的命名与落盘位置（Python `ScrapingChain` 的图片类型识别、文件名规范化、目标路径与别名规则）。
//!
//! 路径按 `PurePosixPath` 语义处理（[`mp_storage::pathutil`]）。需要查询存储的规则（父目录、已有文件）
//! 通过 [`ScrapeStorage`] 完成，调用次序与 Python 相同。

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use mp_storage::FileItem;
use mp_storage::pathutil;
use regex::Regex;

use crate::policy::{ScrapingConfig, ScrapingMetadata, ScrapingTarget};
use crate::preferences::{named_paths, season_prefix, split_season};
use crate::settings::ScrapeSettings;
use crate::storage::ScrapeStorage;

/// 图片文件名（词干）→ 元数据类型（`IMAGE_METADATA_MAP`）。
pub const IMAGE_METADATA_MAP: &[(&str, ScrapingMetadata)] = &[
    ("poster", ScrapingMetadata::Poster),
    ("backdrop", ScrapingMetadata::Backdrop),
    ("fanart", ScrapingMetadata::Backdrop),
    ("background", ScrapingMetadata::Backdrop),
    ("show4kbackground", ScrapingMetadata::Backdrop),
    ("movie4kbackground", ScrapingMetadata::Backdrop),
    ("logo", ScrapingMetadata::Logo),
    ("clearlogo", ScrapingMetadata::Logo),
    ("disc", ScrapingMetadata::Disc),
    ("cdart", ScrapingMetadata::Disc),
    ("banner", ScrapingMetadata::Banner),
    ("thumb", ScrapingMetadata::Thumb),
    ("episode-thumb", ScrapingMetadata::Thumb),
    ("landscape", ScrapingMetadata::Landscape),
    ("clearart", ScrapingMetadata::Clearart),
];

/// 同类图片的别名（`IMAGE_ALIASES`）：背景图与 fanart、缩略图与横版缩略图互为别名。
pub const IMAGE_ALIASES: &[(&str, &[&str])] = &[
    ("backdrop", &["fanart"]),
    ("fanart", &["backdrop"]),
    ("thumb", &["landscape"]),
    ("landscape", &["thumb"]),
];

/// 认可的图片后缀（`IMAGE_EXTENSIONS`）。
pub const IMAGE_EXTENSIONS: &[&str] = &[".jpeg", ".jpg", ".png", ".svg", ".webp"];

static SEASON_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^season(?:\d+|-specials)-(.+)$").unwrap_or_else(|_| unreachable!())
});
static SEASON_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^season(\d+|-specials)-").unwrap_or_else(|_| unreachable!()));

/// 元数据类型。
#[must_use]
pub fn metadata_of(stem: &str) -> Option<ScrapingMetadata> {
    IMAGE_METADATA_MAP
        .iter()
        .find(|(key, _)| *key == stem)
        .map(|(_, metadata)| *metadata)
}

fn aliases_of(stem: &str) -> Option<&'static [&'static str]> {
    IMAGE_ALIASES
        .iter()
        .find(|(key, _)| *key == stem)
        .map(|(_, aliases)| *aliases)
}

/// `urllib.parse.urlsplit(text).path`。
#[must_use]
pub fn url_path(text: &str) -> String {
    let trimmed = text.trim_start_matches(|c: char| c <= ' ');
    let mut url: String = trimmed
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    if let Some(index) = url.find(':')
        && index > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..index]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        url = url[index + 1..].to_owned();
    }
    if let Some(rest) = url.strip_prefix("//") {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        url = rest[end..].to_owned();
    }
    if let Some(index) = url.find('#') {
        url.truncate(index);
    }
    if let Some(index) = url.find('?') {
        url.truncate(index);
    }
    url
}

fn path_name(text: &str) -> String {
    pathutil::name(text).to_string_lossy().into_owned()
}

/// `Path(text).stem`。
#[must_use]
pub fn path_stem(text: &str) -> String {
    pathutil::stem(pathutil::name(text))
        .to_string_lossy()
        .into_owned()
}

/// `Path(text).suffix`。
#[must_use]
pub fn path_suffix(text: &str) -> String {
    pathutil::suffix(pathutil::name(text))
        .to_string_lossy()
        .into_owned()
}

fn os_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `_normalize_image_suffix`：URL 或文件名的后缀（小写），`.jpeg` 归为 `.jpg`，不认可的后缀用 `.jpg`。
#[must_use]
pub fn normalize_image_suffix(value: Option<&str>) -> String {
    let suffix = path_suffix(&url_path(value.unwrap_or(""))).to_lowercase();
    if suffix == ".jpeg" {
        return ".jpg".to_owned();
    }
    if IMAGE_EXTENSIONS.contains(&suffix.as_str()) {
        suffix
    } else {
        ".jpg".to_owned()
    }
}

/// `_normalize_image_filename`：词干小写（4K 背景归为 `background`，`clearlogo` 归为 `logo`）加规范后缀；
/// 空值为 `None`。
#[must_use]
pub fn normalize_image_filename(filename: Option<&str>) -> Option<String> {
    let filename = filename.filter(|f| !f.is_empty())?;
    let stem = path_stem(&url_path(filename)).to_lowercase();
    let stem = match stem.as_str() {
        "show4kbackground" | "movie4kbackground" => "background".to_owned(),
        "clearlogo" => "logo".to_owned(),
        _ => stem,
    };
    Some(format!("{stem}{}", normalize_image_suffix(Some(filename))))
}

/// `_get_image_metadata_type`：图片名对应的元数据类型与是否 4K 背景。季图片去掉 `seasonNN-` 前缀后查表；
/// `episode-thumb` 只用于单集；单集下与媒体文件同名（或 `<名>-thumb`）的图片视为缩略图。
#[must_use]
pub fn image_metadata_type(
    image_name: &str,
    item_type: ScrapingTarget,
    current: Option<&FileItem>,
) -> (Option<ScrapingMetadata>, bool) {
    let stem = path_stem(image_name).to_lowercase();
    let lookup = SEASON_IMAGE
        .captures(&stem)
        .map_or_else(|| stem.clone(), |caps| caps[1].to_owned());
    let is_4k = matches!(lookup.as_str(), "show4kbackground" | "movie4kbackground");
    if lookup == "episode-thumb" && item_type != ScrapingTarget::Episode {
        return (None, is_4k);
    }
    if let Some(metadata) = metadata_of(&lookup) {
        return (Some(metadata), is_4k);
    }
    if item_type == ScrapingTarget::Episode {
        let media_stem = current
            .filter(|item| item.has_path())
            .map(|item| {
                pathutil::stem(pathutil::name(item.path_os()))
                    .to_string_lossy()
                    .to_lowercase()
            })
            .unwrap_or_default();
        if !media_stem.is_empty() && (stem == media_stem || stem == format!("{media_stem}-thumb")) {
            return (Some(ScrapingMetadata::Thumb), is_4k);
        }
    }
    (None, is_4k)
}

/// `_matches_image_season`：季图片只在对应的季目录刮削，整剧根目录跳过全部季图片。
#[must_use]
pub fn matches_image_season(
    image_name: &str,
    item_type: ScrapingTarget,
    season_number: Option<i64>,
) -> bool {
    let stem = path_stem(image_name).to_lowercase();
    let Some(caps) = SEASON_PREFIX.captures(&stem) else {
        return true;
    };
    if item_type == ScrapingTarget::Tv {
        tracing::info!("当前为电视剧根目录刮削，跳过季图片：{image_name}");
        return false;
    }
    let Some(season_number) = season_number.filter(|_| item_type == ScrapingTarget::Season) else {
        return true;
    };
    let image_season = if &caps[1] == "-specials" {
        Some(0)
    } else {
        caps[1].parse::<i64>().ok()
    };
    if image_season != Some(season_number) {
        tracing::info!("当前刮削季为：{season_number}，跳过非本季图片：{image_name}");
        return false;
    }
    true
}

/// `_image_type_stems`：判断“同类图片已存在”时认可的词干。
#[must_use]
pub fn image_type_stems(image_path: &Path, metadata: ScrapingMetadata) -> BTreeSet<String> {
    let stem = path_stem(&os_text(image_path)).to_lowercase();
    let mut aliases: BTreeSet<String> = IMAGE_METADATA_MAP
        .iter()
        .filter(|(key, value)| *value == metadata && !key.starts_with("season"))
        .map(|(key, _)| (*key).to_owned())
        .collect();
    if matches!(
        metadata,
        ScrapingMetadata::Thumb | ScrapingMetadata::Landscape
    ) {
        aliases.insert("thumb".to_owned());
        aliases.insert("landscape".to_owned());
    }
    if aliases.contains(&stem) {
        aliases
    } else {
        BTreeSet::from([stem])
    }
}

/// 写入目标：所在目录项与完整路径。
pub type Target = (FileItem, PathBuf);

fn same_item(a: &FileItem, b: &FileItem) -> bool {
    a.storage == b.storage && pathutil::py_path(a.path_os()) == pathutil::py_path(b.path_os())
}

fn contains_target(targets: &[Target], item: &FileItem, path: &Path) -> bool {
    targets
        .iter()
        .any(|(i, p)| same_item(i, item) && p.as_path() == path)
}

/// 刮削规则用到的运行配置。
#[derive(Debug, Clone)]
pub struct LayoutSettings {
    /// `SCRAP_SEASON_IMAGE_TO_ROOT`
    pub season_image_to_root: bool,
    /// `SCRAP_IMAGE_ALIAS`
    pub image_alias: bool,
}

fn item_path(item: &FileItem) -> PathBuf {
    pathutil::py_path(item.path_os())
}

async fn parent_dir(
    storage: &dyn ScrapeStorage,
    current: &FileItem,
    parent: Option<&FileItem>,
) -> Option<FileItem> {
    let parent = match parent {
        Some(parent) => Some(parent.clone()),
        None => storage.get_parent_item(current).await,
    };
    let parent = parent.filter(|p| p.path.as_ref().is_some_and(|path| !path.is_empty()));
    if parent.is_none() {
        tracing::error!(
            "无法获取文件 {} 的父目录项。",
            current.path_os().to_string_lossy()
        );
    }
    parent
}

/// `_get_target_fileitem_and_path`：一项元数据的落盘目录与路径；无法确定时路径为 `None`（目录项为当前项）。
pub async fn target_path(
    storage: &dyn ScrapeStorage,
    current: &FileItem,
    item_type: ScrapingTarget,
    metadata: ScrapingMetadata,
    hint: Option<&str>,
    parent: Option<&FileItem>,
) -> (FileItem, Option<PathBuf>) {
    let mut dir_item = current.clone();
    let mut dir_path = item_path(current);
    let current_stem = pathutil::stem(pathutil::name(&dir_path));
    let normalized = normalize_image_filename(hint);
    let mut filename: Option<OsString> = if metadata == ScrapingMetadata::Nfo {
        hint.map(OsString::from)
    } else {
        normalized.clone().map(OsString::from)
    };
    let is_file = !current.is_dir() && current.kind.as_deref() == Some("file");
    let use_parent = if metadata == ScrapingMetadata::Nfo {
        match item_type {
            ScrapingTarget::Movie if is_file => {
                let mut name = current_stem.clone();
                name.push(".nfo");
                filename = Some(name);
                true
            }
            ScrapingTarget::Movie => {
                let mut name = pathutil::name(&dir_path);
                name.push(".nfo");
                filename = Some(name);
                false
            }
            ScrapingTarget::Tv => {
                filename = Some("tvshow.nfo".into());
                false
            }
            ScrapingTarget::Season => {
                filename = Some("season.nfo".into());
                false
            }
            ScrapingTarget::Episode => {
                let mut name = current_stem.clone();
                name.push(".nfo");
                filename = Some(name);
                true
            }
        }
    } else if item_type == ScrapingTarget::Season {
        let generic = match metadata {
            ScrapingMetadata::Poster => Some("poster"),
            ScrapingMetadata::Banner => Some("banner"),
            ScrapingMetadata::Thumb => Some("thumb"),
            ScrapingMetadata::Backdrop => Some("backdrop"),
            ScrapingMetadata::Landscape => Some("landscape"),
            _ => None,
        };
        if let Some(generic) = generic {
            filename = Some(format!("{generic}{}", normalize_image_suffix(hint)).into());
        }
        false
    } else if item_type == ScrapingTarget::Movie && is_file {
        true
    } else if metadata == ScrapingMetadata::Thumb && item_type == ScrapingTarget::Episode {
        let mut name = current_stem.clone();
        name.push(normalize_image_suffix(hint));
        filename = Some(name);
        true
    } else {
        false
    };
    if use_parent {
        let Some(parent_item) = parent_dir(storage, current, parent).await else {
            return (current.clone(), None);
        };
        dir_path = item_path(&parent_item);
        dir_item = parent_item;
    }
    let Some(filename) = filename.filter(|f| !f.is_empty()) else {
        tracing::error!(
            "无法为 {} - {} 确定文件名。filename_hint: {}",
            item_type.value(),
            metadata.value(),
            hint.unwrap_or("None")
        );
        return (current.clone(), None);
    };
    let full = pathutil::join(&dir_path, &filename);
    (dir_item, Some(full))
}

/// `_get_target_fileitems_and_paths`：在 [`target_path`] 基础上，季图片（`season*` 文件名）开启
/// `SCRAP_SEASON_IMAGE_TO_ROOT` 时额外写到剧集根目录（排在最前）。
pub async fn target_paths(
    storage: &dyn ScrapeStorage,
    settings: &LayoutSettings,
    current: &FileItem,
    item_type: ScrapingTarget,
    metadata: ScrapingMetadata,
    hint: Option<&str>,
    parent: Option<&FileItem>,
) -> Vec<Target> {
    let (item, path) = target_path(storage, current, item_type, metadata, hint, parent).await;
    let mut targets: Vec<Target> = path.map(|p| (item, p)).into_iter().collect();
    let Some(hint) = hint.filter(|h| !h.is_empty()) else {
        return targets;
    };
    if !settings.season_image_to_root
        || item_type != ScrapingTarget::Season
        || !current.has_path()
        || !hint.to_lowercase().starts_with("season")
        || !matches!(
            metadata,
            ScrapingMetadata::Poster
                | ScrapingMetadata::Banner
                | ScrapingMetadata::Thumb
                | ScrapingMetadata::Backdrop
                | ScrapingMetadata::Landscape
        )
    {
        return targets;
    }
    let season_parent = match parent {
        Some(parent) => Some(parent.clone()),
        None => storage.get_parent_item(current).await,
    };
    let Some(season_parent) = season_parent else {
        tracing::warn!(
            "无法获取季目录 {} 的父目录项，跳过根目录季图片",
            current.path_os().to_string_lossy()
        );
        return targets;
    };
    let name = normalize_image_filename(Some(hint)).unwrap_or_else(|| hint.to_owned());
    let Some(root_path) = pathutil::with_name(item_path(current), name) else {
        return targets;
    };
    if !contains_target(&targets, &season_parent, &root_path) {
        targets.insert(0, (season_parent, root_path));
    }
    targets
}

/// 指定了命名或季图片位置的图片写到哪里：同目录按各个指定的名称，剧集根目录用季前缀、海报固定为 `poster`。
///
/// `names` 为空表示沿用来源的名称；没有指定位置时仍按 `SCRAP_SEASON_IMAGE_TO_ROOT`。
#[allow(clippy::too_many_arguments)]
pub async fn preferred_paths(
    storage: &dyn ScrapeStorage,
    settings: &ScrapeSettings,
    current: &FileItem,
    item_type: ScrapingTarget,
    metadata: ScrapingMetadata,
    hint: &str,
    parent: Option<&FileItem>,
    season: Option<i64>,
    video_stems: &[String],
) -> Vec<Target> {
    let (item, path) = target_path(storage, current, item_type, metadata, Some(hint), parent).await;
    let Some(path) = path else {
        return Vec::new();
    };
    let names = settings.artwork.names(item_type, metadata, hint);
    let own_name = pathutil::name(item_path(current));
    let own_stem = [if current.kind.as_deref() == Some("file") {
        pathutil::stem(own_name)
    } else {
        own_name
    }
    .to_string_lossy()
    .into_owned()];
    let videos = if video_stems.is_empty() {
        &own_stem[..]
    } else {
        video_stems
    };
    let paths = names.map_or_else(
        || vec![path.clone()],
        |names| named_paths(&path, names, videos),
    );
    let beside = paths.iter().map(|path| (item.clone(), path.clone()));
    if item_type != ScrapingTarget::Season {
        return beside.collect();
    }
    let (source_season, source_name) = split_season(&path_stem(hint).to_lowercase());
    let (in_season, in_root) = settings.artwork.season_places(metadata).unwrap_or((
        true,
        settings.season_image_to_root && source_season.is_some(),
    ));
    let mut targets = Vec::new();
    if let Some(number) = source_season.or(season).filter(|_| in_root) {
        let root = match parent {
            Some(parent) => Some(parent.clone()),
            None => storage.get_parent_item(current).await,
        };
        if let Some(root) = root {
            let stems: Vec<String> = if metadata == ScrapingMetadata::Poster {
                vec!["poster".to_owned()]
            } else if names.is_some() {
                paths.iter().map(|path| path_stem(&os_text(path))).collect()
            } else {
                vec![source_name]
            };
            let prefix = season_prefix(number);
            let suffix = path_suffix(&os_text(&path));
            targets.extend(stems.iter().filter_map(|stem| {
                let name = format!("{prefix}{stem}{suffix}");
                Some((root.clone(), pathutil::with_name(item_path(current), name)?))
            }));
        } else {
            tracing::warn!(
                "无法获取季目录 {} 的父目录项，跳过根目录季图片",
                current.path_os().to_string_lossy()
            );
        }
    }
    if in_season {
        targets.extend(beside);
    }
    targets
}

/// `_expand_with_aliases`：开启 `SCRAP_IMAGE_ALIAS` 时为背景图/fanart、缩略图/横版缩略图补写别名文件
/// （别名类型被设为跳过时不写；季图片不补）。
#[must_use]
pub fn expand_with_aliases(
    settings: &LayoutSettings,
    config: &ScrapingConfig,
    targets: Vec<(FileItem, Option<PathBuf>)>,
    item_type: ScrapingTarget,
) -> Vec<(FileItem, Option<PathBuf>)> {
    let mut expanded = targets.clone();
    if !settings.image_alias {
        return expanded;
    }
    for (item, path) in targets {
        let Some(path) = path else {
            continue;
        };
        let text = os_text(&path);
        let stem = path_stem(&text).to_lowercase();
        let ext = path_suffix(&text);
        if stem.starts_with("season") {
            continue;
        }
        let Some(aliases) = aliases_of(&stem) else {
            continue;
        };
        for alias in aliases {
            if let Some(alias_metadata) = metadata_of(alias)
                && config.option(item_type, alias_metadata).is_skip()
            {
                continue;
            }
            let Some(alias_path) = pathutil::with_name(&path, format!("{alias}{ext}")) else {
                continue;
            };
            let exists = expanded
                .iter()
                .any(|(i, p)| same_item(i, &item) && p.as_deref() == Some(alias_path.as_path()));
            if !exists {
                expanded.push((item.clone(), Some(alias_path)));
            }
        }
    }
    expanded
}

/// 已列举目录的文件名缓存（键：存储与目录路径）。
pub type DirectoryCache = HashMap<(String, PathBuf), BTreeSet<String>>;

/// `_image_exists_for_type`：目标文件本身存在，或同目录已有同类图片（别名词干、任一认可后缀）；`exact` 时只认同名的。
pub async fn image_exists_for_type(
    storage: &dyn ScrapeStorage,
    dir_item: &FileItem,
    image_path: &Path,
    metadata: ScrapingMetadata,
    cache: &mut DirectoryCache,
    exact: bool,
) -> bool {
    let Some(storage_name) = dir_item.storage.as_deref().filter(|s| !s.is_empty()) else {
        return false;
    };
    if dir_item.path.as_ref().is_none_or(|p| p.is_empty()) {
        return false;
    }
    if let Some(existing) = storage.get_file_item(storage_name, image_path).await
        && existing.kind.as_deref() == Some("file")
    {
        return true;
    }
    let key = (
        storage_name.to_owned(),
        PathBuf::from(dir_item.path_os().to_owned()),
    );
    if !cache.contains_key(&key) {
        let names = storage
            .list_files(dir_item, false)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|child| child.kind.as_deref() == Some("file"))
            .filter_map(|child| child.name)
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string_lossy().to_lowercase())
            .collect();
        cache.insert(key.clone(), names);
    }
    let stems = if exact {
        BTreeSet::from([path_stem(&os_text(image_path)).to_lowercase()])
    } else {
        image_type_stems(image_path, metadata)
    };
    cache[&key].iter().any(|name| {
        let suffix = path_suffix(name).to_lowercase();
        let suffix = if suffix == ".jpeg" {
            ".jpg".to_owned()
        } else {
            suffix
        };
        stems.contains(&path_stem(name)) && IMAGE_EXTENSIONS.contains(&suffix.as_str())
    })
}

/// 便于日志与契约的路径文本。
#[must_use]
pub fn display(path: &Path) -> String {
    os_text(path)
}

/// `Path(text).name`。
#[must_use]
pub fn file_name(text: &str) -> String {
    path_name(text)
}
