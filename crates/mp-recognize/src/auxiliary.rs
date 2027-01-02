//! 影视附加信息（Python `app/chain/media/auxiliary.py` 与 `app/modules/_base/media.py`）：向启用的来源各查一次，
//! 合并可用于搜索匹配的别名，并为非 TMDB 主来源补上 TMDB 的标准字段。

use std::collections::HashSet;

use mp_media::text::{py_str, truthy};
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use serde_json::Value;

use crate::chain::RecognitionChain;
use crate::error::ModuleError;
use crate::identity::{DOUBAN, TMDB, normalize_source, py_strip};
use crate::media_info::MediaInfo;
use crate::tmdb::RecognizeArgs;

/// 可作搜索别名的标题字段，按候选先后排列。
const TITLE_FIELDS: [&str; 6] = [
    "title",
    "original_title",
    "en_title",
    "hk_title",
    "tw_title",
    "sg_title",
];

/// `SEARCH_SOURCE` 中的来源；空配置表示全部启用。
fn configured_sources(search_source: &str) -> Option<Vec<String>> {
    if search_source.is_empty() {
        return None;
    }
    let mut sources = Vec::new();
    let mut invalid = Vec::new();
    for item in search_source.split(',').map(py_strip) {
        match normalize_source(item) {
            Some(source) => sources.push(source),
            None if item.is_empty() => {}
            None => invalid.push(item),
        }
    }
    if !invalid.is_empty() {
        tracing::warn!(
            "媒体附加信息来源包含无效标识，已忽略：{}",
            invalid.join(", ")
        );
    }
    Some(sources)
}

fn text(media: &MediaInfo, field: &str) -> Option<String> {
    media
        .get(field)
        .filter(|value| truthy(Some(value)))
        .map(py_str)
}

/// 不带原来源身份的标题查询参数。
fn auxiliary_meta(media: &MediaInfo, options: &ParseOptions) -> MetaInfo {
    let mut meta = parse_metainfo(
        &text(media, "title").unwrap_or_default(),
        None,
        None,
        options,
    );
    if meta.en_name.as_deref().is_none_or(str::is_empty) {
        meta.en_name = text(media, "en_title");
    }
    meta.media_type = media.media_type().unwrap_or(MediaType::Unknown);
    meta.begin_season = media.get("season").and_then(Value::as_i64);
    let season_year = meta.begin_season.and_then(|season| {
        media
            .get("season_years")?
            .get(season.to_string())
            .filter(|year| truthy(Some(year)))
            .map(py_str)
    });
    meta.year = season_year.or_else(|| text(media, "year"));
    meta
}

fn aliases(media: &MediaInfo) -> Vec<String> {
    let names = media.get("names").and_then(Value::as_array);
    TITLE_FIELDS
        .iter()
        .filter_map(|field| media.get(field))
        .chain(names.into_iter().flatten())
        .filter(|value| truthy(Some(value)))
        .map(|value| py_strip(&py_str(value)).to_owned())
        .filter(|alias| !alias.is_empty())
        .collect()
}

/// 别名去重键：不区分大小写与空白数量。
fn alias_key(alias: &str) -> String {
    alias
        .to_lowercase()
        .replace('ß', "ss")
        .replace('ς', "σ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 合并 TMDB 的标准字段，不改变主来源的身份与已有投影。
fn merge_tmdb(media: &mut MediaInfo, tmdb: &MediaInfo) {
    let value = |field: &str| tmdb.get(field).cloned().unwrap_or_default();
    if !truthy(tmdb.get("tmdb_id")) {
        return;
    }
    media.set("tmdb_id", value("tmdb_id"));
    if truthy(tmdb.get("tmdb_info")) {
        media.set("tmdb_info", value("tmdb_info"));
    }
    // 引用语言、国家、类型的分类规则依赖这些字段，豆瓣等来源不提供。
    for field in [
        "genre_ids",
        "original_language",
        "origin_country",
        "production_countries",
        "imdb_id",
        "tvdb_id",
        "collection_id",
    ] {
        if !truthy(media.get(field)) {
            media.set(field, value(field));
        }
    }
}

fn merge(media: &mut MediaInfo, auxiliaries: &[MediaInfo]) {
    let mut names = aliases(media);
    let mut seen: HashSet<String> = names.iter().map(|alias| alias_key(alias)).collect();
    for auxiliary in auxiliaries {
        for alias in aliases(auxiliary) {
            if seen.insert(alias_key(&alias)) {
                names.push(alias);
            }
        }
        if auxiliary.media_source() == Some(TMDB) {
            merge_tmdb(media, auxiliary);
        }
    }
    media.set("names", names.into());
}

impl RecognitionChain {
    /// 按启用的来源（`SEARCH_SOURCE`）聚合别名与 TMDB 标准字段，并重新归类（`async_supplement_media_info`）。
    ///
    /// 来源查询失败时只少了这一来源的补充，不影响主识别结果。
    pub async fn supplement_media_info(&self, media: MediaInfo) -> MediaInfo {
        let sources = configured_sources(self.search_source());
        self.supplement_from(media, sources.as_deref()).await
    }

    /// 为其他来源的影视补上 TMDB 标识与标准字段，不改变原来的身份（`supplement_tmdb_info`）。
    ///
    /// 已经是 TMDB 来源的原样返回：要补的字段识别时都有了，不再多查一次。
    pub async fn supplement_tmdb_info(&self, media: MediaInfo) -> MediaInfo {
        if media.media_source() == Some(TMDB) {
            return media;
        }
        self.supplement_from(media, Some(&[TMDB.to_owned()])).await
    }

    /// 按 `sources` 补充；`None` 为全部来源。
    async fn supplement_from(&self, mut media: MediaInfo, sources: Option<&[String]>) -> MediaInfo {
        let video = matches!(media.media_type(), Some(MediaType::Movie | MediaType::Tv));
        let mut found = Vec::new();
        for (source, module) in [(TMDB, "TheMovieDbModule"), (DOUBAN, "DoubanModule")] {
            let enabled = sources.is_none_or(|sources| sources.iter().any(|name| name == source));
            if !video || !enabled {
                continue;
            }
            match Box::pin(self.auxiliary(&media, source)).await {
                Ok(auxiliary) => found.extend(auxiliary),
                Err(error) => {
                    self.module_failure(module, "async_get_media_auxiliary_info", error);
                }
            }
        }
        merge(&mut media, &found);
        self.finalize(Some(media)).await.unwrap_or_default()
    }

    /// 用一个来源查询；同源媒体直接按原生标识查询，其余按标题匹配。
    async fn auxiliary(
        &self,
        media: &MediaInfo,
        source: &str,
    ) -> Result<Option<MediaInfo>, ModuleError> {
        let mut meta = auxiliary_meta(media, self.parse_options());
        let mtype = media.media_type();
        let id = (media.media_source() == Some(source))
            .then(|| media.media_id())
            .flatten();
        let group = text(media, "episode_group");
        if source == TMDB {
            let Some(tmdb) = self.tmdb() else {
                return Ok(None);
            };
            return tmdb
                .recognize_media(
                    Some(&mut meta),
                    RecognizeArgs {
                        mtype,
                        media_source: Some(source),
                        media_id: id,
                        episode_group: group.as_deref(),
                        cache: true,
                    },
                )
                .await;
        }
        let Some(douban) = self.douban() else {
            return Ok(None);
        };
        douban
            .recognize_media(Some(&mut meta), mtype, Some(source), id)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn media(value: &Value) -> MediaInfo {
        MediaInfo::from_dict(value.as_object().unwrap()).unwrap()
    }

    fn contract(section: &str) -> Vec<Value> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/search_api/rules.json"
        );
        let mut contract: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        match contract[section].take() {
            Value::Array(cases) if !cases.is_empty() => cases,
            _ => panic!("契约缺少 {section}"),
        }
    }

    #[test]
    fn enabled_sources_match_python() {
        for case in contract("auxiliary_sources") {
            let sources = configured_sources(case["search_source"].as_str().unwrap());
            let enabled: Vec<&str> = [TMDB, DOUBAN]
                .into_iter()
                .filter(|source| {
                    sources
                        .as_ref()
                        .is_none_or(|sources| sources.iter().any(|name| name == source))
                })
                .collect();
            assert_eq!(json!(enabled), case["enabled"], "{case}");
        }
    }

    #[test]
    fn title_queries_match_python() {
        let options = ParseOptions::default();
        for case in contract("auxiliary_meta") {
            let meta = auxiliary_meta(&media(&case["media"]), &options);
            let got = json!({
                "name": meta.name(), "cn_name": meta.cn_name, "en_name": meta.en_name,
                "type": meta.media_type.as_str(), "begin_season": meta.begin_season, "year": meta.year,
            });
            assert_eq!(got, case["meta"], "{case}");
        }
    }

    #[test]
    fn merging_matches_python() {
        for case in contract("auxiliary_merge") {
            let mut main = media(&case["media"]);
            let auxiliaries: Vec<MediaInfo> = case["auxiliaries"]
                .as_array()
                .unwrap()
                .iter()
                .map(media)
                .collect();
            merge(&mut main, &auxiliaries);
            assert_eq!(main.fields(), media(&case["merged"]).fields(), "{case}");
        }
    }

    #[test]
    fn sources() {
        assert_eq!(configured_sources(""), None);
        assert_eq!(
            configured_sources("tmdb, Douban,,坏的"),
            Some(vec![TMDB.to_owned(), DOUBAN.to_owned()])
        );
        // 只有分隔符时不是"全部启用"。
        assert_eq!(configured_sources(","), Some(Vec::new()));
    }

    #[test]
    fn merges_aliases_and_missing_tmdb_fields() {
        let mut main = media(&json!({
            "type": "电视剧", "title": "长夜列车", "original_title": "Night  Train", "names": [" 长夜列车 ", ""],
            "media_source": "douban", "media_id": "9", "imdb_id": "tt1",
        }));
        let tmdb = media(&json!({
            "type": "电视剧", "title": "NIGHT TRAIN", "names": ["夜车"], "media_source": "themoviedb", "media_id": "7",
            "tmdb_id": 7, "imdb_id": "tt2", "original_language": "ja", "genre_ids": [18],
        }));
        merge(&mut main, std::slice::from_ref(&tmdb));
        assert_eq!(
            main.get("names"),
            Some(&json!(["长夜列车", "Night  Train", "长夜列车", "夜车"]))
        );
        assert_eq!(main.identity(), Some(("douban".into(), "9".into())));
        assert_eq!(main.get("tmdb_id"), Some(&json!(7)));
        assert_eq!(main.get("imdb_id"), Some(&json!("tt1")));
        assert_eq!(main.get("original_language"), Some(&json!("ja")));
        assert_eq!(main.get("genre_ids"), Some(&json!([18])));
    }

    #[test]
    fn query_uses_the_target_season_year() {
        let options = ParseOptions::default();
        let meta = auxiliary_meta(
            &media(&json!({
                "type": "电视剧", "title": "长夜列车", "en_title": "Night Train", "year": "2023", "season": 2,
                "season_years": {"1": "2023", "2": "2025"},
            })),
            &options,
        );
        assert_eq!(meta.begin_season, Some(2));
        assert_eq!(meta.year.as_deref(), Some("2025"));
        assert_eq!(meta.en_name.as_deref(), Some("Night Train"));
        assert_eq!(meta.media_type, MediaType::Tv);
    }
}
