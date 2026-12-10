//! 对照 `contracts/zhconv/cases.json`（Python `app.foundation.text.convert(text, "zh-hans")` 的录制）
//! 逐条校验 [`ZhconvConverter`]；并校验 TMDB 契约中 Python 实际发生的转换调用。

use std::path::PathBuf;

use mp_media::{ChineseConverter, ZhconvConverter};
use serde_json::Value;

fn load(path: &str) -> Value {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read_to_string(root.join(path)).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn zhconv_cases_match_python() {
    let document = load("contracts/zhconv/cases.json");
    assert_eq!(document["meta"]["target"], "zh-hans");
    let cases = document["cases"].as_array().unwrap();
    assert_eq!(document["meta"]["count"].as_u64(), Some(cases.len() as u64));
    let converter = ZhconvConverter;
    let mut mismatches = Vec::new();
    for case in cases {
        let text = case["text"].as_str().unwrap();
        let expected = case["result"].as_str().unwrap();
        let actual = converter.to_hans(text);
        if actual != expected {
            mismatches.push(format!("{text:?}: actual={actual:?} expected={expected:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn tmdb_recorded_conversions_match_python() {
    let units = load("contracts/tmdb/units.json");
    let calls = units["zhconv"].as_array().unwrap();
    assert!(!calls.is_empty());
    let converter = ZhconvConverter;
    for call in calls {
        let text = call["text"].as_str().unwrap();
        let expected = call["value"].as_str().unwrap();
        assert_eq!(converter.to_hans(text), expected, "{text:?}");
    }
}
