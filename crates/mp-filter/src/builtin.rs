//! 35 条内置过滤规则定义（逐项对齐 Python `app/application/rules.py::BUILTIN_RULE_SET`）。

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::LazyLock;

use crate::model::{RuleMatcher, RuleSpec};

/// 超高清分辨率的写法。
macro_rules! uhd_resolution {
    () => {
        r"2160[pi]|x2160|(?:3840|4096)\s*[x×*]\s*2160"
    };
}

/// 标着低分辨率、又没有超高清分辨率或原盘标记的，是 4K 源的压制版。
const LOW_RESOLUTION: &str = concat!(
    r"\A(?![\s\S]*(?:",
    uhd_resolution!(),
    r"|(?:^|[^A-Za-z0-9])BD(?:66|100)(?:[^A-Za-z0-9]|$)))",
    r"[\s\S]*(?:^|[^A-Za-z0-9])(?:1080[pi]|x1080|720[pi]|x720|576[pi]|480[pi])(?:[^A-Za-z0-9]|$)"
);

static BUILTIN_RULES: LazyLock<HashMap<String, RuleSpec>> = LazyLock::new(build_builtin_rule_set);

/// 返回只读内置过滤规则集（共 35 条内置规则）。
#[must_use]
pub fn builtin_rule_set() -> &'static HashMap<String, RuleSpec> {
    &BUILTIN_RULES
}

/// 构造包含全部 35 条内置规则与可选自定义覆盖规则的 [`RuleMatcher`]。
///
/// 自定义规则若与内置规则 ID 冲突，以自定义规则为准（对齐 Python `FilterModule.__init_custom_rules`）。
#[must_use]
pub fn build_rule_matcher<S: BuildHasher>(
    custom_rules: &HashMap<String, RuleSpec, S>,
) -> RuleMatcher {
    let mut merged = builtin_rule_set().clone();
    for (id, spec) in custom_rules {
        if !id.is_empty() {
            merged.insert(id.clone(), spec.clone());
        }
    }
    RuleMatcher::new(merged)
}

fn include_rule(patterns: &[&str]) -> RuleSpec {
    RuleSpec {
        includes: patterns.iter().map(|&item| item.to_string()).collect(),
        ..RuleSpec::default()
    }
}

/// 只看主标题与站点标签（副标题可能在介绍母盘、花絮或其他版本），并排除低分辨率压制（官方 aea3b9c19）。
fn uhd_rule(patterns: &[&str]) -> RuleSpec {
    RuleSpec {
        excludes: vec![LOW_RESOLUTION.to_owned()],
        match_fields: vec!["title".to_owned(), "labels".to_owned()],
        ..include_rule(patterns)
    }
}

fn build_builtin_rule_set() -> HashMap<String, RuleSpec> {
    let mut map = HashMap::with_capacity(35);

    // 蓝光原盘
    map.insert(
        "BLU".to_string(),
        RuleSpec {
            includes: vec![
                r"(?i)(\bBlu-?Ray\b.*\b(?:VC-?1|AVC|MPEG-?2)\b|\b(?:UHD|4K|2160p)\b(?:.*Blu-?Ray)?.*\b(?:HEVC|H\.?265)\b|\bBlu-?Ray\b.*\b(?:UHD|4K|2160p)\b.*\b(?:HEVC|H\.?265)\b|\b(?:COMPLETE|FULL)\b.*\b(?:(?:UHD|4K|2160p)\b.*)?Blu-?Ray\b|\b(BD25|BD50|BD66|BD100|BDMV|MiniBD)\b)".to_string(),
            ],
            excludes: vec![
                r"(?i)(\b[XH]\.?264\b|\b[XH]\.?265\b|\bWEB-?DL\b|\bWEB-?RIP\b|\bHDTV(?:RIP)?\b|\bREMUX\b|\bBDRip\b|\bBRRip\b|\bHDRip\b|\bENCODE\b|\b(?<!WEB-|HDTV)RIP\b)".to_string(),
            ],
            ..RuleSpec::default()
        },
    );

    // 分辨率
    map.insert(
        "4K".to_string(),
        uhd_rule(&[uhd_resolution!(), r"4k(?<![0-9]4k)(?!bps|hz)"]),
    );
    map.insert("1080P".to_string(), include_rule(&[r"1080[pi]|x1080"]));
    map.insert("720P".to_string(), include_rule(&[r"720[pi]|x720"]));

    // 中字
    map.insert(
        "CNSUB".to_string(),
        RuleSpec {
            includes: vec![
                concat!(
                    r"[中国國繁简](/|\s|\\|\|)?[繁简英粤]|[英简繁](/|\s|\\|\|)?[中繁简]",
                    r"|繁體|简体|[中国國][字配]|国语|國語|中文|中字|简日|繁日|简繁|繁体",
                    r"|([\s,.-\[])(chs|cht)(|[\s,.-\]])",
                    r"|(?<![a-z0-9])(?<!\d\s)(gb|big5)(?![a-z0-9])",
                )
                .to_string(),
            ],
            tmdb: HashMap::from([("original_language".to_string(), "zh,cn".to_string())]),
            ..RuleSpec::default()
        },
    );

    // 官种
    map.insert(
        "GZ".to_string(),
        RuleSpec {
            includes: vec!["官方".to_string(), "官种".to_string(), "官组".to_string()],
            match_fields: vec!["labels".to_string()],
            ..RuleSpec::default()
        },
    );

    // 特效字幕、来源、编码、画面/音效特效
    map.insert("SPECSUB".to_string(), include_rule(&["特效"]));
    map.insert("BLURAY".to_string(), include_rule(&[r"Blu-?Ray"]));
    map.insert(
        "UHD".to_string(),
        uhd_rule(&[
            r"(?:^|[^A-Za-z0-9])(?:(?:4K)?UHD(?:BD|TV|Blu-?Ray|Remux|Rip)?|Ultra[\s.-]?HD)(?:[^A-Za-z0-9]|$)",
        ]),
    );
    map.insert("H265".to_string(), include_rule(&[r"[Hx].?265|HEVC"]));
    map.insert("H264".to_string(), include_rule(&[r"[Hx].?264|AVC"]));
    map.insert(
        "DOLBY".to_string(),
        include_rule(&[
            r"Dolby[\s._-]+Vision|DOVI|(?:^|[^A-Za-z0-9\x{4e00}-\x{9fff}])DV(?:[^A-Za-z0-9\x{4e00}-\x{9fff}]|$)|杜比[视視]界",
        ]),
    );
    map.insert(
        "ATMOS".to_string(),
        include_rule(&[r"Dolby[\s.+]+Atmos|Atmos|杜比全景[声聲]"]),
    );
    map.insert(
        "HDR".to_string(),
        include_rule(&[
            r"(?:^|[^A-Za-z0-9\x{4e00}-\x{9fff}])(?:HDR|HLG)(?:[^A-Za-z0-9\x{4e00}-\x{9fff}]|$)|HDR10|HDRVivid",
        ]),
    );
    map.insert("SDR".to_string(), include_rule(&[r"[\s.]+SDR[\s.]+"]));
    map.insert("REMUX".to_string(), include_rule(&["REMUX"]));
    map.insert("WEBDL".to_string(), include_rule(&[r"WEB-?DL|WEB-?RIP"]));

    // 免费
    map.insert(
        "FREE".to_string(),
        RuleSpec {
            download_factor: Some(0.0),
            ..RuleSpec::default()
        },
    );

    // 配音
    map.insert(
        "CNVOI".to_string(),
        RuleSpec {
            includes: vec![r"[国國][语語]配音|[国國]配|[国國][语語]".to_string()],
            tmdb: HashMap::from([("original_language".to_string(), "zh".to_string())]),
            ..RuleSpec::default()
        },
    );
    map.insert("HKVOI".to_string(), include_rule(&[r"粤语配音|粤语"]));

    // 帧率与 3D
    map.insert("60FPS".to_string(), include_rule(&[r"60fps|60帧"]));
    insert_stereo_rule(&mut map);

    insert_audio_builtin_rules(&mut map);
    map
}

/// 立体片源。后一条认单独的 3D，不含“3D 动画、动漫、国漫”这类画风说明。
fn insert_stereo_rule(map: &mut HashMap<String, RuleSpec>) {
    map.insert(
        "3D".to_string(),
        include_rule(&[
            r"(?:^|[^A-Za-z0-9])(?:BD3D|3DBD|Blu-?Ray3D|3DBlu-?Ray)(?:[^A-Za-z0-9]|$)",
            r"(?:^|[^A-Za-z0-9])(?:[HF](?:SBS|OU)|(?:Half|Full)[\s.-]?(?:SBS|OU))(?:[^A-Za-z0-9]|$)",
            concat!(
                r"(?:^|[^A-Za-z0-9])(?:3D(?:SBS|HSBS|FSBS|OU|HOU|FOU|TAB|MVC)",
                r"|(?:SBS|HSBS|FSBS|OU|HOU|FOU|TAB|MVC)3D)(?:[^A-Za-z0-9]|$)",
            ),
            r"3D(?<![A-Za-z0-9]3D)(?!\s*(?:[动動][画畫漫]|[国國]漫))(?![A-Za-z0-9])",
        ]),
    );
}

/// 插入音频质量与码率相关内置规则（与 Python `BUILTIN_RULE_SET` 保持一致）。
fn insert_audio_builtin_rules(map: &mut HashMap<String, RuleSpec>) {
    map.insert(
        "HIRES".to_string(),
        include_rule(&[
            r"(?i)\b(?:Hi[ ._-]?Res(?:olution)?|DSD(?:64|128|256|512)?)\b|高解析|(?:24|32)\s*(?:-?bit|位)",
        ]),
    );
    map.insert(
        "LOSSLESS".to_string(),
        include_rule(&[r"(?i)\b(?:Lossless|FLAC|ALAC|APE|WAV|WAVE|AIFF?|PCM|DSD|DSF|DFF)\b|无损"]),
    );
    map.insert(
        "FLAC".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])FLAC(?![A-Z0-9])"]),
    );
    map.insert(
        "ALAC".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])ALAC(?![A-Z0-9])"]),
    );
    map.insert(
        "APE".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])APE(?![A-Z0-9])"]),
    );
    map.insert(
        "WAV".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])WAV(?:E)?(?![A-Z0-9])"]),
    );
    map.insert(
        "DSD".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])(?:DSD(?:64|128|256|512)?|DSF|DFF)(?![A-Z0-9])"]),
    );
    map.insert(
        "MP3".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])MP3(?![A-Z0-9])"]),
    );
    map.insert(
        "AAC".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])(?:AAC|M4A)(?![A-Z0-9])"]),
    );
    map.insert(
        "OPUS".to_string(),
        include_rule(&[r"(?i)(?<![A-Z0-9])OPUS(?![A-Z0-9])"]),
    );
    map.insert(
        "BITRATE320".to_string(),
        include_rule(&[r"(?i)(?<!\d)320\s*k(?:bps?|b(?:it)?/?s?)?(?![a-z])"]),
    );
    map.insert(
        "BITRATE256".to_string(),
        include_rule(&[r"(?i)(?<!\d)256\s*k(?:bps?|b(?:it)?/?s?)?(?![a-z])"]),
    );
    map.insert(
        "BITRATE192".to_string(),
        include_rule(&[r"(?i)(?<!\d)192\s*k(?:bps?|b(?:it)?/?s?)?(?![a-z])"]),
    );
}

#[cfg(test)]
mod tests {
    use super::builtin_rule_set;

    #[test]
    fn contains_all_35_builtin_rules() {
        assert_eq!(builtin_rule_set().len(), 35);
        assert!(builtin_rule_set().contains_key("BLU"));
        assert!(builtin_rule_set().contains_key("CNSUB"));
        assert!(builtin_rule_set().contains_key("FREE"));
        assert!(builtin_rule_set().contains_key("BITRATE192"));
    }
}
