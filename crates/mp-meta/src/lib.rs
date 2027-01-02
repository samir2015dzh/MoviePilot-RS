//! 媒体标题与路径识别引擎：标题解析、路径多级合并、自定义识别词、显式媒体标签、制作组、
//! 流媒体平台、自定义占位符与内容变体。
//!
//! 本 crate 负责 P2 识别子系统的纯函数实现，核心算法移植自上游
//! `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）并补齐 Python 参考解析器的带年份季目录、
//! 圆括号 TMDB 标签、日式番剧「第N期」修正与全部 17 个派生属性，与
//! `contracts/corpus/recognition/` 基准语料逐条对拍。

pub mod anime;
pub mod cache;
pub mod cn2an;
pub mod customization;
pub mod identity;
pub mod model;
pub mod options;
pub mod parser;
pub mod patterns;
pub mod pinyin;
pub mod regex;
pub mod release_group;
pub mod streaming;
pub mod subtitle;
pub mod variant;
pub mod video;
pub mod words;

pub use customization::{
    CustomizationMatcher, compile_customization_regex, match_customization_with_regex,
    normalize_customization, normalize_customization_str, try_compile_customization_regex,
};
pub use identity::{ExplicitMetaInfo, FindMetaInfoResult, MediaSource, MediaType, find_metainfo};
pub use model::{MetaDerived, MetaInfo, MetaKind};
pub use options::{DEFAULT_MEDIA_EXTS, ParseOptions, ParseOptionsInput};
pub use parser::{
    clear_parsed_title_for_parent_merge, disc_number, is_anime, parse_metainfo,
    parse_metainfo_path, should_use_parent_title_for_file_stem,
};
pub use release_group::{
    BUILTIN_RELEASE_GROUPS, ReleaseGroupsMatcher, build_release_groups_pattern,
    builtin_release_groups_pattern, compile_release_group_regex, match_release_group_with_regex,
    try_compile_release_group_regex,
};
pub use streaming::{BUILTIN_STREAMING_PLATFORMS, StreamingPlatforms};
pub use subtitle::refine_subtitle_period_episode;
pub use variant::{
    ContentVariantMatcher, PreparedVariantRules, match_content_variant, split_variant_rule,
    variant_pattern_error,
};
pub use words::{
    CustomWordParts, GLOBAL_CUSTOM_WORDS_TOKEN, PreparedWords, WordsMatcher, WordsResult,
    calculate_episode_offset, custom_word_parts, is_global_custom_words_token,
    normalize_global_custom_words, resolve_custom_words,
};
