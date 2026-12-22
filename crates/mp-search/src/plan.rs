//! 搜索计划：目标媒体、关键词与缺集范围（Python `app/chain/search/plan.py`）。

use std::sync::Arc;

use mp_download::NoExists;
use mp_download::records::build_media_key;
use mp_download::submission::DownloadContext;
use mp_download::submission::context::{media_season, media_text};
use mp_filter::ExtraFilterParams;
use mp_media::text::{py_slice, truthy};
use mp_meta::{ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use serde_json::Value;

use crate::matching::{SeasonEpisodes, media_names};

/// 匹配后对候选施加的额外筛选。
pub type CandidateFilter = Arc<dyn Fn(Vec<DownloadContext>) -> Vec<DownloadContext> + Send + Sync>;

/// 搜索业务输入；媒体类型只在关键词和匹配策略中产生差异。
///
/// 检查点用的规则选择快照（Python `rule_groups_signature`）由订阅搜索（工单 #82）自行保存。
#[derive(Clone, Default)]
pub struct MediaSearchPlan {
    /// 已确定身份的目标媒体
    pub media: MediaInfo,
    /// 用户指定的搜索词；`None` 时由媒体名称生成
    pub keyword: Option<String>,
    /// 按媒体键和季号组织的缺失集数；`None` 表示未限制
    pub no_exists: Option<NoExists>,
    /// 限定的站点；空表示使用系统配置
    pub sites: Vec<i64>,
    /// 优先级过滤规则组；`None` 时使用系统配置
    pub rule_groups: Option<Vec<String>>,
    /// 按 `IMDb` 编号搜索（Python `area="imdbid"`）
    pub by_imdb_id: bool,
    /// 标题解析使用的自定义识别词
    pub custom_words: Vec<String>,
    /// 质量、分辨率等附加过滤条件
    pub filter_params: ExtraFilterParams,
    /// 额外筛选
    pub candidate_filter: Option<CandidateFilter>,
}

impl std::fmt::Debug for MediaSearchPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaSearchPlan")
            .field("media", &self.media.title())
            .field("keyword", &self.keyword)
            .field("sites", &self.sites)
            .field("rule_groups", &self.rule_groups)
            .field("by_imdb_id", &self.by_imdb_id)
            .field("candidate_filter", &self.candidate_filter.is_some())
            .finish_non_exhaustive()
    }
}

/// 媒体文本字段的非空值。
pub(crate) fn text(media: &MediaInfo, name: &str) -> Option<String> {
    media_text(media, name).filter(|value| !value.is_empty())
}

/// 规范化非 TMDB 影视输入的标题和季号（Python `_prepare_media_input`）。
pub fn prepare_media_input(media: &mut MediaInfo, options: &ParseOptions) {
    if truthy(media.get("tmdb_id")) {
        return;
    }
    let meta = parse_metainfo(
        &text(media, "title").unwrap_or_default(),
        None,
        None,
        options,
    );
    media.set("title", Value::String(meta.name()));
    if let Some(season) = meta.begin_season {
        media.set("season", Value::from(season));
    }
}

/// 别名为空时需要先识别详情（Python `_needs_media_details`）。
#[must_use]
pub fn needs_media_details(media: &MediaInfo) -> bool {
    !truthy(media.get("names"))
}

/// 本次搜索的季集范围；`None` 表示不限制。
#[must_use]
pub fn season_episodes(media: &MediaInfo, no_exists: Option<&NoExists>) -> Option<SeasonEpisodes> {
    let identity = media.identity();
    let key = build_media_key(
        identity.as_ref().map(|(source, _)| source.as_str()),
        identity.as_ref().map(|(_, id)| id.as_str()),
    );
    if let Some(seasons) = no_exists
        .and_then(|all| all.get(&key))
        .filter(|seasons| !seasons.is_empty())
    {
        return Some(
            seasons
                .iter()
                .map(|(season, missing)| (*season, missing.episodes.clone()))
                .collect(),
        );
    }
    // 目标已绑定具体季时只搜索该季，避免返回其他季资源。
    media_season(media).map(|season| SeasonEpisodes::from([(season, Vec::new())]))
}

/// 依次尝试的关键词：显式关键词只用它自己，否则为去重去空的各语言名称，数量受 `max_names` 限制。
#[must_use]
pub fn keywords(media: &MediaInfo, keyword: Option<&str>, max_names: i64) -> Vec<String> {
    if let Some(keyword) = keyword.filter(|keyword| !keyword.is_empty()) {
        return vec![keyword.to_owned()];
    }
    let mut out: Vec<String> = Vec::new();
    let names = text(media, "title")
        .into_iter()
        .chain(media_names(media))
        .chain(
            [
                "original_title",
                "en_title",
                "hk_title",
                "tw_title",
                "sg_title",
            ]
            .into_iter()
            .filter_map(|field| text(media, field)),
        );
    for name in names {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if max_names == 0 {
        out
    } else {
        py_slice(&out, 0, max_names)
    }
}
