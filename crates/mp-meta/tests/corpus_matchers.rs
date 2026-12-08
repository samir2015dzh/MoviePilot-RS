//! 工单 #30 契约对拍测试：逐条核验 P0 识别语料中的识别词、显式标签与制作组匹配结果。

use std::path::PathBuf;

use mp_meta::{
    ExplicitMetaInfo, MediaSource, MediaType, ReleaseGroupsMatcher, WordsMatcher, find_metainfo,
    resolve_custom_words,
};
use serde_json::Value;

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/corpus/recognition")
}

fn load_json(file_name: &str) -> Value {
    let path = corpus_dir().join(file_name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("无法读取语料文件 {}: {err}", path.display()));
    serde_json::from_str(&content)
        .unwrap_or_else(|err| panic!("无法解析语料 JSON {}: {err}", path.display()))
}

fn opt_string_vec(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
        ),
        Some(other) => panic!("预期字符串数组或 null，实际为: {other}"),
    }
}

fn opt_str(value: Option<&Value>) -> Option<&str> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(other) => panic!("预期字符串或 null，实际为: {other}"),
    }
}

fn parse_expected_explicit(value: &Value) -> ExplicitMetaInfo {
    ExplicitMetaInfo {
        media_source: opt_str(value.get("media_source"))
            .map(|s| MediaSource::normalize(s).unwrap_or_else(|| panic!("未知 media_source: {s}"))),
        media_id: opt_str(value.get("media_id")).map(str::to_string),
        media_type: opt_str(value.get("type"))
            .map(|s| MediaType::from_zh(s).unwrap_or_else(|| panic!("未知 type: {s}"))),
        episode_group: opt_str(value.get("episode_group")).map(str::to_string),
        begin_season: value.get("begin_season").and_then(Value::as_i64),
        end_season: value.get("end_season").and_then(Value::as_i64),
        total_season: value.get("total_season").and_then(Value::as_i64),
        begin_episode: value.get("begin_episode").and_then(Value::as_i64),
        end_episode: value.get("end_episode").and_then(Value::as_i64),
        total_episode: value.get("total_episode").and_then(Value::as_i64),
    }
}

/// 对拍 `custom_words.json` 中全部 61 条 `WordsMatcher.*` 语料。
#[test]
fn corpus_custom_words_matchers() {
    let doc = load_json("custom_words.json");
    let cases = doc["cases"].as_array().expect("cases 应为数组");
    let mut checked = 0usize;

    for case in cases {
        let entry = case["entry"].as_str().unwrap_or_default();
        if !entry.starts_with("WordsMatcher.") {
            continue;
        }
        let id = case["id"].as_str().unwrap_or("<unknown>");
        let input = &case["input"];
        let context = &case["context"];
        let expected = &case["results"]["words"];

        let title = input["title"].as_str().expect("缺少 title");
        let subtitle = opt_str(input.get("subtitle"));
        let custom_words = opt_string_vec(input.get("custom_words"));
        let global_words = opt_string_vec(context.get("global_custom_words")).unwrap_or_default();

        let expected_title = expected["title"].as_str().expect("缺少结果 title");
        let expected_subtitle = opt_str(expected.get("subtitle")).map(str::to_string);
        let expected_applied = opt_string_vec(expected.get("apply_words")).unwrap_or_default();
        let expected_resolved = opt_string_vec(expected.get("resolved_words")).unwrap_or_default();

        match entry {
            "WordsMatcher.prepare" => {
                let resolved = resolve_custom_words(custom_words.as_deref(), &global_words);
                assert_eq!(
                    resolved, expected_resolved,
                    "case {id} ({entry}) resolved_words 不一致"
                );
                let matcher = WordsMatcher::with_global_words(global_words);
                let (actual_title, actual_applied) =
                    matcher.prepare(title, custom_words.as_deref());
                assert_eq!(
                    actual_title, expected_title,
                    "case {id} ({entry}) title 不一致"
                );
                assert_eq!(
                    actual_applied, expected_applied,
                    "case {id} ({entry}) apply_words 不一致"
                );
            }
            "WordsMatcher.prepare_with_subtitle" => {
                let resolved = resolve_custom_words(custom_words.as_deref(), &global_words);
                assert_eq!(
                    resolved, expected_resolved,
                    "case {id} ({entry}) resolved_words 不一致"
                );
                let matcher = WordsMatcher::with_global_words(global_words);
                let res = matcher.prepare_with_subtitle(title, subtitle, custom_words.as_deref());
                assert_eq!(
                    res.title, expected_title,
                    "case {id} ({entry}) title 不一致"
                );
                assert_eq!(
                    res.subtitle, expected_subtitle,
                    "case {id} ({entry}) subtitle 不一致"
                );
                assert_eq!(
                    res.apply_words, expected_applied,
                    "case {id} ({entry}) apply_words 不一致"
                );
            }
            "WordsMatcher.apply_rules" => {
                let rules = custom_words.unwrap_or_default();
                assert_eq!(
                    rules, expected_resolved,
                    "case {id} ({entry}) resolved_words 不一致"
                );
                let res = WordsMatcher::apply_rules(title, subtitle, &rules);
                assert_eq!(
                    res.title, expected_title,
                    "case {id} ({entry}) title 不一致"
                );
                assert_eq!(
                    res.subtitle, expected_subtitle,
                    "case {id} ({entry}) subtitle 不一致"
                );
                assert_eq!(
                    res.apply_words, expected_applied,
                    "case {id} ({entry}) apply_words 不一致"
                );
            }
            other => panic!("未处理的 WordsMatcher 入口: {other}"),
        }
        checked += 1;
    }

    assert_eq!(
        checked, 61,
        "custom_words.json 中的 WordsMatcher 用例数应为 61"
    );
}

/// 对拍 `test_calls.json` 中全部 13 条 `find_metainfo` 语料。
#[test]
fn corpus_find_metainfo() {
    let doc = load_json("test_calls.json");
    let cases = doc["cases"].as_array().expect("cases 应为数组");
    let mut checked = 0usize;

    for case in cases {
        if case["entry"].as_str() != Some("find_metainfo") {
            continue;
        }
        let id = case["id"].as_str().unwrap_or("<unknown>");
        let title = case["input"]["title"].as_str().expect("缺少 title");
        let prod = &case["results"]["production"]["find"];
        let expected_title = prod["title"].as_str().expect("缺少结果 title");
        let expected_meta = parse_expected_explicit(&prod["metainfo"]);

        let actual = find_metainfo(title);
        assert_eq!(
            actual.metainfo, expected_meta,
            "case {id} find_metainfo({title:?}) metainfo 不一致"
        );
        // 有意差异：ee7a692f24f9b586 在 Python 版因被 `_GENERIC_MEDIA_ID_TAG_RE` 分流到
        // `_find_metainfo_python`（未做 `.strip()`）保留了尾随空格 `"Movie "`，其余 12 条均走
        // Rust 引擎已清理首尾空白；Rust 版统一清理首尾空白，与同组 `{[tmdbid=550;type=movies]}` 一致。
        if id == "ee7a692f24f9b586" {
            assert_eq!(expected_title, "Movie ");
            assert_eq!(actual.title, "Movie");
        } else {
            assert_eq!(
                actual.title, expected_title,
                "case {id} find_metainfo({title:?}) title 不一致"
            );
        }
        checked += 1;
    }

    assert_eq!(
        checked, 13,
        "test_calls.json 中的 find_metainfo 用例数应为 13"
    );
}

/// 对拍 `release_groups.json` 中全部 194 条制作组匹配语料。
#[test]
fn corpus_release_groups_fixture() {
    let doc = load_json("release_groups.json");
    let cases = doc["cases"].as_array().expect("cases 应为数组");
    let matcher = ReleaseGroupsMatcher::new();
    let mut checked = 0usize;

    for case in cases {
        let id = case["id"].as_str().unwrap_or("<unknown>");
        let title = case["input"]["title"].as_str().expect("缺少 title");
        let expected = case["results"]["matcher"]["release_group"]
            .as_str()
            .expect("缺少 matcher.release_group");
        let actual = matcher.match_title(Some(title), None);
        assert_eq!(
            actual, expected,
            "case {id} release_groups.json({title:?}) 不一致"
        );
        checked += 1;
    }

    assert_eq!(checked, 194, "release_groups.json 用例数应为 194");
}

/// 对拍 `test_calls.json` 中全部 209 条 `ReleaseGroupsMatcher.match` 语料。
#[test]
fn corpus_release_groups_test_calls() {
    let doc = load_json("test_calls.json");
    let cases = doc["cases"].as_array().expect("cases 应为数组");
    let mut checked = 0usize;

    for case in cases {
        if case["entry"].as_str() != Some("ReleaseGroupsMatcher.match") {
            continue;
        }
        let id = case["id"].as_str().unwrap_or("<unknown>");
        let title = opt_str(case["input"].get("title"));
        let groups = opt_str(case["input"].get("groups"));
        let custom_groups =
            opt_string_vec(case["context"].get("custom_release_groups")).unwrap_or_default();
        let expected = case["results"]["python"]["release_group"]
            .as_str()
            .expect("缺少 results.python.release_group");

        let matcher = ReleaseGroupsMatcher::with_custom_groups(custom_groups);
        let actual = matcher.match_title(title, groups);
        assert_eq!(
            actual, expected,
            "case {id} ReleaseGroupsMatcher.match({title:?}, {groups:?}) 不一致"
        );
        checked += 1;
    }

    assert_eq!(
        checked, 209,
        "test_calls.json 中的 ReleaseGroupsMatcher.match 用例数应为 209"
    );
}

/// 验证单侧定位、复合规则、跨字段副标题偏移与容错边界。
#[test]
fn words_edge_cases_single_sided_and_subtitle() {
    // 仅前定位词非空
    let res = WordsMatcher::apply_rules("Show E01 E02", None, &["E <>  >> EP+10".to_string()]);
    assert_eq!(res.title, "Show E11 E12");

    // 仅后定位词非空
    let res = WordsMatcher::apply_rules("第03集 第04集 完", None, &[" <> 集 >> EP+2".to_string()]);
    assert_eq!(res.title, "第05集 第06集 完");

    // 复合规则 + 跨字段副标题偏移（只改副标题中的集数，不改季数）
    let res = WordsMatcher::apply_rules(
        "BLEACH Thousand-Year Blood War S04 1080p WEB-DL",
        Some("死神 千年血战篇 第四季 第8集"),
        &[
            "BLEACH Thousand-Year Blood War S04 => BLEACH 2004 S02 && S02 <> 1080p >> EP+40"
                .to_string(),
        ],
    );
    assert_eq!(res.title, "BLEACH 2004 S02 1080p WEB-DL");
    assert_eq!(
        res.subtitle.as_deref(),
        Some("死神 千年血战篇 第四季 第48集")
    );
    assert_eq!(res.apply_words.len(), 1);

    // 复合规则中替换成功但偏移表达式非法时，保留替换结果且不记入 apply_words
    let res = WordsMatcher::apply_rules(
        "旧名 第03集",
        None,
        &["旧名 => 新名 && 第 <> 集 >> 2EP".to_string()],
    );
    assert_eq!(res.title, "新名 第03集");
    assert!(res.apply_words.is_empty());

    // 注释行与空行被忽略
    let res = WordsMatcher::apply_rules(
        "Alpha",
        None,
        &[
            "# Alpha => Beta".to_string(),
            "   ".to_string(),
            String::new(),
        ],
    );
    assert_eq!(res.title, "Alpha");
    assert!(res.apply_words.is_empty());
}
