//! 媒体标题识别选项（[`ParseOptionsInput`] / [`ParseOptions`]）与编译规则缓存。
//!
//! 汇总自定义识别词、媒体文件扩展名、发布组、自定义占位符、内容变体规则与流媒体平台，
//! 复用 #30 中的各独立匹配器并在内存 LRU 缓存中复用编译结果。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use crate::cache::BoundedCache;
use crate::customization::{compile_customization_regex, normalize_customization};
use crate::regex::Regex;
use crate::release_group::{build_release_groups_pattern, compile_release_group_regex};
use crate::streaming::StreamingPlatforms;
use crate::variant::PreparedVariantRules;
use crate::words::{
    PreparedWords, WordsMatcher, normalize_global_custom_words, resolve_custom_words,
};

/// 默认媒体、字幕与音频文件扩展名列表（对应 Python `RMT_MEDIAEXT + RMT_SUBEXT + RMT_AUDIOEXT`）。
pub const DEFAULT_MEDIA_EXTS: &[&str] = &[
    // RMT_MEDIAEXT
    ".mp4", ".mkv", ".ts", ".iso", ".rmvb", ".avi", ".mov", ".mpeg", ".mpg", ".wmv", ".3gp", ".asf",
    ".m4v", ".flv", ".m2ts", ".strm", ".tp", ".f4v", // RMT_SUBEXT
    ".srt", ".ass", ".ssa", ".sup", // RMT_AUDIOEXT
    ".aac", ".ac3", ".amr", ".caf", ".cda", ".dsf", ".dff", ".kar", ".m4a", ".mp1", ".mp2", ".mp3",
    ".mid", ".mod", ".mka", ".mpc", ".nsf", ".ogg", ".pcm", ".rmi", ".s3m", ".snd", ".spx", ".tak",
    ".tta", ".vqf", ".wav", ".wma", ".aifc", ".aiff", ".alac", ".adif", ".adts", ".ape", ".flac",
    ".midi", ".opus", ".sfalc",
];

static PARSE_OPTIONS_CACHE: LazyLock<Mutex<BoundedCache<ParseOptionsKey, Arc<ParseOptions>>>> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(64)));

/// 构造 [`ParseOptions`] 的结构化配置输入。
///
/// 未显式设置的字段在 [`ParseOptions::from_input`] 中会自动落回 MoviePilot 默认内置配置：
/// - `media_exts` 为 `None` 时使用 [`DEFAULT_MEDIA_EXTS`]；
/// - `custom_release_groups` 为空时沿用内置制作组；
/// - `streaming_platforms` 为 `None` 时使用内置 [`StreamingPlatforms::default`]。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParseOptionsInput {
    /// 全局自定义识别词列表（`@global` 会被自动过滤以防递归）。
    pub global_custom_words: Vec<String>,
    /// 允许判定为文件的扩展名列表（带点，忽略大小写）；`None` 使用 [`DEFAULT_MEDIA_EXTS`]。
    pub media_exts: Option<Vec<String>>,
    /// 视频扩展名（`RMT_MEDIAEXT`，下载器选集用）；`None` 时与 `media_exts` 相同。`media_exts` 还含字幕与音轨
    /// 后缀（标题识别用），选集只认视频。
    pub video_exts: Option<Vec<String>>,
    /// 额外自定义发布组正则片段列表；始终拼接在内置制作组之后。
    pub custom_release_groups: Vec<String>,
    /// 自定义占位符模式列表（按规则自动去重规范化）。
    pub customization_patterns: Vec<String>,
    /// 额外内容变体规则列表（默认内置规则自动合并）。
    pub content_variant_rules: Vec<String>,
    /// 流媒体平台查找表（大写简称 -> 规范平台名）；`None` 使用内置流媒体表。
    pub streaming_platforms: Option<HashMap<String, String>>,
}

/// 持有全部预编译规则的不可变识别选项，可在多次标题/路径识别间安全共享。
#[derive(Clone)]
pub struct ParseOptions {
    /// 规范化后的全局自定义识别词原文（供按调用展开 `@global` 使用）。
    pub(crate) global_custom_words: Vec<String>,
    /// 预编译的全局自定义识别词引擎。
    pub(crate) default_words: Arc<PreparedWords>,
    /// 小写带点扩展名集合。
    pub(crate) media_exts: HashSet<String>,
    /// 视频扩展名（小写带点，字典序）；`None` 时选集用 `media_exts`。
    pub(crate) video_exts: Option<Vec<String>>,
    /// 编译后的发布组匹配正则。
    pub(crate) release_group_regex: Option<Regex>,
    /// 编译后的自定义占位符匹配正则。
    pub(crate) customization_regex: Option<Regex>,
    /// 预编译的内容变体规则。
    pub(crate) content_variant_rules: Arc<PreparedVariantRules>,
    /// 流媒体平台大写查找表。
    pub(crate) streaming_platforms: Arc<HashMap<String, String>>,
}

impl std::fmt::Debug for ParseOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParseOptions")
            .field("global_custom_words", &self.global_custom_words.len())
            .field("media_exts", &self.media_exts.len())
            .field(
                "has_release_group_regex",
                &self.release_group_regex.is_some(),
            )
            .field(
                "has_customization_regex",
                &self.customization_regex.is_some(),
            )
            .field("streaming_platforms", &self.streaming_platforms.len())
            .finish_non_exhaustive()
    }
}

/// 按完整配置值区分缓存条目，避免规则变更后错误命中旧编译结果。
#[derive(Clone, Eq, Hash, PartialEq)]
struct ParseOptionsKey {
    global_custom_words: Vec<String>,
    media_exts: Vec<String>,
    video_exts: Option<Vec<String>>,
    release_groups_pattern: String,
    customization_patterns: Vec<String>,
    content_variant_rules: Vec<String>,
    streaming_platforms: Vec<(String, String)>,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self::default_shared().as_ref().clone()
    }
}

impl ParseOptions {
    /// 与本选项使用同一份全局识别词的匹配器（Python `WordsMatcher()`）。
    #[must_use]
    pub fn words_matcher(&self) -> WordsMatcher {
        WordsMatcher::with_global_words(self.global_custom_words.clone())
    }

    /// 返回默认内置配置对应的共享解析选项（带内置扩展名、制作组与流媒体平台）。
    #[must_use]
    pub fn default_shared() -> Arc<Self> {
        static DEFAULT_OPTIONS: LazyLock<Arc<ParseOptions>> =
            LazyLock::new(|| ParseOptions::from_input(ParseOptionsInput::default()));
        Arc::clone(&DEFAULT_OPTIONS)
    }

    /// 返回完全空白的解析选项（无内置制作组/扩展名/流媒体平台，适合隔离单元测试）。
    #[must_use]
    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            global_custom_words: Vec::new(),
            default_words: Arc::new(PreparedWords::new(&[])),
            media_exts: HashSet::new(),
            video_exts: None,
            release_group_regex: None,
            customization_regex: None,
            content_variant_rules: Arc::new(PreparedVariantRules::new(&[])),
            streaming_platforms: Arc::new(HashMap::new()),
        })
    }

    /// 根据结构化输入构建或从缓存复用共享 [`ParseOptions`]。
    #[must_use]
    pub fn from_input(input: ParseOptionsInput) -> Arc<Self> {
        let global_custom_words = normalize_global_custom_words(&input.global_custom_words);
        let media_exts_vec: Vec<String> = match input.media_exts {
            Some(exts) => exts
                .into_iter()
                .map(|ext| ext.to_ascii_lowercase())
                .collect(),
            None => DEFAULT_MEDIA_EXTS
                .iter()
                .map(|&ext| ext.to_string())
                .collect(),
        };
        let video_exts: Option<Vec<String>> = input.video_exts.map(|exts| {
            let mut exts: Vec<String> = exts
                .into_iter()
                .map(|ext| ext.to_ascii_lowercase())
                .collect();
            exts.sort();
            exts.dedup();
            exts
        });
        let release_groups_pattern = if input.custom_release_groups.is_empty() {
            build_release_groups_pattern(None)
        } else {
            build_release_groups_pattern(Some(&input.custom_release_groups))
        };
        let customization_patterns = normalize_customization(&input.customization_patterns);
        let streaming_platforms = input
            .streaming_platforms
            .unwrap_or_else(|| StreamingPlatforms::lookup_map().clone());

        let mut sorted_platforms: Vec<(String, String)> = streaming_platforms
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        sorted_platforms.sort();

        let cache_key = ParseOptionsKey {
            global_custom_words: global_custom_words.clone(),
            media_exts: media_exts_vec.clone(),
            video_exts: video_exts.clone(),
            release_groups_pattern: release_groups_pattern.clone(),
            customization_patterns: customization_patterns.clone(),
            content_variant_rules: input.content_variant_rules.clone(),
            streaming_platforms: sorted_platforms,
        };

        let mut cache = PARSE_OPTIONS_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.get_cloned(&cache_key) {
            return cached;
        }

        let built = Arc::new(Self {
            default_words: PreparedWords::cached(&global_custom_words),
            global_custom_words,
            media_exts: media_exts_vec.into_iter().collect(),
            video_exts,
            release_group_regex: compile_release_group_regex(&release_groups_pattern),
            customization_regex: compile_customization_regex(&customization_patterns),
            content_variant_rules: Arc::new(PreparedVariantRules::new(
                &input.content_variant_rules,
            )),
            streaming_platforms: Arc::new(streaming_platforms),
        });
        cache.insert(cache_key, Arc::clone(&built));
        built
    }

    /// 视频扩展名（小写带点，按字典序；来自 `RMT_MEDIAEXT`）：给了 `video_exts` 时用它，否则用识别扩展名
    /// （未配置时为内置默认值）。
    #[must_use]
    pub fn media_extensions(&self) -> Vec<String> {
        if let Some(video) = &self.video_exts {
            return video.clone();
        }
        let mut exts: Vec<String> = self.media_exts.iter().cloned().collect();
        exts.sort();
        exts
    }

    /// 结合本次调用传入的临时 `custom_words` 展开 `@global` 并返回预编译识别词引擎。
    #[must_use]
    pub(crate) fn resolve_words(&self, custom_words: Option<&[String]>) -> Arc<PreparedWords> {
        let Some(custom) = custom_words.filter(|list| !list.is_empty()) else {
            return Arc::clone(&self.default_words);
        };
        let resolved = resolve_custom_words(Some(custom), &self.global_custom_words);
        PreparedWords::cached(&resolved)
    }
}
