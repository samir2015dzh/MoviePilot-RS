//! 标题与路径识别（`parse_metainfo` / `parse_metainfo_path`）全量语料对拍测试。
//!
//! 逐条零差异比对 `contracts/corpus/recognition/` 中四份 P0 基准语料的 `results.production`：
//! - `titles.json`（81 条：71 `MetaInfo` + 10 `MetaInfoPath`，覆盖全部 32 个基础字段 + 17 个派生字段）
//! - `release_groups.json`（194 条：端到端核验 `MetaInfo.resource_team` 与 `results.resource_team.production`）
//! - `test_calls.json`（256 条：204 `MetaInfo` + 52 `MetaInfoPath`，全字段对拍）
//! - `custom_words.json`（27 条：19 `MetaInfo` + 8 `MetaInfoPath`，全字段对拍）

use std::fs;
use std::path::PathBuf;

use mp_meta::{MetaInfo, ParseOptions, ParseOptionsInput, parse_metainfo, parse_metainfo_path};
use serde_json::{Value, json};

fn corpus_path(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/corpus/recognition")
        .join(file)
}

fn load_json(file: &str) -> Value {
    let path = corpus_path(file);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取语料失败 {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("解析语料 JSON 失败 {}: {err}", path.display()))
}

fn opt_str(value: &Value) -> Option<&str> {
    value.as_str()
}

fn opt_str_vec(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|arr| {
        arr.iter()
            .map(|item| item.as_str().expect("string element").to_string())
            .collect()
    })
}

fn build_options_from_context(context: Option<&Value>) -> std::sync::Arc<ParseOptions> {
    let Some(ctx) = context.and_then(Value::as_object) else {
        return ParseOptions::default_shared();
    };
    let global_custom_words = ctx
        .get("global_custom_words")
        .and_then(opt_str_vec)
        .unwrap_or_default();
    let media_exts = ctx.get("media_extensions").and_then(opt_str_vec);
    let custom_release_groups = ctx
        .get("custom_release_groups")
        .and_then(opt_str_vec)
        .unwrap_or_default();
    let customization_patterns = ctx
        .get("customization")
        .and_then(opt_str_vec)
        .unwrap_or_default();
    let content_variant_rules = ctx
        .get("content_variant_rules")
        .and_then(opt_str_vec)
        .unwrap_or_default();

    if global_custom_words.is_empty()
        && media_exts.is_none()
        && custom_release_groups.is_empty()
        && customization_patterns.is_empty()
        && content_variant_rules.is_empty()
    {
        return ParseOptions::default_shared();
    }

    ParseOptions::from_input(ParseOptionsInput {
        global_custom_words,
        media_exts,
        video_exts: None,
        custom_release_groups,
        customization_patterns,
        content_variant_rules,
        streaming_platforms: None,
    })
}

/// 将 `MetaInfo` 投影为与语料 `results.production.meta` 同构的 JSON 对象（含全部基础字段与 17 个 `derived` 字段）。
fn meta_to_corpus_json(meta: &MetaInfo) -> Value {
    let derived = meta.derived();
    json!({
        "apply_words": meta.apply_words,
        "audio_encode": meta.audio_encode,
        "begin_episode": meta.begin_episode,
        "begin_season": meta.begin_season,
        "cn_name": meta.cn_name,
        "content_variant": meta.content_variant,
        "customization": meta.customization,
        "derived": {
            "audio_term": derived.audio_term,
            "edition": derived.edition,
            "episode": derived.episode,
            "episode_list": derived.episode_list,
            "episode_seq": derived.episode_seq,
            "episode_seqs": derived.episode_seqs,
            "episodes": derived.episodes,
            "frame_rate": derived.frame_rate,
            "name": derived.name,
            "release_group": derived.release_group,
            "resource_term": derived.resource_term,
            "sea": derived.sea,
            "season": derived.season,
            "season_episode": derived.season_episode,
            "season_list": derived.season_list,
            "season_seq": derived.season_seq,
            "video_term": derived.video_term,
        },
        "en_name": meta.en_name,
        "end_episode": meta.end_episode,
        "end_season": meta.end_season,
        "episode_group": meta.episode_group,
        "fps": meta.fps,
        "isfile": meta.isfile,
        "kind": meta.kind.as_str(),
        "media_id": meta.media_id,
        "media_source": meta.media_source.map(mp_meta::MediaSource::as_str),
        "org_string": meta.org_string,
        "original_name": meta.original_name,
        "part": meta.part,
        "resource_effect": meta.resource_effect,
        "resource_pix": meta.resource_pix,
        "resource_team": meta.resource_team,
        "resource_type": meta.resource_type,
        "subtitle": meta.subtitle,
        "title": meta.title,
        "total_episode": meta.total_episode,
        "total_season": meta.total_season,
        "type": meta.media_type.as_str(),
        "video_bit": meta.video_bit,
        "video_encode": meta.video_encode,
        "web_source": meta.web_source,
        "year": meta.year,
    })
}

fn collect_json_diffs(prefix: &str, actual: &Value, expected: &Value, diffs: &mut Vec<String>) {
    if actual == expected {
        return;
    }
    if let (Some(a_obj), Some(e_obj)) = (actual.as_object(), expected.as_object()) {
        for (key, e_val) in e_obj {
            let child = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match a_obj.get(key) {
                Some(a_val) => collect_json_diffs(&child, a_val, e_val, diffs),
                None => diffs.push(format!("{child}: missing actual (expected {e_val})")),
            }
        }
        for key in a_obj.keys() {
            if !e_obj.contains_key(key) {
                let child = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                diffs.push(format!("{child}: unexpected actual {}", a_obj[key]));
            }
        }
    } else {
        diffs.push(format!("{prefix}: actual={actual} != expected={expected}"));
    }
}

fn run_meta_case(case: &Value) -> MetaInfo {
    let entry = case["entry"].as_str().expect("entry");
    let input = &case["input"];
    let options = build_options_from_context(case.get("context"));
    let custom_words = input.get("custom_words").and_then(opt_str_vec);
    match entry {
        "MetaInfo" => {
            let title = input["title"].as_str().unwrap_or_default();
            let subtitle = input.get("subtitle").and_then(opt_str);
            parse_metainfo(title, subtitle, custom_words.as_deref(), &options)
        }
        "MetaInfoPath" => {
            let path = input["path"].as_str().unwrap_or_default();
            parse_metainfo_path(path, custom_words.as_deref(), &options)
        }
        other => panic!("意外的入口类型: {other}"),
    }
}

fn assert_meta_corpus(file: &str, expected_metainfo: usize, expected_path: usize) {
    let doc = load_json(file);
    let cases = doc["cases"].as_array().expect("cases array");
    let mut metainfo_count = 0usize;
    let mut path_count = 0usize;
    let mut failures = Vec::new();

    for case in cases {
        let entry = case["entry"].as_str().expect("entry");
        if entry != "MetaInfo" && entry != "MetaInfoPath" {
            continue;
        }
        let semantic_mocks = case
            .pointer("/flags/semantic_mocks")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert_eq!(
            semantic_mocks, 0,
            "{file} case {} 出现未预期的 semantic_mocks",
            case["id"]
        );

        match entry {
            "MetaInfo" => metainfo_count += 1,
            "MetaInfoPath" => path_count += 1,
            _ => unreachable!(),
        }

        let actual_meta = run_meta_case(case);
        let actual_json = meta_to_corpus_json(&actual_meta);
        let expected_json = &case["results"]["production"]["meta"];
        let mut diffs = Vec::new();
        collect_json_diffs("", &actual_json, expected_json, &mut diffs);
        if !diffs.is_empty() {
            failures.push(format!(
                "[{} {}] input={} diffs:\n  {}",
                case["id"].as_str().unwrap_or("?"),
                entry,
                case["input"],
                diffs.join("\n  ")
            ));
        }
    }

    assert_eq!(
        metainfo_count, expected_metainfo,
        "{file} MetaInfo 条数变化"
    );
    assert_eq!(path_count, expected_path, "{file} MetaInfoPath 条数变化");
    assert!(
        failures.is_empty(),
        "{file} 有 {} 条与 production 存在差异（前 10 条）：\n{}",
        failures.len(),
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn corpus_titles_zero_diff_against_production() {
    assert_meta_corpus("titles.json", 71, 10);
}

#[test]
fn corpus_test_calls_metainfo_zero_diff_against_production() {
    assert_meta_corpus("test_calls.json", 204, 52);
}

#[test]
fn corpus_custom_words_metainfo_zero_diff_against_production() {
    assert_meta_corpus("custom_words.json", 19, 8);
}

#[test]
fn corpus_release_groups_resource_team_zero_diff_against_production() {
    let doc = load_json("release_groups.json");
    let cases = doc["cases"].as_array().expect("cases array");
    let options = ParseOptions::default_shared();
    let mut failures = Vec::new();

    for case in cases {
        let title = case["input"]["title"].as_str().expect("title");
        let expected = case
            .pointer("/results/resource_team/production")
            .and_then(Value::as_str);
        let actual = parse_metainfo(title, None, None, &options);
        if actual.resource_team.as_deref() != expected {
            failures.push(format!(
                "[{}] title={title:?} actual={:?} expected={expected:?}",
                case["id"].as_str().unwrap_or("?"),
                actual.resource_team
            ));
        }
    }

    assert_eq!(cases.len(), 194);
    assert!(
        failures.is_empty(),
        "release_groups.json resource_team 有 {} 条与 production 不一致（前 10 条）：\n{}",
        failures.len(),
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// 多碟原盘的盘片目录用上级目录的名称与季；电影分碟不受影响。
#[test]
fn disc_folders_take_the_season_from_their_parents() {
    let options = ParseOptions::default_shared();
    let parsed = |path: &str| parse_metainfo_path(path, None, &options);
    for path in [
        "/downloads/Show.S02.2024.COMPLETE.BluRay/Disc 1",
        "/downloads/Show.S02.2024.COMPLETE.BluRay/DISC_02",
        "/downloads/Show.S02.2024.COMPLETE.BluRay/BD/Disc.3",
    ] {
        let meta = parsed(path);
        assert_eq!(meta.begin_season, Some(2), "{path}");
        assert_eq!(meta.en_name.as_deref(), Some("Show"), "{path}");
        assert_eq!(meta.media_type, mp_meta::MediaType::Tv, "{path}");
    }
    let movie = parsed("/downloads/Movie.2024.COMPLETE.BluRay/Disc 1");
    assert_eq!(movie.begin_season, None);
    assert_ne!(movie.media_type, mp_meta::MediaType::Tv);
}
