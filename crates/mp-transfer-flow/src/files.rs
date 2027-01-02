//! 文件判定与匹配键（Python `app/chain/transfer/filter.py` 的文件类型判定、`records.py` 的
//! `FileKeyMixin`/`HistoryMatchMixin` 身份比较，以及 `history.py` 的整理屏蔽词）。

use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};

use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_storage::{FileItem, LocalStorage, pathutil};
use serde_json::Value;

/// 字幕文件常见语言、默认和强制标记；匹配主视频时只剥离这些字幕专属尾缀。
pub const SUBTITLE_STEM_TAGS: &[&str] = &[
    "cc", "chi", "chs", "cht", "cn", "default", "en", "eng", "english", "forced", "gb", "gb2312",
    "hk", "ja", "jap", "japanese", "jp", "jpn", "sc", "sdh", "tc", "zh", "zh-cn", "zh-hans",
    "zh-hant", "zh-tw", "zh_cn", "zh_hans", "zh_hant", "zh_tw", "zho", "中英", "中字", "双语",
    "简中", "简体", "繁中", "繁体",
];

/// 影视目录标准封面文件名（不含后缀，`casefold` 后比较）。
const MEDIA_COVER_STEMS: &[&str] = &[
    "art",
    "back",
    "backdrop",
    "background",
    "banner",
    "clearart",
    "cover",
    "fanart",
    "folder",
    "front",
    "landscape",
    "logo",
    "poster",
    "season",
    "thumb",
    "thumbnail",
];

/// 受支持的封面图片后缀。
const MEDIA_IMAGE_SUFFIXES: &[&str] = &[".jpg", ".jpeg", ".png", ".webp"];

/// 文件项路径文本（非 UTF-8 字节按替换字符显示）。
#[must_use]
pub fn path_text(item: &FileItem) -> Option<String> {
    item.path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
}

/// 文件项名称文本。
#[must_use]
pub fn name_text(item: &FileItem) -> String {
    item.name
        .as_ref()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Python `str(fileitem.name)`：缺失时为 `None`。
#[must_use]
pub fn display_name(item: &FileItem) -> String {
    item.name.as_ref().map_or_else(
        || "None".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn is_file(item: &FileItem) -> bool {
    item.kind.as_deref() == Some("file")
}

fn extension_lower(item: &FileItem) -> Option<String> {
    item.extension
        .as_ref()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .filter(|ext| !ext.is_empty())
}

/// 扩展名配置（`RMT_MEDIAEXT`、`RMT_SUBEXT`、`RMT_AUDIOEXT`，统一小写）。
#[derive(Debug, Clone, Default)]
pub struct FileRules {
    /// 媒体扩展名。
    pub media_exts: Vec<String>,
    /// 字幕扩展名。
    pub subtitle_exts: Vec<String>,
    /// 音轨扩展名。
    pub audio_exts: Vec<String>,
    /// 还没下完的文件的扩展名（`DOWNLOAD_TMPEXT`）。
    pub unfinished_exts: Vec<String>,
}

/// 可替换的扩展名配置：整理每次取当前值，配置变更后整份换掉。
#[derive(Debug, Default)]
pub struct SharedRules(RwLock<Arc<FileRules>>);

impl SharedRules {
    /// 当前的扩展名配置。
    #[must_use]
    pub fn current(&self) -> Arc<FileRules> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// 换成新的扩展名配置。
    pub fn replace(&self, rules: FileRules) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(rules);
    }
}

impl From<FileRules> for SharedRules {
    fn from(rules: FileRules) -> Self {
        Self(RwLock::new(Arc::new(rules)))
    }
}

impl FileRules {
    /// 从部署配置读取（`_refresh_file_extensions`）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let lower = |items: &[String]| items.iter().map(|ext| ext.to_lowercase()).collect();
        Self {
            media_exts: lower(&settings.rmt_mediaext),
            subtitle_exts: lower(&settings.rmt_subext),
            audio_exts: lower(&settings.rmt_audioext),
            unfinished_exts: lower(&settings.download_tmpext),
        }
    }

    fn has_ext(list: &[String], item: &FileItem) -> bool {
        extension_lower(item).is_some_and(|ext| list.iter().any(|e| *e == format!(".{ext}")))
    }

    /// `_is_subtitle_file`。
    #[must_use]
    pub fn is_subtitle(&self, item: &FileItem) -> bool {
        Self::has_ext(&self.subtitle_exts, item)
    }

    /// `_is_audio_file`。
    #[must_use]
    pub fn is_audio(&self, item: &FileItem) -> bool {
        Self::has_ext(&self.audio_exts, item)
    }

    /// `_is_media_cover_file`。
    #[must_use]
    pub fn is_media_cover(item: &FileItem) -> bool {
        let Some(path) = path_text(item).filter(|_| is_file(item)) else {
            return false;
        };
        let name = pathutil::name(&path);
        let suffix = pathutil::suffix(&name).to_string_lossy().to_lowercase();
        let stem = pathutil::stem(&name).to_string_lossy().to_lowercase();
        MEDIA_IMAGE_SUFFIXES.contains(&suffix.as_str())
            && MEDIA_COVER_STEMS.contains(&stem.as_str())
    }

    /// `_is_media_file`：目录按蓝光原盘判定，文件按媒体扩展名判定。
    pub async fn is_media(&self, item: &FileItem, storage: &LocalStorage) -> bool {
        if item.kind.as_deref() == Some("dir") {
            return is_bluray_folder(item, storage).await;
        }
        Self::has_ext(&self.media_exts, item)
    }

    /// 文件项的同步媒体判定（文件按扩展名，目录一律视为否；用于只含文件的索引）。
    #[must_use]
    pub fn is_media_file_ext(&self, item: &FileItem) -> bool {
        item.kind.as_deref() != Some("dir") && Self::has_ext(&self.media_exts, item)
    }
}

/// `StorageChain.is_bluray_folder`：目录下存在 `BDMV` 或 `CERTIFICATE`。
pub async fn is_bluray_folder(item: &FileItem, storage: &LocalStorage) -> bool {
    if item.kind.as_deref() != Some("dir") || item.storage.as_deref().is_none_or(str::is_empty) {
        return false;
    }
    let Some(path) = item.path.as_ref().filter(|p| !p.is_empty()) else {
        return false;
    };
    for child in ["BDMV", "CERTIFICATE"] {
        let target = pathutil::join(path, child);
        if matches!(storage.get_item(&target).await, Ok(Some(_))) {
            return true;
        }
    }
    false
}

/// `contains_bluray_subdirectories`。
#[must_use]
pub fn contains_bluray_subdirectories(items: &[FileItem]) -> bool {
    items.iter().any(|item| {
        item.kind.as_deref() == Some("dir")
            && item
                .name
                .as_ref()
                .is_some_and(|name| name == "BDMV" || name == "CERTIFICATE")
    })
}

/// `_is_allow_filesize`：`min_filesize` 为 MB。
#[must_use]
pub fn is_allow_filesize(item: &FileItem, min_filesize: i64) -> bool {
    min_filesize == 0 || item.size.unwrap_or(0) > min_filesize * 1024 * 1024
}

/// 回收站或隐藏路径标记（候选过滤直接按原路径匹配，不替换反斜杠）。
#[must_use]
pub fn is_recycle_or_hidden(path: &str) -> bool {
    ["/@Recycle/", "/#recycle/", "/.", "/@eaDir"]
        .iter()
        .any(|marker| path.contains(marker))
}

/// 编译一条整理屏蔽词（忽略大小写）。
///
/// # Errors
///
/// 不是有效的正则。
pub fn compile_exclude_word(keyword: &str) -> fancy_regex::Result<fancy_regex::Regex> {
    fancy_regex::Regex::new(&format!("(?i){keyword}"))
}

/// `_is_blocked_by_exclude_words`：任一非空屏蔽词作为正则（忽略大小写）在路径中命中。
///
/// 屏蔽词是正则无法编译时，Python 抛出 `re.error`；这里按未命中处理并记录告警。
#[must_use]
pub fn is_blocked_by_exclude_words(path: &str, exclude_words: &[String]) -> bool {
    for keyword in exclude_words.iter().filter(|k| !k.is_empty()) {
        match compile_exclude_word(keyword) {
            Ok(re) => {
                if re.is_match(path).unwrap_or(false) {
                    tracing::warn!("{path} 命中屏蔽词 {keyword}");
                    return true;
                }
            }
            Err(error) => tracing::warn!("整理屏蔽词 {keyword} 不是有效正则：{error}"),
        }
    }
    false
}

/// 解析系统配置 `TransferExcludeWords`（非字符串项忽略）。
#[must_use]
pub fn exclude_words(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 文件缓存键（存储, 规范化路径）。
pub type FileKey = (String, String);

/// `Path(str(path).replace("\\", "/")).as_posix()`。
fn posix_text(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    pathutil::py_path(&replaced).to_string_lossy().into_owned()
}

/// `_get_file_key`。
#[must_use]
pub fn file_key(item: &FileItem) -> FileKey {
    let storage = item
        .storage
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned());
    let path = path_text(item).unwrap_or_else(|| "None".to_owned());
    (storage, posix_text(&path))
}

/// `_get_file_parent_key`。
#[must_use]
pub fn file_parent_key(item: &FileItem) -> FileKey {
    let storage = item
        .storage
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned());
    let path = path_text(item).unwrap_or_default();
    let parent = pathutil::parent(if path.is_empty() { "." } else { &path });
    let normalized = parent.to_string_lossy();
    let trimmed = normalized.trim_end_matches('/');
    (
        storage,
        if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        },
    )
}

/// `_get_file_stem`：文件名主干（小写）。
#[must_use]
pub fn file_stem(item: &FileItem) -> String {
    let name = item.name.as_ref().filter(|n| !n.is_empty()).map_or_else(
        || {
            pathutil::name(path_text(item).unwrap_or_default())
                .to_string_lossy()
                .into_owned()
        },
        |n| n.to_string_lossy().into_owned(),
    );
    pathutil::stem(&name).to_string_lossy().to_lowercase()
}

/// `_get_subtitle_media_stem`：逐段剥离字幕语言/标记尾缀。
#[must_use]
pub fn subtitle_media_stem(item: &FileItem) -> String {
    let mut current = file_stem(item);
    while !current.is_empty() {
        let Some((media, suffix)) = current.rsplit_once('.') else {
            return current;
        };
        if !SUBTITLE_STEM_TAGS.contains(&suffix) {
            return current;
        }
        current = media.to_owned();
    }
    current
}

impl FileRules {
    /// `_get_extra_media_stem`。
    #[must_use]
    pub fn extra_media_stem(&self, item: &FileItem) -> String {
        if self.is_subtitle(item) {
            subtitle_media_stem(item)
        } else {
            file_stem(item)
        }
    }

    /// `_get_related_main_file_key`：字幕/音轨名与唯一一个主视频同名时返回其键。
    #[must_use]
    pub fn related_main_file_key(&self, extra: &FileItem, mains: &[FileItem]) -> Option<FileKey> {
        if !(self.is_subtitle(extra) || self.is_audio(extra)) {
            return None;
        }
        let stem = self.extra_media_stem(extra);
        let matched: Vec<&FileItem> = mains
            .iter()
            .filter(|main| {
                let main_stem = file_stem(main);
                !main_stem.is_empty() && main_stem == stem
            })
            .collect();
        match matched.as_slice() {
            [only] => Some(file_key(only)),
            _ => None,
        }
    }
}

/// `text_tools.normalize_upper`。
fn normalize_upper(value: &str) -> String {
    let cleaned = mp_media::text::remove_punctuation(value).to_uppercase();
    mp_media::text::py_strip(&cleaned).to_owned()
}

fn optional_equal<T: PartialEq>(source: Option<T>, target: Option<T>) -> bool {
    match (source, target) {
        (None, None) => true,
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// `_is_same_media_meta`：类型、名称（去标点大写）、年份与季集一致。
#[must_use]
pub fn is_same_media_meta(source: &MetaInfo, target: &MetaInfo) -> bool {
    source.media_type == target.media_type
        && normalize_upper(&source.name()) == normalize_upper(&target.name())
        && optional_equal(source.year.as_deref(), target.year.as_deref())
        && optional_equal(source.begin_season, target.begin_season)
        && optional_equal(source.end_season, target.end_season)
        && optional_equal(source.begin_episode, target.begin_episode)
        && optional_equal(source.end_episode, target.end_episode)
}

/// Python `str(value)`：JSON 文本、数字与布尔值的字符串形式。
fn py_str(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(true) => Some("True".to_owned()),
        Value::Bool(false) => Some("False".to_owned()),
        other => Some(other.to_string()),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Bool(b)) => *b,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `_is_movie_year_conflict`：媒体为电影且文件年份与媒体年份不同。
///
/// `media_year`/`media_type` 取自识别结果或下载历史（类型为中文值 `电影`/`电视剧` 等）。
#[must_use]
pub fn is_movie_year_conflict(
    meta: &MetaInfo,
    media_year: Option<&Value>,
    media_type: Option<&str>,
) -> bool {
    let Some(file_year) = meta.year.as_deref().filter(|y| !y.is_empty()) else {
        return false;
    };
    if !truthy(media_year) {
        return false;
    }
    let Some(media_type) = media_type.and_then(MediaType::from_zh) else {
        return false;
    };
    media_type == MediaType::Movie && media_year.and_then(py_str).as_deref() != Some(file_year)
}

/// 识别结果的年份与类型（供 [`is_movie_year_conflict`]）。
#[must_use]
pub fn media_year_conflict(meta: &MetaInfo, media: &MediaInfo) -> bool {
    let media_type = media.get("type").and_then(Value::as_str);
    is_movie_year_conflict(meta, media.get("year"), media_type)
}

/// 路径是否为 `root` 或其下级（`Path.is_relative_to`）。
#[must_use]
pub fn is_relative_to(path: &str, root: &str) -> bool {
    pathutil::is_relative_to(path, root)
}

/// `Path(path).as_posix()` 的规范文本。
#[must_use]
pub fn posix(path: &str) -> String {
    pathutil::py_path(path).to_string_lossy().into_owned()
}

/// 父目录列表（`Path.parents`，由近及远）。
#[must_use]
pub fn parents(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = posix(path);
    loop {
        let parent = pathutil::parent(&current).to_string_lossy().into_owned();
        if parent == current {
            break;
        }
        out.push(parent.clone());
        current = parent;
    }
    out
}

/// `Path(path).name`。
#[must_use]
pub fn base_name(path: &str) -> String {
    pathutil::name(path).to_string_lossy().into_owned()
}

/// 路径的父目录（`Path(path).parent`）。
#[must_use]
pub fn parent_of(path: &str) -> String {
    pathutil::parent(path).to_string_lossy().into_owned()
}

/// `Path` 对象。
#[must_use]
pub fn as_path(path: &str) -> &Path {
    Path::new(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str) -> FileItem {
        let name = base_name(path);
        let ext = pathutil::suffix(&name)
            .to_string_lossy()
            .trim_start_matches('.')
            .to_owned();
        FileItem {
            storage: Some("local".into()),
            path: Some(path.into()),
            name: Some(name.into()),
            extension: Some(ext.into()),
            kind: Some("file".into()),
            ..FileItem::default()
        }
    }

    #[test]
    fn subtitle_stem_strips_tags() {
        assert_eq!(
            subtitle_media_stem(&item("/a/Movie.2020.chs.eng.srt")),
            "movie.2020"
        );
        assert_eq!(
            subtitle_media_stem(&item("/a/Movie.chs.forced.ass")),
            "movie"
        );
    }

    #[test]
    fn parent_key_and_parents() {
        assert_eq!(file_parent_key(&item("/a/b/c.mkv")).1, "/a/b");
        assert_eq!(parents("/a/b/c.mkv"), vec!["/a/b", "/a", "/"]);
    }

    #[test]
    fn cover_detection() {
        assert!(FileRules::is_media_cover(&item("/a/Poster.JPG")));
        assert!(!FileRules::is_media_cover(&item("/a/still.jpg")));
    }
}
