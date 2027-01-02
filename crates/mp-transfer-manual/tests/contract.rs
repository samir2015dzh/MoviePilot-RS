//! `contracts/transfer_api` 的纯逻辑契约回放：`anitopy.json`（`anitopy.parse` 的解析结果）与
//! `recommend.json`（`EpisodeFormatRuleHelper.recommend` 对规则表与样本文件的推荐结果）。

use std::path::PathBuf;

use mp_meta::{ParseOptions, ParseOptionsInput};
use mp_storage::FileItem;
use mp_transfer_flow::files::FileRules;
use mp_transfer_manual::anitopy::{self, Error};
use mp_transfer_manual::recommend::{EpisodeFormatRecommender, enabled_rules};
use serde_json::{Value, json};

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_api")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(value: &Value) -> Vec<String> {
    serde_json::from_value(value.clone()).unwrap()
}

#[test]
fn anitopy_matches_python() {
    let doc = contract("anitopy.json");
    let mut failures = Vec::new();
    let cases = doc["cases"].as_array().unwrap();
    assert_eq!(
        u64::try_from(cases.len()).unwrap(),
        doc["meta"]["cases"].as_u64().unwrap()
    );
    for case in cases {
        let name = case["name"].as_str().unwrap();
        // Python 死循环的输入（契约记为 `<hang>`）在这里检测并返回 `NonTerminating`（有意差异）。
        let actual = match anitopy::parse(name) {
            Ok(Some(elements)) => Value::Object(anitopy::dictionary(&elements)),
            Ok(None) => Value::Null,
            Err(Error::Exception) => json!("<error>"),
            Err(Error::NonTerminating) => json!("<hang>"),
        };
        if actual != case["result"] {
            failures.push(format!(
                "{name:?}\n  期望 {}\n  实际 {actual}",
                case["result"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn recommend_matches_python() {
    let doc = contract("recommend.json");
    let rules = FileRules {
        media_exts: strings(&doc["media_extensions"]),
        subtitle_exts: strings(&doc["subtitle_extensions"]),
        audio_exts: strings(&doc["audio_extensions"]),
        unfinished_exts: Vec::new(),
    };
    let all: Vec<String> = [&rules.media_exts, &rules.subtitle_exts, &rules.audio_exts]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    let parse_options = ParseOptions::from_input(ParseOptionsInput {
        media_exts: Some(all),
        ..ParseOptionsInput::default()
    });
    let recommender = EpisodeFormatRecommender {
        rules: &rules,
        parse_options: &parse_options,
    };
    let mut failures = Vec::new();
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let table = enabled_rules(Some(&case["rules"]));
        let names: Vec<&str> = table.iter().map(|rule| rule.name.as_str()).collect();
        if json!(names) != case["enabled_rules"] {
            failures.push(format!(
                "{name} 启用规则\n  期望 {}\n  实际 {names:?}",
                case["enabled_rules"]
            ));
            continue;
        }
        let files: Vec<FileItem> = case["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| {
                let file_name = file["name"].as_str().unwrap();
                let path = std::path::Path::new(file_name);
                FileItem {
                    storage: Some("local".into()),
                    kind: Some("file".into()),
                    path: Some(format!("/media/{file_name}").into()),
                    name: Some(file_name.into()),
                    basename: path.file_stem().map(Into::into),
                    extension: Some(path.extension().unwrap_or_default().into()),
                    size: file["size"].as_i64(),
                    ..FileItem::default()
                }
            })
            .collect();
        let actual = match recommender.recommend(&table, &files) {
            Ok(found) => json!({"state": true, "message": "", "data": found.to_value()}),
            Err(message) => json!({"state": false, "message": message, "data": null}),
        };
        if actual != case["result"] {
            failures.push(format!(
                "{name}\n  期望 {}\n  实际 {actual}",
                case["result"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
