//! 订阅附加过滤（`filter_torrent` / `filter_torrent_reason`）与界面短标签规范化。
//!
//! 对齐 Python `app/domain/torrent.py`（`normalize_filter_pattern` /
//! `resolve_runtime_filter_pattern` / `normalize_filter_payload`）与
//! `app/application/torrent/download.py`（`TorrentHelper.filter_torrent_reason`）。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::engine::{SizeRange, parse_size_range, regex_search_ignorecase};
use crate::model::TorrentSnapshot;

/// 订阅附加过滤参数集合（对应 `filter_params` 字典）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtraFilterParams {
    /// 必须包含的正则表达式（匹配标题 + 副标题 + 标签 + 促销标签）。
    pub include: Option<String>,
    /// 必须排除的正则表达式（匹配标题 + 副标题 + 标签 + 促销标签）。
    pub exclude: Option<String>,
    /// 质量条件（支持界面短标签或自定义正则，匹配主标题）。
    pub quality: Option<String>,
    /// 分辨率条件（支持界面短标签或自定义正则，匹配主标题）。
    pub resolution: Option<String>,
    /// 特效条件（支持界面短标签或自定义正则，匹配主标题）。
    pub effect: Option<String>,
    /// 资源总大小范围（单位 MiB，格式 `a-b`、`>a`、`<a`；不除以集数）。
    pub size: Option<String>,
}

impl ExtraFilterParams {
    /// 判断全部附加条件是否均为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        [
            self.include.as_deref(),
            self.exclude.as_deref(),
            self.quality.as_deref(),
            self.resolution.as_deref(),
            self.effect.as_deref(),
            self.size.as_deref(),
        ]
        .into_iter()
        .all(|item| item.is_none_or(str::is_empty))
    }
}

/// 将质量、分辨率、特效的界面短标签展开为与 Web 端一致的等价正则表达式。
///
/// 仅对精确匹配已知短标签（忽略首尾空白与大小写）的输入展开；已展开正则或自定义正则原样返回。
#[must_use]
pub fn normalize_filter_pattern(field: &str, pattern: Option<&str>) -> Option<String> {
    let raw = pattern?;
    if raw.is_empty() {
        return Some(String::new());
    }
    let key = raw.trim().to_lowercase();
    let expanded = match field {
        "quality" => normalize_quality_alias(&key),
        "resolution" => normalize_resolution_alias(&key),
        "effect" => normalize_effect_alias(&key),
        _ => None,
    };
    Some(expanded.unwrap_or(raw).to_string())
}

/// 解析运行期种子标题匹配使用的正则表达式。
///
/// 在短标签展开基础上，将内置特效预设中的空白/点号边界放宽为非字母数字词边界，
/// 使标题首尾或括号/连字符分隔的 `HDR`、`SDR`、`DV` 均可命中，同时排除 `HDRip`、`DVD`。
#[must_use]
pub fn resolve_runtime_filter_pattern(field: &str, pattern: Option<&str>) -> Option<String> {
    let normalized = normalize_filter_pattern(field, pattern)?;
    if field == "effect"
        && let Some(runtime_override) = runtime_effect_override(&normalized)
    {
        return Some(runtime_override.to_string());
    }
    Some(normalized)
}

/// 复制并规范化字典中的 `quality`、`resolution`、`effect` 短标签，其余键值与 `None` 原样保留。
#[must_use]
pub fn normalize_filter_payload<S: std::hash::BuildHasher + Clone>(
    payload: &HashMap<String, Option<String>, S>,
) -> HashMap<String, Option<String>, S> {
    let mut normalized = payload.clone();
    for field in ["quality", "resolution", "effect"] {
        if let Some(Some(value)) = normalized.get(field)
            && !value.is_empty()
            && let Some(expanded) = normalize_filter_pattern(field, Some(value))
        {
            normalized.insert(field.to_string(), Some(expanded));
        }
    }
    normalized
}

/// 检查种子是否满足订阅附加过滤条件，全部满足返回 `true`。
#[must_use]
pub fn filter_torrent(torrent: &TorrentSnapshot, params: &ExtraFilterParams) -> bool {
    filter_torrent_reason(torrent, params).is_none()
}

/// 返回首个未满足的订阅附加过滤业务原因；全部满足时返回 `None`。
///
/// 检查顺序与 Python `TorrentHelper.filter_torrent_reason` 严格一致：
/// `include` → `exclude` → `quality` → `resolution` → `effect` → `size`。
#[must_use]
pub fn filter_torrent_reason(
    torrent: &TorrentSnapshot,
    params: &ExtraFilterParams,
) -> Option<String> {
    if params.is_empty() {
        return None;
    }
    let content = torrent.extra_filter_content();
    let title = torrent.title.as_deref().unwrap_or_default();
    let checks = [
        (
            "include",
            "包含",
            params.include.as_deref(),
            content.as_str(),
            true,
        ),
        (
            "exclude",
            "排除",
            params.exclude.as_deref(),
            content.as_str(),
            false,
        ),
        ("quality", "质量", params.quality.as_deref(), title, true),
        (
            "resolution",
            "分辨率",
            params.resolution.as_deref(),
            title,
            true,
        ),
        ("effect", "特效", params.effect.as_deref(), title, true),
    ];

    for (key, label, raw_opt, subject, expected) in checks {
        let Some(raw) = raw_opt.filter(|value| !value.is_empty()) else {
            continue;
        };
        let pattern =
            resolve_runtime_filter_pattern(key, Some(raw)).unwrap_or_else(|| raw.to_string());
        match regex_search_ignorecase(&pattern, subject) {
            Ok(matched) if matched == expected => {}
            Ok(_) => return Some(format!("不符合{label}条件：{raw}")),
            // 写错的条件一律按不满足处理：排除条件若当作没命中，会把用户不要的资源下载回来。
            Err(_) => return Some(format!("{label}条件不是有效的正则：{raw}")),
        }
    }

    size_filter_failure(torrent, params.size.as_deref())
}

/// 校验订阅附加过滤中的总大小范围（单位 MiB，未知格式放行）。
fn size_filter_failure(torrent: &TorrentSnapshot, size_range: Option<&str>) -> Option<String> {
    let range = size_range.filter(|value| !value.is_empty())?;
    let parsed = parse_size_range(range).ok()?;
    let outside = match parsed {
        SizeRange::Between(minimum, maximum) => torrent.size < minimum || torrent.size > maximum,
        SizeRange::Gte(minimum) => torrent.size < minimum,
        SizeRange::Lte(maximum) => torrent.size > maximum,
        SizeRange::Unknown => false,
    };
    outside.then(|| format!("资源大小不符合条件：{range}"))
}

fn normalize_quality_alias(key: &str) -> Option<&'static str> {
    match key {
        "蓝光原盘" | "藍光原盤" | "blu-ray original" | "bluray original" => {
            Some("Blu-?Ray.+VC-?1|Blu-?Ray.+AVC|UHD.+blu-?ray.+HEVC|MiniBD")
        }
        "remux" => Some("Remux"),
        "bluray" | "blu-ray" => Some("Blu-?Ray"),
        "uhd" => Some("UHD|UltraHD"),
        "web-dl" | "webdl" => Some("WEB-?DL|WEB-?RIP"),
        "hdtv" => Some("HDTV"),
        "h265" | "h.265" | "hevc" => Some("[Hx].?265|HEVC"),
        "h264" | "h.264" | "avc" => Some("[Hx].?264|AVC"),
        _ => None,
    }
}

fn normalize_resolution_alias(key: &str) -> Option<&'static str> {
    match key {
        "4k" => Some("4K|2160p|x2160"),
        "1080p" => Some("1080[pi]|x1080"),
        "720p" => Some("720[pi]|x720"),
        _ => None,
    }
}

fn normalize_effect_alias(key: &str) -> Option<&'static str> {
    match key {
        "杜比视界" | "杜比視界" | "dolby vision" | "dovi" | "dv" => {
            Some(r"Dolby[\s.]+Vision|DOVI|[\s.]+DV[\s.]+")
        }
        "杜比全景声" | "杜比全景聲" | "dolby atmos" | "atmos" => {
            Some(r"Dolby[\s.]*\+?Atmos|Atmos")
        }
        "hdr" => Some(r"[\s.]+HDR[\s.]+|HDR10|HDR10\+"),
        "sdr" => Some(r"[\s.]+SDR[\s.]+"),
        _ => None,
    }
}

fn runtime_effect_override(normalized: &str) -> Option<&'static str> {
    match normalized {
        r"Dolby[\s.]+Vision|DOVI|[\s.]+DV[\s.]+" => {
            Some(r"Dolby[\s.]+Vision|DOVI|(?<![A-Za-z0-9])DV(?![A-Za-z0-9])")
        }
        r"[\s.]+HDR[\s.]+|HDR10|HDR10\+" => {
            Some(r"(?<![A-Za-z0-9])HDR(?![A-Za-z0-9])|HDR10|HDR10\+")
        }
        r"[\s.]+SDR[\s.]+" => Some(r"(?<![A-Za-z0-9])SDR(?![A-Za-z0-9])"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ExtraFilterParams, filter_torrent_reason, normalize_filter_pattern,
        resolve_runtime_filter_pattern,
    };
    use crate::model::TorrentSnapshot;

    #[test]
    fn normalizes_ui_short_tags_and_preserves_custom_regex() {
        assert_eq!(
            normalize_filter_pattern("resolution", Some(" 4k ")).as_deref(),
            Some("4K|2160p|x2160")
        );
        assert_eq!(
            normalize_filter_pattern("quality", Some("WEB-DL.*H265")).as_deref(),
            Some("WEB-DL.*H265")
        );
        assert_eq!(
            resolve_runtime_filter_pattern("effect", Some("HDR")).as_deref(),
            Some(r"(?<![A-Za-z0-9])HDR(?![A-Za-z0-9])|HDR10|HDR10\+")
        );
    }

    #[test]
    fn filters_torrent_with_runtime_effect_boundaries() {
        let hdr_end = TorrentSnapshot {
            title: Some("Movie 1080p HDR".to_string()),
            ..TorrentSnapshot::default()
        };
        let hdrip = TorrentSnapshot {
            title: Some("Movie 1080p HDRip".to_string()),
            ..TorrentSnapshot::default()
        };
        let params = ExtraFilterParams {
            effect: Some("HDR".to_string()),
            ..ExtraFilterParams::default()
        };
        assert_eq!(filter_torrent_reason(&hdr_end, &params), None);
        assert_eq!(
            filter_torrent_reason(&hdrip, &params).as_deref(),
            Some("不符合特效条件：HDR")
        );
    }

    /// 写错的排除条件不能当作没有命中，否则会下载用户不要的资源。
    #[test]
    fn invalid_patterns_reject_everything() {
        let torrent = TorrentSnapshot {
            title: Some("Movie 1080p".to_string()),
            ..TorrentSnapshot::default()
        };
        for params in [
            ExtraFilterParams {
                exclude: Some("(HDR".to_string()),
                ..ExtraFilterParams::default()
            },
            ExtraFilterParams {
                include: Some("(1080p".to_string()),
                ..ExtraFilterParams::default()
            },
        ] {
            let reason = filter_torrent_reason(&torrent, &params).unwrap();
            assert!(reason.contains("不是有效的正则"), "{reason}");
        }
    }
}
