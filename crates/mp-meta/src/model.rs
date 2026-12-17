//! 媒体识别输出模型（[`MetaInfo`]）及其 17 个派生属性与合并/季集操作。
//!
//! 语义对齐 Python `app/domain/meta/metabase.py::MetaBase` 与 `MetaInfoSnapshot`。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::cn2an::is_chinese_char;
use crate::identity::{MediaSource, MediaType};
use crate::patterns::VIDEO_BIT_RE;

/// 识别分支类型，区分普通影视解析（`video`）与动漫解析（`anime`）。
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetaKind {
    /// 普通影视（`MetaVideo`）。
    #[default]
    Video,
    /// 动漫（`MetaAnime`）。
    Anime,
}

impl MetaKind {
    /// 返回与 `MetaInfoSnapshot.kind` 一致的小写字符串标识。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Anime => "anime",
        }
    }
}

/// [`MetaInfo`] 的 17 个只读派生属性快照，字段名与 `contracts/corpus/recognition/` 中 `derived` 一一对应。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MetaDerived {
    /// 首选展示名称（纯中文 `cn_name` 优先，其次 `en_name`，最后混合 `cn_name`）。
    pub name: String,
    /// 季范围字符串（如 `S01`、`S01-S03`）；电视剧未标季号时默认返回 `S01`。
    pub season: String,
    /// 显式季范围字符串；未识别到季号时即使为电视剧也返回空字符串。
    pub sea: String,
    /// 起始季序号数字字符串；电视剧未标季号时返回 `"1"`。
    pub season_seq: String,
    /// 覆盖季号列表；电视剧未标季号时返回 `[1]`。
    pub season_list: Vec<i64>,
    /// 集范围字符串（如 `E01`、`E01-E12`）。
    pub episode: String,
    /// 覆盖集号列表；存在离散集号时保留断档。
    pub episode_list: Vec<i64>,
    /// 集并列表达（如 `E01E02`，空集时与 Python `MetaBase.episodes` 一致返回 `"E"`）。
    pub episodes: String,
    /// 集序号或起止范围表达（如 `"1"`、`"1-12"`）。
    pub episode_seqs: String,
    /// 起始集序号字符串。
    pub episode_seq: String,
    /// 电视剧季集组合字符串（如 `S01 E02`、`S01`）。
    pub season_episode: String,
    /// 资源类型+特效+分辨率组合字符串。
    pub resource_term: String,
    /// 资源类型+特效组合字符串（不含分辨率）。
    pub edition: String,
    /// 发布组/字幕组字符串（空则为 `""`）。
    pub release_group: String,
    /// 视频编码字符串（空则为 `""`）。
    pub video_term: String,
    /// 音频编码字符串（空则为 `""`）。
    pub audio_term: String,
    /// 帧率数值（0 视为 `None`）。
    pub frame_rate: Option<i64>,
}

/// 媒体标题与路径识别结果。
///
/// 完整保留 Python `MetaBase` / `MetaInfoSnapshot` 的字段契约，
/// 并提供与 Python 等价的 17 个派生属性、季集写入/判断和父目录合并能力。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MetaInfo {
    /// 解析分支类型（`video` / `anime`）。
    pub kind: MetaKind,
    /// 输入是否被判定为带媒体后缀的文件。
    pub isfile: bool,
    /// 未经识别词处理的原始输入标题。
    pub title: String,
    /// 应用识别词与剥离显式标签/扩展名后的解析用标题。
    pub org_string: Option<String>,
    /// 副标题文本（去除首尾空白后非空时保留）。
    pub subtitle: Option<String>,
    /// 识别出的媒体类型（电影/电视剧/系列/未知）。
    #[serde(rename = "type")]
    pub media_type: MediaType,
    /// 识别出的中文名。
    pub cn_name: Option<String>,
    /// 识别出的英文名。
    pub en_name: Option<String>,
    /// 未应用识别词时识别出的片名。
    pub original_name: Option<String>,
    /// 识别出的年份字符串。
    pub year: Option<String>,
    /// 识别出的总季数，未识别时为 `0`。
    pub total_season: i64,
    /// 识别范围的起始季号。
    pub begin_season: Option<i64>,
    /// 识别范围的结束季号。
    pub end_season: Option<i64>,
    /// 识别出的总集数，未识别时为 `0`。
    pub total_episode: i64,
    /// 识别范围的起始集号。
    pub begin_episode: Option<i64>,
    /// 识别范围的结束集号。
    pub end_episode: Option<i64>,
    /// 分段或光盘标记（如 `Part1`、`CD1`、`Disc1`）。
    pub part: Option<String>,
    /// 资源载体/片源类型（如 `BluRay`、`WEB-DL`）。
    pub resource_type: Option<String>,
    /// 画面或发行特效（如 `HDR`、`DV`、`DoVi`）。
    pub resource_effect: Option<String>,
    /// 分辨率标记（如 `2160p`、`1080p`、`4k`）。
    pub resource_pix: Option<String>,
    /// 发布组或字幕组名称。
    pub resource_team: Option<String>,
    /// 自定义占位符匹配结果。
    pub customization: Option<String>,
    /// 独立内容变体标识（正片为 `None`）。
    pub content_variant: Option<String>,
    /// 流媒体平台名称。
    pub web_source: Option<String>,
    /// 视频编码（如 `H265`、`HEVC`、`x264`）。
    pub video_encode: Option<String>,
    /// 视频位深（如 `10bit`、`8bit`）。
    pub video_bit: Option<String>,
    /// 音频编码（如 `AAC`、`DDP 5.1`、`TrueHD 7.1 Atmos`）。
    pub audio_encode: Option<String>,
    /// 实际命中的识别词原文列表，保持应用顺序。
    pub apply_words: Vec<String>,
    /// 媒体主身份来源，与 `media_id` 成对使用。
    pub media_source: Option<MediaSource>,
    /// 媒体主身份原生 ID，与 `media_source` 成对使用。
    pub media_id: Option<String>,
    /// 显式指定的剧集组 ID。
    pub episode_group: Option<String>,
    /// 视频帧率（纯整数，如 `60`、`120`）。
    pub fps: Option<i64>,
    /// 种子/文件解析出的离散集号；非空时 [`Self::episode_list`] 原样返回而不填补中间断档。
    #[serde(skip)]
    explicit_episodes: Option<Vec<i64>>,
    /// 内部状态：副标题是否已提供季集信息。
    #[serde(skip)]
    pub(crate) subtitle_flag: bool,
}

impl MetaInfo {
    /// 按基础输入构造初始识别对象（对应 Python `MetaBase.__init__`）。
    #[must_use]
    pub fn new(kind: MetaKind, title: &str, subtitle: Option<&str>, isfile: bool) -> Self {
        if title.is_empty() {
            return Self {
                kind,
                ..Self::default()
            };
        }
        Self {
            kind,
            org_string: Some(title.trim().to_string()),
            subtitle: subtitle
                .filter(|value| !value.is_empty())
                .map(|value| value.trim().to_string()),
            isfile,
            ..Self::default()
        }
    }

    /// 返回首选展示名称：纯中文 `cn_name` 优先，其次 `en_name`，最后混合 `cn_name`。
    #[must_use]
    pub fn name(&self) -> String {
        if let Some(cn_name) = self.cn_name.as_deref().filter(|value| !value.is_empty())
            && is_all_chinese(cn_name)
        {
            return cn_name.to_string();
        }
        if let Some(en_name) = self.en_name.as_deref().filter(|value| !value.is_empty()) {
            return en_name.to_string();
        }
        if let Some(cn_name) = self.cn_name.as_deref().filter(|value| !value.is_empty()) {
            return cn_name.to_string();
        }
        String::new()
    }

    /// 返回非空首选名称的 `Option` 形式，供内部解析与合并逻辑使用。
    #[must_use]
    pub(crate) fn name_opt(&self) -> Option<String> {
        let name = self.name();
        (!name.is_empty()).then_some(name)
    }

    /// 按 Python `MetaBase.name` setter 语义设置名称。
    pub fn set_name(&mut self, name: &str) {
        if is_all_chinese(name) {
            self.cn_name = Some(name.to_string());
        } else {
            self.en_name = Some(name.to_string());
            self.cn_name = None;
        }
    }

    /// 返回季范围字符串（如 `S01`、`S01-S03`）；电视剧未标季号时返回 `S01`。
    #[must_use]
    pub fn season(&self) -> String {
        match (self.begin_season, self.end_season) {
            (Some(begin), Some(end)) => format!("S{}-S{}", pad_two(begin), pad_two(end)),
            (Some(begin), None) => format!("S{}", pad_two(begin)),
            (None, _) if self.media_type == MediaType::Tv => "S01".to_string(),
            (None, _) => String::new(),
        }
    }

    /// 返回显式季范围字符串；未识别到季号时返回空字符串。
    #[must_use]
    pub fn sea(&self) -> String {
        if self.begin_season.is_some() {
            self.season()
        } else {
            String::new()
        }
    }

    /// 返回起始季序号字符串；电视剧未标季号时返回 `"1"`。
    #[must_use]
    pub fn season_seq(&self) -> String {
        if let Some(begin) = self.begin_season {
            begin.to_string()
        } else if self.media_type == MediaType::Tv {
            "1".to_string()
        } else {
            String::new()
        }
    }

    /// 返回覆盖的季号列表；电视剧未标季号时返回 `[1]`。
    #[must_use]
    pub fn season_list(&self) -> Vec<i64> {
        match (self.begin_season, self.end_season) {
            (None, _) if self.media_type == MediaType::Tv => vec![1],
            (None, _) => Vec::new(),
            (Some(begin), Some(end)) => (begin..=end).collect(),
            (Some(begin), None) => vec![begin],
        }
    }

    /// 返回集范围字符串（如 `E01`、`E01-E12`）。
    #[must_use]
    pub fn episode(&self) -> String {
        match (self.begin_episode, self.end_episode) {
            (Some(begin), Some(end)) => format!("E{}-E{}", pad_two(begin), pad_two(end)),
            (Some(begin), None) => format!("E{}", pad_two(begin)),
            (None, _) => String::new(),
        }
    }

    /// 返回覆盖的集号列表；若已通过 [`Self::set_episode_list`] 设置离散集号则原样返回。
    #[must_use]
    pub fn episode_list(&self) -> Vec<i64> {
        if let Some(explicit) = self.explicit_episodes.as_ref() {
            return explicit.clone();
        }
        match (self.begin_episode, self.end_episode) {
            (None, _) => Vec::new(),
            (Some(begin), Some(end)) => (begin..=end).collect(),
            (Some(begin), None) => vec![begin],
        }
    }

    /// 返回集的并列表达（如 `E01E02`；空集时与 Python 一致返回 `"E"`）。
    #[must_use]
    pub fn episodes(&self) -> String {
        let joined = self
            .episode_list()
            .into_iter()
            .map(pad_two)
            .collect::<Vec<_>>()
            .join("E");
        format!("E{joined}")
    }

    /// 返回单文件单集/多集的集序号表达（如 `"1"`、`"1-12"`）。
    #[must_use]
    pub fn episode_seqs(&self) -> String {
        let episodes = self.episode_list();
        match episodes.as_slice() {
            [] => String::new(),
            [only] => only.to_string(),
            [first, .., last] => format!("{first}-{last}"),
        }
    }

    /// 返回起始集序号字符串。
    #[must_use]
    pub fn episode_seq(&self) -> String {
        self.episode_list()
            .first()
            .map(ToString::to_string)
            .unwrap_or_default()
    }

    /// 返回电视剧季集组合字符串（非电视剧返回空字符串）。
    #[must_use]
    pub fn season_episode(&self) -> String {
        if self.media_type != MediaType::Tv {
            return String::new();
        }
        let season = self.season();
        let episode = self.episode();
        match (season.is_empty(), episode.is_empty()) {
            (false, false) => format!("{season} {episode}"),
            (false, true) => season,
            (true, false) => episode,
            (true, true) => String::new(),
        }
    }

    /// 返回资源类型字符串（含分辨率）。
    #[must_use]
    pub fn resource_term(&self) -> String {
        let mut parts = Vec::with_capacity(3);
        if let Some(value) = self
            .resource_type
            .as_deref()
            .filter(|item| !item.is_empty())
        {
            parts.push(value);
        }
        if let Some(value) = self
            .resource_effect
            .as_deref()
            .filter(|item| !item.is_empty())
        {
            parts.push(value);
        }
        if let Some(value) = self.resource_pix.as_deref().filter(|item| !item.is_empty()) {
            parts.push(value);
        }
        parts.join(" ")
    }

    /// 返回资源版本字符串（不含分辨率）。
    #[must_use]
    pub fn edition(&self) -> String {
        let mut parts = Vec::with_capacity(2);
        if let Some(value) = self
            .resource_type
            .as_deref()
            .filter(|item| !item.is_empty())
        {
            parts.push(value);
        }
        if let Some(value) = self
            .resource_effect
            .as_deref()
            .filter(|item| !item.is_empty())
        {
            parts.push(value);
        }
        parts.join(" ")
    }

    /// 返回发布组/字幕组字符串。
    #[must_use]
    pub fn release_group(&self) -> String {
        self.resource_team.clone().unwrap_or_default()
    }

    /// 返回视频编码字符串。
    #[must_use]
    pub fn video_term(&self) -> String {
        self.video_encode.clone().unwrap_or_default()
    }

    /// 返回音频编码字符串。
    #[must_use]
    pub fn audio_term(&self) -> String {
        self.audio_encode.clone().unwrap_or_default()
    }

    /// 返回帧率数值（未识别或为 0 时返回 `None`）。
    #[must_use]
    pub fn frame_rate(&self) -> Option<i64> {
        self.fps.filter(|&value| value != 0)
    }

    /// 一次性计算全部 17 个派生字段快照。
    #[must_use]
    pub fn derived(&self) -> MetaDerived {
        MetaDerived {
            name: self.name(),
            season: self.season(),
            sea: self.sea(),
            season_seq: self.season_seq(),
            season_list: self.season_list(),
            episode: self.episode(),
            episode_list: self.episode_list(),
            episodes: self.episodes(),
            episode_seqs: self.episode_seqs(),
            episode_seq: self.episode_seq(),
            season_episode: self.season_episode(),
            resource_term: self.resource_term(),
            edition: self.edition(),
            release_group: self.release_group(),
            video_term: self.video_term(),
            audio_term: self.audio_term(),
            frame_rate: self.frame_rate(),
        }
    }

    /// 从标题或编码文本中提取视频位深标签（如 `"10bit"`）。
    #[must_use]
    pub fn extract_video_bit(value: &str) -> Option<String> {
        if value.is_empty() {
            return None;
        }
        VIDEO_BIT_RE
            .captures(value)
            .and_then(|cap| cap.name("bit"))
            .map(|item| format!("{}bit", item.as_str()))
    }

    /// 判断当前识别结果是否覆盖指定单季（未标季数按第 1 季处理）。
    #[must_use]
    pub fn is_in_season(&self, season: i64) -> bool {
        let begin_season = self.begin_season.unwrap_or(1);
        if let Some(end_season) = self.end_season {
            begin_season <= season && season <= end_season
        } else {
            season == begin_season
        }
    }

    /// 判断当前识别结果是否覆盖指定季列表中的全部季号。
    #[must_use]
    pub fn is_in_seasons(&self, seasons: &[i64]) -> bool {
        seasons.iter().all(|&season| self.is_in_season(season))
    }

    /// 判断当前识别结果是否覆盖指定单集。
    #[must_use]
    pub fn is_in_episode(&self, episode: i64) -> bool {
        let Some(begin_episode) = self.begin_episode else {
            return false;
        };
        if let Some(end_episode) = self.end_episode {
            begin_episode <= episode && episode <= end_episode
        } else {
            episode == begin_episode
        }
    }

    /// 判断当前识别结果是否覆盖指定集列表中的全部集号。
    #[must_use]
    pub fn is_in_episodes(&self, episodes: &[i64]) -> bool {
        if self.begin_episode.is_none() {
            return episodes.is_empty();
        }
        episodes.iter().all(|&episode| self.is_in_episode(episode))
    }

    /// 设置单个季号。
    pub fn set_season(&mut self, season: i64) {
        self.begin_season = Some(season);
        self.end_season = None;
    }

    /// 根据季列表更新起止季号。
    pub fn set_seasons(&mut self, seasons: &[i64]) {
        match seasons {
            [] => {}
            [only] => {
                self.begin_season = Some(*only);
                self.end_season = None;
            }
            [first, .., last] => {
                self.begin_season = Some(*first);
                self.end_season = Some(*last);
            }
        }
    }

    /// 离散集号缓存（Python `MetaBase._explicit_episodes`）；`None` 表示按起止集号推导。
    #[must_use]
    pub fn explicit_episodes(&self) -> Option<&[i64]> {
        self.explicit_episodes.as_deref()
    }

    /// 原样写入离散集号缓存（Python 从持久快照 `setattr(meta, "_explicit_episodes", value)`），
    /// 不改动起止集号与总集数。
    pub fn set_explicit_episodes(&mut self, episodes: Option<Vec<i64>>) {
        self.explicit_episodes = episodes;
    }

    /// 设置单个集号并清除离散集号缓存。
    pub fn set_episode(&mut self, episode: i64) {
        self.explicit_episodes = None;
        self.begin_episode = Some(episode);
        self.end_episode = None;
    }

    /// 设置连续起止集数并在两端均有效时更新总集数（0 不覆盖当前值）。
    pub fn set_episodes(&mut self, begin: i64, end: i64) {
        self.explicit_episodes = None;
        if begin != 0 {
            self.begin_episode = Some(begin);
        }
        if end != 0 {
            self.end_episode = Some(end);
        }
        if let (Some(b), Some(e)) = (self.begin_episode, self.end_episode)
            && b != 0
            && e != 0
        {
            self.total_episode = (e - b) + 1;
        }
    }

    /// 按真实解析出的集号列表写入离散集号，去重排序并保留断档。
    pub fn set_episode_list(&mut self, episodes: &[i64]) {
        let normalized: Vec<i64> = episodes
            .iter()
            .copied()
            .filter(|&ep| ep > 0)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let [first, ..] = normalized.as_slice() else {
            return;
        };
        self.begin_episode = Some(*first);
        self.end_episode = (normalized.len() > 1)
            .then(|| normalized.last().copied())
            .flatten();
        self.total_episode = i64::try_from(normalized.len()).unwrap_or(i64::MAX);
        self.explicit_episodes = Some(normalized);
    }

    /// 用父目录等补充识别结果补齐当前缺失字段，保持媒体身份来源与 ID 成对原子继承。
    pub fn merge(&mut self, source: &Self) {
        if self.media_type == MediaType::Unknown && source.media_type != MediaType::Unknown {
            self.media_type = source.media_type;
        }
        if self.name_opt().is_none() {
            self.cn_name.clone_from(&source.cn_name);
            self.en_name.clone_from(&source.en_name);
        }
        if self.original_name.as_deref().is_none_or(str::is_empty) {
            self.original_name.clone_from(&source.original_name);
        }
        if self.year.as_deref().is_none_or(str::is_empty) {
            self.year.clone_from(&source.year);
        }
        if self.media_type == MediaType::Tv && self.begin_season.is_none() {
            self.begin_season = source.begin_season;
            self.end_season = source.end_season;
            self.total_season = source.total_season;
        }
        if self.media_type == MediaType::Tv && self.begin_episode.is_none() {
            self.begin_episode = source.begin_episode;
            self.end_episode = source.end_episode;
            self.total_episode = source.total_episode;
            self.explicit_episodes.clone_from(&source.explicit_episodes);
        }
        fill_option(&mut self.resource_type, source.resource_type.as_deref());
        fill_option(&mut self.resource_pix, source.resource_pix.as_deref());
        fill_option(&mut self.resource_team, source.resource_team.as_deref());
        fill_option(&mut self.customization, source.customization.as_deref());
        fill_option(&mut self.content_variant, source.content_variant.as_deref());
        fill_option(&mut self.resource_effect, source.resource_effect.as_deref());
        fill_option(&mut self.web_source, source.web_source.as_deref());
        fill_option(&mut self.video_encode, source.video_encode.as_deref());
        fill_option(&mut self.video_bit, source.video_bit.as_deref());
        fill_option(&mut self.audio_encode, source.audio_encode.as_deref());
        fill_option(&mut self.part, source.part.as_deref());
        fill_option(&mut self.episode_group, source.episode_group.as_deref());
        if self.fps.is_none_or(|value| value == 0) {
            self.fps = source.fps;
        }
        // 来源与 ID 构成同一主身份，仅当两者均有效时才作为整体保留或继承。
        let self_valid = self.media_source.is_some()
            && self
                .media_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty() && id.trim() != "0");
        if !self_valid {
            let source_valid = source.media_source.is_some()
                && source
                    .media_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty() && id.trim() != "0");
            if source_valid {
                self.media_source = source.media_source;
                self.media_id.clone_from(&source.media_id);
            } else {
                self.media_source = None;
                self.media_id = None;
            }
        }
    }
}

/// 若目标字段为空（`None` 或空字符串）则复制来源字段。
fn fill_option(target: &mut Option<String>, source: Option<&str>) {
    if target.as_deref().is_none_or(str::is_empty) {
        *target = source.map(str::to_string);
    }
}

/// 判断字符串是否全部由中文字符或 ASCII 空格构成（与 Python `text.is_all_chinese` 一致）。
#[must_use]
pub(crate) fn is_all_chinese(value: &str) -> bool {
    value.chars().all(|ch| ch == ' ' || is_chinese_char(ch))
}

/// 判断字符串是否包含至少一个中文字符。
#[must_use]
pub(crate) fn is_chinese(value: &str) -> bool {
    value.chars().any(is_chinese_char)
}

/// 将整数格式化为至少两位的零填充字符串（等价于 Python `str(n).rjust(2, "0")`）。
fn pad_two(value: i64) -> String {
    let text = value.to_string();
    if text.len() >= 2 {
        text
    } else {
        format!("0{text}")
    }
}
