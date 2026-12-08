//! 媒体标题识别基础组件：自定义识别词、显式媒体标签、制作组、流媒体平台、自定义占位符与内容变体。
//!
//! 本 crate 负责 P2 识别子系统的纯函数实现，部分算法移植自上游
//! `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later），并与 Python 后端导出的
//! `contracts/corpus/recognition/` 基准语料逐条对拍。

pub mod cache;
pub mod cn2an;
pub mod customization;
pub mod identity;
pub mod regex;
pub mod release_group;
pub mod streaming;
pub mod variant;
pub mod words;

pub use customization::{
    CustomizationMatcher, compile_customization_regex, match_customization_with_regex,
    normalize_customization, normalize_customization_str,
};
pub use identity::{ExplicitMetaInfo, FindMetaInfoResult, MediaSource, MediaType, find_metainfo};
pub use release_group::{
    BUILTIN_RELEASE_GROUPS, ReleaseGroupsMatcher, build_release_groups_pattern,
    builtin_release_groups_pattern, compile_release_group_regex, match_release_group_with_regex,
};
pub use streaming::{BUILTIN_STREAMING_PLATFORMS, StreamingPlatforms};
pub use variant::{ContentVariantMatcher, PreparedVariantRules, match_content_variant};
pub use words::{
    GLOBAL_CUSTOM_WORDS_TOKEN, PreparedWords, WordsMatcher, WordsResult, calculate_episode_offset,
    is_global_custom_words_token, normalize_global_custom_words, resolve_custom_words,
};
