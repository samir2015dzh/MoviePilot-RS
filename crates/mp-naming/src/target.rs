//! 整理目标路径（Python `TransHandler.plan_transfer` 中计算目标路径的部分、`__rename_subtitles`、
//! 原盘目录与特典判断）。
//!
//! 只计算预览所需的目标路径；源目录展开、覆盖策略与执行步骤属于整理状态机（#46/#47）。

use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_storage::fileitem::FileItem;
use regex::Regex;
use serde_json::Value;

use crate::Namer;
use crate::directory::get_media_root_path;
use crate::pypath;
use crate::rename::{RenameError, RenameRequest};

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|_| unreachable!())
}

fn fancy(pattern: &str) -> FancyRegex {
    FancyRegex::new(pattern).unwrap_or_else(|_| unreachable!())
}

static DISC: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(?:disc|disk|dvd|cd)[\s._-]*0*(\d{1,3})"));
static SEASON_DISC: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(?:^|[^A-Za-z0-9])S\d{1,3}D0*(\d{1,3})(?:[^A-Za-z0-9]|$)"));
static SPECIAL_EXTRA: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)(?:^|[\s_.\-\[【(])(NC(?:OP|ED)|NCOP|NCED|OP|ED|MENU|PV|CM|TRAILER|TV\s*SPOT|SP|OVA|OAD|EVENT|IV|INTERVIEW|LOGO|PRODUCER\s*LOGO|BEHIND\s*THE\s*SCENES|FEATURETTE)(?:\d*|[\s_.\-\]】)]|$)",
    )
});
static ZH_CN_SUB: LazyLock<FancyRegex> = LazyLock::new(|| {
    fancy(
        r"(?i)([.\[(\s](((zh[-_])?(cn|ch[si]|sg|sc))|zho?|chinese|(cn|ch[si]|sg|zho?)[-_&]?(cn|ch[si]|sg|zho?|eng|jap|ja|jpn)|eng[-_&]?(cn|ch[si]|sg|zho?)|(jap|ja|jpn)[-_&]?(cn|ch[si]|sg|zho?)|简[体中]?)[.\])\s])|([\x{4e00}-\x{9fa5}]{0,3}[中双][\x{4e00}-\x{9fa5}]{0,2}[字文语][\x{4e00}-\x{9fa5}]{0,3})|简体|简中|JPSC|sc_jp|(?<![a-z0-9])gb(?![a-z0-9])",
    )
});
static ZH_TW_SUB: LazyLock<FancyRegex> = LazyLock::new(|| {
    fancy(
        r"(?i)([.\[(\s](((zh[-_])?(hk|tw|cht|tc))|cht[-_&]?(cht|eng|jap|ja|jpn)|eng[-_&]?cht|(jap|ja|jpn)[-_&]?cht|繁[体中]?)[.\])\s])|繁体中[文字]|中[文字]繁体|繁体|JPTC|tc_jp|(?<![a-z0-9])big5(?![a-z0-9])",
    )
});
static JA_SUB: LazyLock<FancyRegex> = LazyLock::new(|| {
    fancy(
        r"(?i)([.\[(\s](ja-jp|jap|ja|jpn|(jap|ja|jpn)[-_&]?eng|eng[-_&]?(jap|ja|jpn))[.\])\s])|日本語|日語",
    )
});
static ENG_SUB: LazyLock<FancyRegex> = LazyLock::new(|| fancy(r"(?i)[.\[(\s]eng[.\])\s]"));

const IMAGE_SUFFIXES: &[&str] = &[".jpg", ".jpeg", ".png", ".webp"];

/// `__normalize_disc_folder_name`：`Disc1`、`disk 02`、`DVD-3`、`CD_004` 统一为 `Disc N`。
#[must_use]
pub fn normalize_disc_folder_name(value: Option<&str>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    let number: u32 = DISC.captures(value)?[1].parse().ok()?;
    Some(format!("Disc {number}"))
}

/// `__is_special_extra_file`：文件名带 NCOP/NCED/PV/SP/OVA 等特典标记。
#[must_use]
pub fn is_special_extra_file(name: &str) -> bool {
    SPECIAL_EXTRA.is_match(name)
}

fn search(pattern: &FancyRegex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

/// `__rename_subtitles`：按字幕文件名识别语言并在新文件名后追加语言（与默认字幕标记）。
#[must_use]
pub fn rename_subtitle(
    sub_name: &str,
    extension: &str,
    new_file: &str,
    default_sub: Option<&str>,
) -> String {
    let file_type = if search(&ZH_TW_SUB, sub_name) {
        ".zh-tw"
    } else if search(&ZH_CN_SUB, sub_name) {
        ".chi.zh-cn"
    } else if search(&JA_SUB, sub_name) {
        ".ja"
    } else if search(&ENG_SUB, sub_name) {
        ".eng"
    } else {
        ""
    };
    let is_default = matches!(
        (default_sub, file_type),
        (Some("zh-cn"), ".chi.zh-cn")
            | (Some("zh-tw"), ".zh-tw")
            | (Some("ja"), ".ja")
            | (Some("eng"), ".eng")
    );
    let tag = if is_default {
        format!(".default{file_type}")
    } else {
        file_type.to_owned()
    };
    let new_name = format!("{}{tag}.{extension}", pypath::stem(new_file));
    pypath::join(&pypath::parent(new_file), &new_name)
}

/// `__get_tv_bluray_dir_path`：电视剧原盘目录放到季目录下的 `Disc N`（取不到盘号时用源目录名）。
fn tv_bluray_dir_path(rendered: &str, item: &FileItem, meta: &MetaInfo) -> String {
    let mut disc = normalize_disc_folder_name(meta.part.as_deref());
    if disc.is_none() {
        let source_name = item
            .name
            .as_ref()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .or_else(|| item.path_str().map(pypath::name))
            .unwrap_or_default();
        disc = normalize_disc_folder_name(Some(&source_name))
            .or_else(|| {
                SEASON_DISC
                    .captures(&source_name)
                    .and_then(|c| c[1].parse::<u32>().ok())
                    .map(|n| format!("Disc {n}"))
            })
            .or(Some(source_name));
    }
    let disc = disc
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "Disc".into());
    pypath::join(&pypath::parent(rendered), &disc)
}

/// 目标路径计算的输入。
#[derive(Debug, Clone, Copy)]
pub struct TargetRequest<'a> {
    /// 源文件项。
    pub fileitem: &'a FileItem,
    /// 目标根目录。
    pub target_path: &'a str,
    /// 是否重命名。
    pub need_rename: bool,
    /// 是否通知。
    pub need_notify: bool,
    /// 当前季集详情。
    pub episodes: Option<&'a [Value]>,
}

/// 目标路径计算结果（Python `TransferPlanCheckpoint` 的预览字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct TargetPlan {
    /// 最终目标路径。
    pub final_target_path: String,
    /// 目标根目录。
    pub root_target_path: String,
    /// 跳过原因。
    pub skip_reason: Option<String>,
    /// 是否通知。
    pub need_notify: bool,
    /// 文件项目标（目录预览不展开，为空）。
    pub items: Vec<String>,
    /// 规范化季集后的元数据。
    pub meta: MetaInfo,
}

/// 目标路径计算失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// 拒绝整理（Python `TransferPlanningRejectedError`）。
    Rejected(String),
    /// 命名失败。
    Rename(RenameError),
}

impl std::fmt::Display for TargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(message) => f.write_str(message),
            Self::Rename(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for TargetError {}

impl From<RenameError> for TargetError {
    fn from(error: RenameError) -> Self {
        Self::Rename(error)
    }
}

fn invalid_format() -> TargetError {
    TargetError::Rename(RenameError::Invalid("重命名格式无效".into()))
}

impl Namer<'_> {
    /// `plan_transfer`（预览）：计算文件或目录的整理目标路径。
    pub fn plan_target(
        &self,
        meta: &MetaInfo,
        media: &MediaInfo,
        request: TargetRequest<'_>,
    ) -> Result<TargetPlan, TargetError> {
        let item = request.fileitem;
        let rename_format = self.settings.rename_format(media.media_type());
        let mut planning = meta.clone();
        let root = pypath::normalize(request.target_path);
        let name = item
            .name
            .as_ref()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let source_path = item.path_str();
        let is_tv = media.media_type() == Some(MediaType::Tv);
        let plan = |final_target: String, items: Vec<String>, planning: MetaInfo| TargetPlan {
            final_target_path: final_target,
            root_target_path: root.clone(),
            skip_reason: None,
            need_notify: request.need_notify,
            items,
            meta: planning,
        };
        let rename_request = RenameRequest {
            template_string: &rename_format,
            path: Some(&root),
            source_path,
            source_item: Some(item),
        };
        if item.is_dir() {
            let final_target = if request.need_rename {
                let context = self.naming_dict(&planning, media, None, None)?;
                let rendered = self.rename_path(rename_request, context)?;
                if is_tv {
                    tv_bluray_dir_path(&rendered, item, &planning)
                } else {
                    get_media_root_path(&rename_format, &rendered).ok_or_else(invalid_format)?
                }
            } else {
                pypath::join(&root, &name)
            };
            return Ok(plan(final_target, Vec::new(), planning));
        }
        if is_tv {
            if planning.begin_episode.is_none() {
                if is_special_extra_file(&name) {
                    return Ok(TargetPlan {
                        final_target_path: root.clone(),
                        root_target_path: root,
                        skip_reason: Some("未识别到文件集数，识别为特典/附加视频文件".into()),
                        need_notify: false,
                        items: Vec::new(),
                        meta: planning,
                    });
                }
                return Err(TargetError::Rejected("未识别到文件集数".into()));
            }
            planning.end_season = None;
            if planning.total_season != 0 {
                planning.total_season = 1;
            }
            if planning.total_episode > 2 {
                planning.total_episode = 1;
                planning.end_episode = None;
            }
        }
        let final_target = if request.need_rename {
            let extension = item
                .extension
                .as_ref()
                .map_or_else(|| "None".to_owned(), |e| e.to_string_lossy().into_owned());
            let file_ext = format!(".{extension}");
            let context = self.naming_dict(&planning, media, Some(&file_ext), request.episodes)?;
            let mut final_target = self.rename_path(rename_request, context)?;
            let lower_ext = file_ext.to_lowercase();
            if self.settings.subtitle_extensions.contains(&lower_ext) {
                final_target = rename_subtitle(
                    &name,
                    &extension,
                    &final_target,
                    self.settings.default_sub.as_deref(),
                );
            }
            let media_root =
                get_media_root_path(&rename_format, &final_target).ok_or_else(invalid_format)?;
            if item.extension.is_some() && IMAGE_SUFFIXES.contains(&lower_ext.as_str()) {
                final_target =
                    pypath::join(&media_root, &pypath::name(source_path.unwrap_or_default()));
            }
            final_target
        } else {
            pypath::join(&root, &name)
        };
        Ok(plan(final_target.clone(), vec![final_target], planning))
    }
}
