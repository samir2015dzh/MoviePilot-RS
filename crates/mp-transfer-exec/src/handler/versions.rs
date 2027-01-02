//! 判断目标目录里哪些文件是同一作品、同一集的其他版本（覆盖方式“保留最新”用）。

use std::ffi::OsStr;
use std::path::Path;
use std::sync::LazyLock;

use mp_meta::{MetaInfo, ParseOptions};
use mp_storage::pathutil;

/// `normalize_content_variant_key`。
pub(super) fn variant_key(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_lowercase()
}

pub(super) fn single_episode_key(meta: &MetaInfo) -> Option<(i64, i64)> {
    match (
        meta.begin_season,
        meta.begin_episode,
        meta.end_season,
        meta.end_episode,
    ) {
        (Some(season), Some(episode), None, None) => Some((season, episode)),
        _ => None,
    }
}

/// `_EXPLICIT_SINGLE_SE_RE`（`re.IGNORECASE | re.ASCII`）：只做 ASCII 大小写折叠，`\s`、`\d` 限 ASCII。
static EXPLICIT_SINGLE_SE_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(
        r"(?:^|[ \t\n\r\x0b\x0c.\-_\[【(（])[Ss]([0-9]{1,3})[Ee]([0-9]{1,4})(?![ \t\n\r\x0b\x0c]*-?[ \t\n\r\x0b\x0c]*[Ee][0-9])(?=$|[ \t\n\r\x0b\x0c.\-_\]】)）])",
    )
    .expect("固定正则")
});

/// `_fast_path_stem`。
pub(super) fn fast_path_stem(path: &str) -> String {
    let start = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let name = &path[start..];
    if let Some(dot) = name.rfind('.')
        && dot > 0
        && !name[..dot].chars().all(|c| c == '.')
    {
        return name[..dot].to_owned();
    }
    name.to_owned()
}

/// `_can_skip_version_candidate_for_se`。
pub(super) fn can_skip_for_se(target: (i64, i64), stem: &str) -> bool {
    if stem.contains("{[") {
        return false;
    }
    let Ok(Some(first)) = EXPLICIT_SINGLE_SE_RE.captures(stem) else {
        return false;
    };
    let end = first.get(0).map_or(0, |m| m.end());
    if matches!(
        EXPLICIT_SINGLE_SE_RE.captures_from_pos(stem, end),
        Ok(Some(_))
    ) {
        return false;
    }
    let number = |i: usize| first.get(i).and_then(|m| m.as_str().parse::<i64>().ok());
    number(1) != Some(target.0) || number(2) != Some(target.1)
}

/// 同目录的两个文件是不是同一部作品：文件名里的片名一致，或者所在目录就是这部作品的专属目录。
///
/// 多部电影平铺在一个目录时季集都为空，只比季集会把别的电影当成旧版本删掉。
pub(super) fn same_title(target: &Path, candidate: &Path, options: &ParseOptions) -> bool {
    let parse =
        |name: &OsStr| mp_meta::parse_metainfo(&name.to_string_lossy(), None, None, options);
    let file = |path: &Path| parse(&pathutil::name(path.as_os_str()));
    let (target_meta, candidate_meta) = (file(target), file(candidate));
    if titles(&target_meta).next().is_none() || share_title(&target_meta, &candidate_meta) {
        return !years_differ(&target_meta, &candidate_meta);
    }
    let dedicated = target
        .ancestors()
        .skip(1)
        .take(2)
        .filter_map(Path::file_name)
        .any(|name| share_title(&target_meta, &parse(name)));
    dedicated && !years_differ(&target_meta, &candidate_meta)
}

pub(super) fn titles(meta: &MetaInfo) -> impl Iterator<Item = String> {
    [&meta.cn_name, &meta.en_name]
        .into_iter()
        .flatten()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
}

pub(super) fn share_title(left: &MetaInfo, right: &MetaInfo) -> bool {
    titles(left).any(|name| titles(right).any(|other| other == name))
}

/// 两边都写明了年份且不同（同名翻拍）。
pub(super) fn years_differ(left: &MetaInfo, right: &MetaInfo) -> bool {
    let year = |meta: &MetaInfo| meta.year.clone().filter(|year| !year.is_empty());
    matches!((year(left), year(right)), (Some(a), Some(b)) if a != b)
}

/// `_is_same_version_candidate`。
pub(super) fn same_version_candidate(
    target: &MetaInfo,
    candidate: &MetaInfo,
    source_variant: Option<&str>,
) -> bool {
    if candidate.season() != target.season() || candidate.episode() != target.episode() {
        return false;
    }
    if let (Some(target_part), Some(candidate_part)) = (
        target.part.as_deref().filter(|p| !p.is_empty()),
        candidate.part.as_deref().filter(|p| !p.is_empty()),
    ) && target_part != candidate_part
    {
        return false;
    }
    let expected = variant_key(
        source_variant
            .filter(|v| !v.is_empty())
            .or(target.content_variant.as_deref()),
    );
    variant_key(candidate.content_variant.as_deref()) == expected
}

#[cfg(test)]
mod tests {
    use super::*;

    /// “保留最新”只替换同一部作品的旧版本，平铺目录里的其他电影不能动。
    #[test]
    fn only_versions_of_the_same_title_are_replaced() {
        let options = ParseOptions::from_input(mp_meta::ParseOptionsInput {
            media_exts: Some(vec![".mkv".to_owned()]),
            ..mp_meta::ParseOptionsInput::default()
        });
        let same = |target: &str, candidate: &str| {
            same_title(Path::new(target), Path::new(candidate), &options)
        };
        let target = "/library/movies/Inception (2010) - 2160p.mkv";
        assert!(same(target, "/library/movies/Inception (2010) - 1080p.mkv"));
        assert!(!same(
            target,
            "/library/movies/Interstellar (2014) - 1080p.mkv"
        ));
        assert!(!same(
            "/library/movies/Dune (2021) - 2160p.mkv",
            "/library/movies/Dune (1984) - 1080p.mkv"
        ));
        // 专属目录里命名方式不同的旧版本仍算同一部。
        assert!(same(
            "/library/movies/Inception (2010)/Inception (2010) - 2160p.mkv",
            "/library/movies/Inception (2010)/movie.1080p.mkv"
        ));
    }
}
