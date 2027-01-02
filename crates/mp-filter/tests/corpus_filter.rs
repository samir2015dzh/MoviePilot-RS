//! 过滤规则与订阅附加过滤全量 P0 基准语料对拍测试。
//!
//! 逐条零差异比对 `contracts/corpus/filter/` 全部四份语料的 `results.production`：
//! - `rule_parse.json`（89 条：布尔表达式解析、规整 AST 与语法错误拒绝）
//! - `rule_matrix.json`（204 条 × 82 样本：全部 35 条内置规则 + 16 条自定义规则 × 4 媒体上下文）
//! - `rule_groups.json`（23 条：多组串联、优先级 `pri_order`、延迟层级解析与首层报错）
//! - `extra_filters.json`（19 × 82 = 1,558 组附加过滤原因 + 20 条短标签规范化）

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use mp_filter::{
    Collect, ExtraFilterParams, FilterGroup, MediaSnapshot, RuleMatcher, RuleSpec, TorrentSnapshot,
    builtin_rule_set, filter_torrent_reason, filter_torrents, normalize_filter_pattern,
    parse_filter_rule,
};
use mp_meta::ParseOptions;
use serde_json::{Value, json};

fn corpus_path(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/corpus/filter")
        .join(file)
}

fn load_json(file: &str) -> Value {
    let path = corpus_path(file);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取过滤语料失败 {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("解析过滤语料 JSON 失败 {}: {err}", path.display()))
}

fn parse_string_or_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_rule_spec(obj: &serde_json::Map<String, Value>) -> RuleSpec {
    let tmdb = obj
        .get("tmdb")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let includes = parse_string_or_list(obj.get("include"));
    let excludes = parse_string_or_list(obj.get("exclude"));
    let size_range = obj
        .get("size_range")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let seeders = obj.get("seeders").and_then(|val| match val {
        Value::Number(num) => Some(num.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    });
    let download_factor = obj.get("downloadvolumefactor").and_then(Value::as_f64);
    let publish_time = obj
        .get("publish_time")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let match_fields = parse_string_or_list(obj.get("match"));
    RuleSpec {
        tmdb,
        includes,
        excludes,
        size_range,
        seeders,
        download_factor,
        publish_time,
        match_fields,
    }
}

fn load_rule_sets(doc: &Value) -> HashMap<String, RuleMatcher> {
    let mut result = HashMap::new();
    let sets = doc["rule_sets"].as_object().expect("rule_sets object");
    for (set_name, raw_rules) in sets {
        let mut rules = HashMap::new();
        for (rule_id, spec_val) in raw_rules.as_object().expect("rules object") {
            rules.insert(
                rule_id.clone(),
                parse_rule_spec(spec_val.as_object().expect("rule spec object")),
            );
        }
        result.insert(set_name.clone(), RuleMatcher::new(rules));
    }
    result
}

fn load_media_contexts(doc: &Value) -> HashMap<String, MediaSnapshot> {
    let mut result = HashMap::new();
    let contexts = doc["media_contexts"]
        .as_object()
        .expect("media_contexts object");
    for (name, val) in contexts {
        let snapshot = match val.as_object() {
            None => MediaSnapshot::none(),
            Some(obj) => {
                let original_language = obj.get("original_language").and_then(Value::as_str);
                let genre_ids: Vec<i64> = obj
                    .get("genre_ids")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                let countries: Vec<String> = obj
                    .get("production_countries")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| item.get("iso_3166_1").and_then(Value::as_str))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                MediaSnapshot::from_tmdb_fields(original_language, &genre_ids, &countries)
            }
        };
        result.insert(name.clone(), snapshot);
    }
    result
}

fn load_samples(
    doc: &Value,
) -> (
    Vec<(String, TorrentSnapshot)>,
    HashMap<String, TorrentSnapshot>,
) {
    let arr = doc["samples"].as_array().expect("samples array");
    let mut ordered = Vec::with_capacity(arr.len());
    let mut by_id = HashMap::with_capacity(arr.len());
    for item in arr {
        let id = item["id"].as_str().expect("sample id").to_string();
        let snapshot = TorrentSnapshot {
            site_name: item
                .get("site_name")
                .and_then(Value::as_str)
                .map(str::to_string),
            title: item
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            description: item
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            labels: item
                .get("labels")
                .and_then(Value::as_array)
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            extra_fields: HashMap::new(),
            size: item.get("size").and_then(Value::as_f64).unwrap_or(0.0),
            seeders: item.get("seeders").and_then(Value::as_i64).unwrap_or(0),
            uploadvolumefactor: item.get("uploadvolumefactor").and_then(Value::as_f64),
            downloadvolumefactor: item.get("downloadvolumefactor").and_then(Value::as_f64),
            pubdate: None,
            pub_minutes: item.get("pub_offset_minutes").and_then(Value::as_f64),
            ..TorrentSnapshot::default()
        };
        ordered.push((id.clone(), snapshot.clone()));
        by_id.insert(id, snapshot);
    }
    (ordered, by_id)
}

#[test]
fn corpus_rule_parse_zero_diff_against_production() {
    let doc = load_json("rule_parse.json");
    let cases = doc["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 89);

    let mut failures = Vec::new();
    for case in cases {
        let expr = case["expression"].as_str().expect("expression");
        let expected = &case["canonical"]["production"];
        let is_expected_error = expected
            .as_object()
            .is_some_and(|obj| obj.contains_key("error"));

        match parse_filter_rule(expr) {
            Ok(ast) => {
                if is_expected_error {
                    failures.push(format!("expr={expr:?}: expected error, got {ast:?}"));
                } else {
                    let actual = serde_json::to_value(ast.to_canonical()).expect("serialize");
                    if actual != *expected {
                        failures.push(format!(
                            "expr={expr:?}: actual={actual} != expected={expected}"
                        ));
                    }
                }
            }
            Err(err) => {
                if !is_expected_error {
                    failures.push(format!(
                        "expr={expr:?}: unexpected error {err}, expected {expected}"
                    ));
                }
            }
        }
    }

    assert!(
        failures.is_empty(),
        "rule_parse.json 有 {} 条差异：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 标题同时写着 1080p 与 UHD 或 4K 的压制版。官方 aea3b9c19 起不再当作 4K、UHD，语料还是旧结论。
const DOWNSCALED: &[&str] = &["f-026", "f-045", "f-055"];

#[test]
fn corpus_rule_matrix_zero_diff_against_production() {
    let doc = load_json("rule_matrix.json");
    let cases = doc["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 204);

    // 额外校验我们的内置规则集覆盖语料中全部 35 条 builtin 规则且完全等价。
    let corpus_sets = load_rule_sets(&doc);
    let builtin_matcher = RuleMatcher::new(builtin_rule_set().clone());
    let media_contexts = load_media_contexts(&doc);
    let (ordered_samples, _) = load_samples(&doc);
    let sample_ids: Vec<String> = ordered_samples.iter().map(|(id, _)| id.clone()).collect();
    let torrents: Vec<TorrentSnapshot> = ordered_samples.iter().map(|(_, t)| t.clone()).collect();
    let options = ParseOptions::default_shared();

    let mut failures = Vec::new();
    for case in cases {
        let rule_set_name = case["rule_set"].as_str().expect("rule_set");
        let rule_id = case["rule"].as_str().expect("rule");
        let media_name = case["media"].as_str().expect("media");
        let expected: Vec<String> = case["results"]["production"]["matched"]
            .as_array()
            .expect("matched array")
            .iter()
            .map(|item| item.as_str().expect("id").to_string())
            .collect();

        // 对 builtin 组同时使用 crate 内置规则集，确保 BUILTIN_RULE_SET 与 Python 逐字等价！
        let matcher = if rule_set_name == "builtin" {
            &builtin_matcher
        } else {
            &corpus_sets[rule_set_name]
        };
        let media = &media_contexts[media_name];
        let group = FilterGroup::new(rule_id, rule_id).expect("valid single rule group");
        let output = filter_torrents(
            &[group],
            &torrents,
            matcher,
            media,
            &options,
            Collect::default(),
        )
        .unwrap_or_else(|err| panic!("rule_matrix {rule_set_name}/{rule_id} 失败: {err}"));
        let mut actual: Vec<String> = output
            .matches
            .into_iter()
            .map(|m| sample_ids[m.index].clone())
            .collect();
        actual.sort();
        let mut expected = expected;
        if rule_set_name == "builtin" && matches!(rule_id, "4K" | "UHD") {
            expected.retain(|id| !DOWNSCALED.contains(&id.as_str()));
        }
        if actual != expected {
            failures.push(format!(
                "[{rule_set_name}/{rule_id} media={media_name}] actual={actual:?} != expected={expected:?}"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "rule_matrix.json 有 {} 条差异（前 10 条）：\n{}",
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
fn corpus_rule_groups_zero_diff_against_production() {
    let doc = load_json("rule_groups.json");
    let cases = doc["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 23);

    let corpus_sets = load_rule_sets(&doc);
    let builtin_matcher = RuleMatcher::new(builtin_rule_set().clone());
    let media_contexts = load_media_contexts(&doc);
    let (_, samples_by_id) = load_samples(&doc);
    let options = ParseOptions::default_shared();

    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let rule_set_name = case["rule_set"].as_str().expect("rule_set");
        let media_name = case["media"].as_str().expect("media");
        let matcher = if rule_set_name == "builtin" {
            &builtin_matcher
        } else {
            &corpus_sets[rule_set_name]
        };
        let media = &media_contexts[media_name];

        let group_exprs: Vec<FilterGroup> = case["groups"]
            .as_array()
            .expect("groups array")
            .iter()
            .enumerate()
            .filter_map(|(idx, val)| {
                let expr = val.as_str().expect("group str");
                FilterGroup::new(format!("{name}#{idx}"), expr)
            })
            .collect();
        let case_sample_ids: Vec<String> = case["samples"]
            .as_array()
            .expect("samples array")
            .iter()
            .map(|item| item.as_str().expect("sample id").to_string())
            .collect();
        let case_sample_ids: Vec<String> = case_sample_ids
            .into_iter()
            .filter(|id| !DOWNSCALED.contains(&id.as_str()))
            .collect();
        let case_torrents: Vec<TorrentSnapshot> = case_sample_ids
            .iter()
            .map(|id| samples_by_id[id].clone())
            .collect();

        let prod = &case["results"]["production"];
        let expects_error = prod.get("error").is_some();

        match filter_torrents(
            &group_exprs,
            &case_torrents,
            matcher,
            media,
            &options,
            Collect::default(),
        ) {
            Ok(output) => {
                if expects_error {
                    failures.push(format!("[{name}] expected error, got {:?}", output.matches));
                } else {
                    let actual: Vec<Value> = output
                        .matches
                        .into_iter()
                        .map(|m| {
                            json!({
                                "pri_order": m.pri_order,
                                "sample": case_sample_ids[m.index],
                            })
                        })
                        .collect();
                    let mut expected = prod["kept"].as_array().expect("kept array").clone();
                    expected.retain(|kept| {
                        !DOWNSCALED.contains(&kept["sample"].as_str().expect("sample"))
                    });
                    if actual != expected {
                        failures.push(format!(
                            "[{name}] actual={actual:?} != expected={expected:?}"
                        ));
                    }
                }
            }
            Err(err) => {
                if !expects_error {
                    failures.push(format!("[{name}] unexpected error: {err}"));
                }
            }
        }
    }

    assert!(
        failures.is_empty(),
        "rule_groups.json 有 {} 条差异：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn corpus_extra_filters_zero_diff_against_production() {
    let doc = load_json("extra_filters.json");

    // 1. 20 条短标签规范化对拍
    let normalize_cases = doc["normalize"].as_array().expect("normalize array");
    assert_eq!(normalize_cases.len(), 20);
    for item in normalize_cases {
        let field = item["field"].as_str().expect("field");
        let raw = item["raw"].as_str();
        let expected = item["normalized"].as_str();
        let actual = normalize_filter_pattern(field, raw);
        assert_eq!(
            actual.as_deref(),
            expected,
            "normalize mismatch field={field} raw={raw:?}"
        );
    }

    // 2. 19 × 82 = 1,558 条订阅附加过滤原因对拍
    let (ordered_samples, _) = load_samples(&doc);
    assert_eq!(ordered_samples.len(), 82);
    let filter_cases = doc["filter"].as_array().expect("filter array");
    assert_eq!(filter_cases.len(), 19);

    let mut failures = Vec::new();
    for case in filter_cases {
        let case_id = case["id"].as_str().expect("id");
        let params_obj = case["params"].as_object().expect("params object");
        let params = ExtraFilterParams {
            include: params_obj
                .get("include")
                .and_then(Value::as_str)
                .map(str::to_string),
            exclude: params_obj
                .get("exclude")
                .and_then(Value::as_str)
                .map(str::to_string),
            quality: params_obj
                .get("quality")
                .and_then(Value::as_str)
                .map(str::to_string),
            resolution: params_obj
                .get("resolution")
                .and_then(Value::as_str)
                .map(str::to_string),
            effect: params_obj
                .get("effect")
                .and_then(Value::as_str)
                .map(str::to_string),
            size: params_obj
                .get("size")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        let expected_map = case["results"]["production"]
            .as_object()
            .expect("production map");
        for (sample_id, torrent) in &ordered_samples {
            let expected = expected_map
                .get(sample_id)
                .unwrap_or_else(|| panic!("missing sample {sample_id} in {case_id}"))
                .as_str();
            let actual = filter_torrent_reason(torrent, &params);
            if actual.as_deref() != expected {
                failures.push(format!(
                    "[{case_id}/{sample_id}] actual={actual:?} != expected={expected:?}"
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "extra_filters.json 有 {} 条差异（前 10 条）：\n{}",
        failures.len(),
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
